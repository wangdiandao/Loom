//! Hang-protected kernel handle scanner backed by
//! `NtQuerySystemInformation(SystemExtendedHandleInformation)`.
//!
//! Shared by three on-demand operations:
//! - [`scan_file_locks_via_handles`]: which processes hold a given file / directory open.
//! - [`list_open_files_for_pid`]: every open disk file handle of one process (Process Inspector).
//! - [`force_close_remote_file_handle`]: `DuplicateHandle(DUPLICATE_CLOSE_SOURCE)` unlock of a
//!   single verified `File` handle.
//!
//! Every path resolution runs on an isolated probe worker thread with a per-handle
//! `CancelSynchronousIo` timeout, a hard total wall-clock budget, and a stalled-worker cap so
//! wedged synchronous named pipes can never hang the caller.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use loom_pal_api::PalError;
use loom_types::{FileLockHolder, ProcessKey};
use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
use windows_sys::Win32::Foundation::{
    DUPLICATE_CLOSE_SOURCE, DuplicateHandle, FALSE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    STATUS_INFO_LENGTH_MISMATCH, STATUS_SUCCESS,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, GetFileType,
    GetFinalPathNameByHandleW, OPEN_EXISTING, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, IsProcessCritical, OpenProcess, OpenThread,
    PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    THREAD_TERMINATE,
};
use windows_sys::core::BOOL;

use crate::handle::{
    OwnedHandle, ensure_debug_privilege_enabled, map_win32_error, open_verified_process,
    os_str_to_wide_null,
};

use super::{is_windows_explorer_lock_holder, normalize_final_path, path_matches_target};

/// NT `SYSTEM_INFORMATION_CLASS::SystemExtendedHandleInformation` (`64`).
const SYSTEM_EXTENDED_HANDLE_INFORMATION_CLASS: i32 = 64;
/// Maximum buffer size (`64 MiB`) allocated for `SystemExtendedHandleInformation`.
const MAX_HANDLE_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum per-handle probe timeout before cancelling synchronous I/O.
const PER_HANDLE_PROBE_TIMEOUT: Duration = Duration::from_millis(20);
/// Hard total wall-clock budget for the supplementary kernel handle scan.
const TOTAL_HANDLE_SCAN_BUDGET: Duration = Duration::from_millis(2000);
/// Hard total wall-clock budget for listing one process's open files.
const OPEN_FILES_SCAN_BUDGET: Duration = Duration::from_millis(3000);
/// Maximum stalled handles (across all lanes) before aborting a handle scan early.
const MAX_STALLED_HANDLES: usize = 8;
/// Maximum stalled handles tolerated while probing the deferred hang-prone lane.
const MAX_HANG_PRONE_STALLS: usize = 2;
/// Maximum open-file entries reported for a single process.
const MAX_OPEN_FILE_ENTRIES: usize = 4096;

/// `CancelSynchronousIo` requires `THREAD_TERMINATE`.
const CANCEL_IO_THREAD_ACCESS: u32 = THREAD_TERMINATE;

/// `GrantedAccess` masks that are never real data locks and are always skipped.
///
/// `0x0010_0000` is a pure `SYNCHRONIZE` handle (wait-only pipes / devices) carrying no file
/// read, write, or attribute rights.
pub(super) const ALWAYS_SKIP_ACCESS_MASKS: &[u32] = &[0x0010_0000];

/// System Informer / Process Explorer's well-known hang-prone `GrantedAccess` masks for
/// synchronous named pipes whose name / type query blocks on the file object lock while another
/// thread waits inside a synchronous `ReadFile`.
///
/// These masks also describe ordinary read/write disk files (`0x0012_019F` is exactly
/// `FILE_GENERIC_READ | FILE_GENERIC_WRITE`), so dropping them outright would hide the most
/// common real document locks. Instead they are **deferred**: probed only after every
/// non-hang-prone candidate, under a tighter stall cap ([`MAX_HANG_PRONE_STALLS`]).
pub(super) const HANG_PRONE_ACCESS_MASKS: &[u32] = &[
    0x0012_019F, // FILE_GENERIC_READ | FILE_GENERIC_WRITE (sync pipes opened R/W)
    0x001A_019F, // ... | WRITE_OWNER
    0x0012_0189, // FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES
    0x0016_019F, // ... | WRITE_DAC
];

/// Probe lane assigned to a kernel `File` handle from its `GrantedAccess` mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccessMaskClass {
    /// Never probed (pure wait / synchronization handles).
    Skip,
    /// Probed last under a tight stall budget.
    HangProne,
    /// Probed normally.
    Normal,
}

/// Classifies `granted_access` into a probe lane using the const mask tables.
#[inline]
pub(super) fn classify_access_mask(granted_access: u32) -> AccessMaskClass {
    if ALWAYS_SKIP_ACCESS_MASKS.contains(&granted_access) {
        AccessMaskClass::Skip
    } else if HANG_PRONE_ACCESS_MASKS.contains(&granted_access) {
        AccessMaskClass::HangProne
    } else {
        AccessMaskClass::Normal
    }
}

/// Returns `true` when `granted_access` matches a known blocking named-pipe mask (either the
/// always-skip table or the deferred hang-prone table).
#[cfg(test)]
#[inline]
pub(super) fn is_blocking_pipe_access_mask(granted_access: u32) -> bool {
    classify_access_mask(granted_access) != AccessMaskClass::Normal
}

/// Returns `true` when Loom may target handles inside `pid` with `force_close_handle`.
///
/// Refuses the System Idle Process (`0`), the kernel `System` process (`4`), and Loom itself.
/// Critical processes are additionally refused at runtime via `IsProcessCritical`.
#[inline]
pub(super) fn is_force_close_pid_allowed(pid: u32, self_pid: u32) -> bool {
    pid != 0 && pid != 4 && pid != self_pid
}

/// Header of NT `SYSTEM_HANDLE_INFORMATION_EX` (`SystemExtendedHandleInformation = 64`).
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct SystemHandleInformationExHeader {
    pub(super) number_of_handles: usize,
    pub(super) reserved: usize,
}

/// Entry of NT `SYSTEM_HANDLE_INFORMATION_EX` (`SYSTEM_HANDLE_TABLE_ENTRY_INFO_EX`).
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct SystemHandleTableEntryInfoEx {
    pub(super) object: *mut c_void,
    pub(super) unique_process_id: usize,
    pub(super) handle_value: usize,
    pub(super) granted_access: u32,
    pub(super) creator_back_trace_index: u16,
    pub(super) object_type_index: u16,
    pub(super) handle_attributes: u32,
    pub(super) reserved: u32,
}

/// Candidate `File` handle values of one process split by probe lane.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct PidCandidates {
    pub(super) normal: Vec<usize>,
    pub(super) hang_prone: Vec<usize>,
}

impl PidCandidates {
    fn lane(&self, lane: AccessMaskClass) -> &[usize] {
        match lane {
            AccessMaskClass::HangProne => &self.hang_prone,
            _ => &self.normal,
        }
    }
}

/// Groups `File`-typed handle entries by PID, dropping kernel PIDs (`0`/`4`), always-skip
/// masks, and an optional `(pid, handle_value)` exclusion (our own probe handle).
pub(super) fn group_file_handle_candidates(
    entries: &[SystemHandleTableEntryInfoEx],
    file_type_index: u16,
    pid_filter: Option<u32>,
    exclude: Option<(usize, usize)>,
) -> HashMap<u32, PidCandidates> {
    let mut by_pid: HashMap<u32, PidCandidates> = HashMap::new();
    for entry in entries {
        if entry.object_type_index != file_type_index {
            continue;
        }
        let pid = entry.unique_process_id as u32;
        if pid == 0 || pid == 4 {
            continue;
        }
        if pid_filter.is_some_and(|wanted| wanted != pid) {
            continue;
        }
        if exclude == Some((entry.unique_process_id, entry.handle_value)) {
            continue;
        }
        match classify_access_mask(entry.granted_access) {
            AccessMaskClass::Skip => {}
            AccessMaskClass::HangProne => by_pid
                .entry(pid)
                .or_default()
                .hang_prone
                .push(entry.handle_value),
            AccessMaskClass::Normal => by_pid
                .entry(pid)
                .or_default()
                .normal
                .push(entry.handle_value),
        }
    }
    by_pid
}

/// Process-wide cache of the boot-stable kernel `ObjectTypeIndex` for `File` objects (`0` = unknown).
static CACHED_FILE_TYPE_INDEX: AtomicU16 = AtomicU16::new(0);

/// Hang-protected kernel handle scanner backed by `NtQuerySystemInformation(SystemExtendedHandleInformation)`.
///
/// Discovers the OS-version-specific `"File"` `ObjectTypeIndex` dynamically from a short-lived
/// handle to `path`, skips pure-`SYNCHRONIZE` masks, defers hang-prone pipe masks, and runs
/// duplicated handle path resolution on a bounded probe worker thread with
/// `CancelSynchronousIo` timeouts.
pub(super) fn scan_file_locks_via_handles(
    path: &Path,
    is_dir: bool,
) -> Result<Vec<FileLockHolder>, PalError> {
    let _ = ensure_debug_privilege_enabled();
    let probe_handle = open_target_attribute_handle(path)?;
    let target_norm = query_handle_final_path(probe_handle.as_raw())
        .map(|p| normalize_final_path(&p))
        .ok_or_else(|| {
            PalError::InvalidArgument(format!("cannot normalize path: {}", path.display()))
        })?;

    let snapshot = query_system_extended_handles()?;
    let my_pid = std::process::id();
    let probe_val = probe_handle.as_raw() as usize;

    // Resolve the kernel `ObjectTypeIndex` for `File` objects dynamically from our own probe handle.
    let Some(file_type_index) = find_own_handle_type_index(&snapshot, my_pid, probe_val) else {
        return Ok(Vec::new());
    };
    CACHED_FILE_TYPE_INDEX.store(file_type_index, Ordering::Relaxed);
    // Close our probe handle before inspecting other handles.
    drop(probe_handle);

    let by_pid = group_file_handle_candidates(
        &snapshot,
        file_type_index,
        None,
        Some((my_pid as usize, probe_val)),
    );
    drop(snapshot);
    if by_pid.is_empty() {
        return Ok(Vec::new());
    }

    let mut session = HandleScanSession::new(TOTAL_HANDLE_SCAN_BUDGET)?;
    let mut holders: Vec<FileLockHolder> = Vec::new();

    for lane in [AccessMaskClass::Normal, AccessMaskClass::HangProne] {
        for (&pid, candidates) in &by_pid {
            if !session.can_continue(lane) {
                break;
            }
            let handles = candidates.lane(lane);
            if handles.is_empty() || holders.iter().any(|h| h.pid == pid) {
                continue;
            }
            let Some(proc_handle) = open_dup_process(pid) else {
                continue;
            };

            let mut matched_handle = None;
            for &handle_value in handles {
                if !session.can_continue(lane) {
                    break;
                }
                if let Some(candidate_raw) =
                    session.resolve_path(proc_handle.as_raw(), handle_value, lane)
                {
                    let candidate_norm = normalize_final_path(&candidate_raw);
                    if path_matches_target(&candidate_norm, &target_norm, is_dir) {
                        matched_handle = Some(handle_value);
                        break;
                    }
                }
            }

            if let Some(handle_value) = matched_handle {
                let app_name = query_process_display_name(proc_handle.as_raw(), pid);
                let is_desktop_shell = is_windows_explorer_lock_holder("Process", &app_name);
                let can_force_close = is_force_close_pid_allowed(pid, my_pid)
                    && is_verified_non_critical(proc_handle.as_raw());
                holders.push(FileLockHolder {
                    pid,
                    app_name: Arc::from(app_name),
                    service_name: None,
                    app_type: Arc::from("Process"),
                    restartable: false,
                    is_desktop_shell,
                    handle_value: Some(handle_value),
                    can_force_close,
                });
            }
        }
    }

    Ok(holders)
}

/// Lists every open disk-file handle held by the verified process `key` using the same
/// hang-protected scanner (per-handle `CancelSynchronousIo` timeout, total budget, stall cap).
///
/// Each entry stores the normalized Win32 file path in [`FileLockHolder::app_name`],
/// `app_type = "File"`, and the raw remote handle value in [`FileLockHolder::handle_value`].
pub(super) fn list_open_files_for_key(key: ProcessKey) -> Result<Vec<FileLockHolder>, PalError> {
    if key.pid == 0 || key.pid == 4 {
        return Ok(Vec::new());
    }
    let _ = ensure_debug_privilege_enabled();
    let proc_handle = open_verified_process(key, PROCESS_DUP_HANDLE)?;
    let my_pid = std::process::id();
    let can_force_close = is_force_close_pid_allowed(key.pid, my_pid)
        && is_verified_non_critical(proc_handle.as_raw());

    let (snapshot, file_type_index) = snapshot_with_file_type_index()?;
    let mut groups = group_file_handle_candidates(&snapshot, file_type_index, Some(key.pid), None);
    drop(snapshot);
    let Some(candidates) = groups.remove(&key.pid) else {
        return Ok(Vec::new());
    };

    let mut session = HandleScanSession::new(OPEN_FILES_SCAN_BUDGET)?;
    let mut files: Vec<FileLockHolder> = Vec::new();
    let kind: Arc<str> = Arc::from("File");

    'lanes: for lane in [AccessMaskClass::Normal, AccessMaskClass::HangProne] {
        for &handle_value in candidates.lane(lane) {
            if !session.can_continue(lane) {
                break;
            }
            if files.len() >= MAX_OPEN_FILE_ENTRIES {
                break 'lanes;
            }
            if let Some(raw_path) = session.resolve_path(proc_handle.as_raw(), handle_value, lane) {
                files.push(FileLockHolder {
                    pid: key.pid,
                    app_name: Arc::from(normalize_final_path(&raw_path)),
                    service_name: None,
                    app_type: Arc::clone(&kind),
                    restartable: false,
                    is_desktop_shell: false,
                    handle_value: Some(handle_value),
                    can_force_close,
                });
            }
        }
    }

    files.sort_by(|a, b| {
        (a.app_name.as_ref(), a.handle_value).cmp(&(b.app_name.as_ref(), b.handle_value))
    });
    Ok(files)
}

/// Force-closes one verified `File` handle inside `pid` via
/// `DuplicateHandle(..., DUPLICATE_CLOSE_SOURCE)` and closes the local duplicate.
///
/// Refuses kernel PIDs, Loom itself, critical processes, handles that are no longer open,
/// and handles whose kernel object type is not `File`.
pub(super) fn force_close_remote_file_handle(
    pid: u32,
    handle_value: usize,
) -> Result<(), PalError> {
    let my_pid = std::process::id();
    if !is_force_close_pid_allowed(pid, my_pid) {
        return Err(PalError::InvalidArgument(format!(
            "refusing to force-close handles inside protected process {pid}"
        )));
    }
    if handle_value == 0 || handle_value & 0x3 != 0 {
        return Err(PalError::InvalidArgument(format!(
            "invalid kernel handle value 0x{handle_value:x}"
        )));
    }

    let _ = ensure_debug_privilege_enabled();
    // SAFETY: Opens the target only for handle duplication and criticality query.
    let raw_proc = unsafe {
        OpenProcess(
            PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            pid,
        )
    };
    let Some(proc_handle) = OwnedHandle::from_raw(raw_proc) else {
        // SAFETY: Reads thread-local last error set by `OpenProcess`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            None,
            "OpenProcess(force_close_handle)",
        ));
    };
    if !is_verified_non_critical(proc_handle.as_raw()) {
        return Err(PalError::InvalidArgument(format!(
            "refusing to force-close handles inside critical process {pid}"
        )));
    }

    // Re-verify the handle still exists and still refers to a kernel `File` object so a
    // recycled handle value can never close an unrelated mutex / section / process handle.
    let (snapshot, file_type_index) = snapshot_with_file_type_index()?;
    let entry = snapshot
        .iter()
        .find(|e| e.unique_process_id == pid as usize && e.handle_value == handle_value)
        .copied();
    drop(snapshot);
    let Some(entry) = entry else {
        return Err(PalError::InvalidArgument(format!(
            "handle 0x{handle_value:x} is no longer open in process {pid}"
        )));
    };
    if entry.object_type_index != file_type_index {
        return Err(PalError::InvalidArgument(format!(
            "handle 0x{handle_value:x} in process {pid} is not a file handle"
        )));
    }

    let mut dup_raw: HANDLE = ptr::null_mut();
    // SAFETY: `proc_handle` has `PROCESS_DUP_HANDLE`; `DUPLICATE_CLOSE_SOURCE` closes the remote
    // handle in the source process and returns a 0-access duplicate in `dup_raw` that we close.
    let ok = unsafe {
        DuplicateHandle(
            proc_handle.as_raw(),
            handle_value as HANDLE,
            GetCurrentProcess(),
            &mut dup_raw,
            0,
            FALSE,
            DUPLICATE_CLOSE_SOURCE,
        )
    };
    // Close our local duplicate immediately regardless of return status.
    drop(OwnedHandle::from_raw(dup_raw));
    if ok == 0 {
        // SAFETY: Reads thread-local last error set by `DuplicateHandle`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            None,
            "DuplicateHandle(DUPLICATE_CLOSE_SOURCE)",
        ));
    }
    Ok(())
}

/// Returns the kernel `ObjectTypeIndex` of our own handle `handle_value`, if present.
fn find_own_handle_type_index(
    snapshot: &[SystemHandleTableEntryInfoEx],
    my_pid: u32,
    handle_value: usize,
) -> Option<u16> {
    snapshot.iter().find_map(|entry| {
        (entry.unique_process_id == my_pid as usize && entry.handle_value == handle_value)
            .then_some(entry.object_type_index)
    })
}

/// Captures a handle snapshot together with the `File` `ObjectTypeIndex`, discovering the index
/// once per process from a short-lived probe handle on Loom's own executable.
fn snapshot_with_file_type_index() -> Result<(Vec<SystemHandleTableEntryInfoEx>, u16), PalError> {
    let cached = CACHED_FILE_TYPE_INDEX.load(Ordering::Relaxed);
    if cached != 0 {
        return Ok((query_system_extended_handles()?, cached));
    }
    let exe = std::env::current_exe().map_err(PalError::Io)?;
    let probe = open_target_attribute_handle(&exe)?;
    let snapshot = query_system_extended_handles()?;
    let index = find_own_handle_type_index(&snapshot, std::process::id(), probe.as_raw() as usize)
        .ok_or_else(|| PalError::OsError {
            code: -1,
            message: "cannot resolve kernel File object type index".into(),
        })?;
    drop(probe);
    CACHED_FILE_TYPE_INDEX.store(index, Ordering::Relaxed);
    Ok((snapshot, index))
}

/// Opens `pid` with `PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION`.
fn open_dup_process(pid: u32) -> Option<OwnedHandle> {
    // SAFETY: Opens target process only for handle duplication and image-name query.
    let raw = unsafe {
        OpenProcess(
            PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            pid,
        )
    };
    OwnedHandle::from_raw(raw)
}

/// Returns `true` ONLY when `IsProcessCritical` succeeds and reports a non-critical process.
fn is_verified_non_critical(proc_handle: HANDLE) -> bool {
    let mut critical: BOOL = 1;
    // SAFETY: `proc_handle` has `PROCESS_QUERY_LIMITED_INFORMATION`; `critical` is a valid out pointer.
    let ok = unsafe { IsProcessCritical(proc_handle, &mut critical) };
    ok != 0 && critical == 0
}

fn open_target_attribute_handle(path: &Path) -> Result<OwnedHandle, PalError> {
    let wide = os_str_to_wide_null(path.as_os_str());
    // SAFETY: Opens `path` (file or directory) with `FILE_READ_ATTRIBUTES` and full sharing.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        // SAFETY: Reads thread-local last error set by `CreateFileW`.
        let code = unsafe { GetLastError() };
        return Err(map_win32_error(code, None, "CreateFileW(filelock)"));
    }
    OwnedHandle::from_raw(raw).ok_or_else(|| PalError::OsError {
        code: -1,
        message: "CreateFileW returned null handle".into(),
    })
}

fn query_handle_final_path(handle: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    // SAFETY: `handle` is a valid file/directory handle; `buf` holds 1024 UTF-16 units.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            VOLUME_NAME_DOS | FILE_NAME_NORMALIZED,
        )
    } as usize;
    if len == 0 {
        return None;
    }
    if len < buf.len() {
        return Some(String::from_utf16_lossy(&buf[..len]));
    }
    let mut big = vec![0u16; len + 1];
    // SAFETY: `big` holds `len + 1` UTF-16 units.
    let len2 = unsafe {
        GetFinalPathNameByHandleW(
            handle,
            big.as_mut_ptr(),
            big.len() as u32,
            VOLUME_NAME_DOS | FILE_NAME_NORMALIZED,
        )
    } as usize;
    if len2 > 0 && len2 < big.len() {
        Some(String::from_utf16_lossy(&big[..len2]))
    } else {
        None
    }
}

fn query_system_extended_handles() -> Result<Vec<SystemHandleTableEntryInfoEx>, PalError> {
    let mut capacity: usize = 2 * 1024 * 1024;
    let mut buf: Vec<u8> = Vec::new();

    for _ in 0..8 {
        if capacity > MAX_HANDLE_SNAPSHOT_BYTES {
            return Err(PalError::OsError {
                code: -1,
                message: "SystemExtendedHandleInformation buffer exceeded 64 MiB safety cap".into(),
            });
        }
        buf.resize(capacity, 0);
        let mut needed: u32 = 0;
        // SAFETY: Queries `SystemExtendedHandleInformation` (`64`) into `buf`.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFORMATION_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &mut needed,
            )
        };
        if status == STATUS_SUCCESS {
            return Ok(parse_extended_handle_snapshot(&buf));
        }
        if status == STATUS_INFO_LENGTH_MISMATCH {
            capacity = ((needed as usize).max(capacity)).saturating_mul(2);
            continue;
        }
        return Err(PalError::OsError {
            code: status,
            message: format!(
                "NtQuerySystemInformation(SystemExtendedHandleInformation) failed (0x{:08x})",
                status as u32
            ),
        });
    }

    Ok(Vec::new())
}

/// Parses a raw `SYSTEM_HANDLE_INFORMATION_EX` buffer, clamping the advertised entry count
/// to what physically fits in `buf`.
pub(super) fn parse_extended_handle_snapshot(buf: &[u8]) -> Vec<SystemHandleTableEntryInfoEx> {
    let header_size = size_of::<SystemHandleInformationExHeader>();
    if buf.len() < header_size {
        return Vec::new();
    }
    // SAFETY: Header is located at byte offset 0 of `buf` and fully in bounds.
    let header =
        unsafe { ptr::read_unaligned(buf.as_ptr().cast::<SystemHandleInformationExHeader>()) };
    let entry_size = size_of::<SystemHandleTableEntryInfoEx>();
    let max_entries = (buf.len() - header_size) / entry_size;
    let count = header.number_of_handles.min(max_entries);
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        // SAFETY: `idx < count <= max_entries`, strictly inside `buf`.
        let entry = unsafe {
            ptr::read_unaligned(
                buf.as_ptr()
                    .add(header_size + idx * entry_size)
                    .cast::<SystemHandleTableEntryInfoEx>(),
            )
        };
        out.push(entry);
    }
    out
}

fn query_process_display_name(proc_handle: HANDLE, pid: u32) -> String {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `proc_handle` has `PROCESS_QUERY_LIMITED_INFORMATION`.
    let ok = unsafe { QueryFullProcessImageNameW(proc_handle, 0, buf.as_mut_ptr(), &mut len) };
    if ok != 0 && len > 0 {
        let clamped = (len as usize).min(buf.len());
        let full = String::from_utf16_lossy(&buf[..clamped]);
        if let Some(name) = Path::new(&full).file_name().and_then(|n| n.to_str())
            && !name.is_empty()
        {
            return name.to_owned();
        }
    }
    format!("PID {pid}")
}

/// Shared budget / stall bookkeeping for one on-demand handle scan.
struct HandleScanSession {
    prober: Option<HandlePathProber>,
    deadline: Instant,
    stalled: usize,
    hang_prone_stalled: usize,
    current_proc: HANDLE,
}

impl HandleScanSession {
    fn new(budget: Duration) -> Result<Self, PalError> {
        Ok(Self {
            prober: Some(HandlePathProber::spawn()?),
            deadline: Instant::now() + budget,
            stalled: 0,
            hang_prone_stalled: 0,
            // SAFETY: Returns the current process pseudo-handle (never needs closing).
            current_proc: unsafe { GetCurrentProcess() },
        })
    }

    /// Returns `true` while the budget, stall caps, and probe worker allow more probes in `lane`.
    fn can_continue(&self, lane: AccessMaskClass) -> bool {
        self.prober.is_some()
            && Instant::now() < self.deadline
            && self.stalled < MAX_STALLED_HANDLES
            && (lane != AccessMaskClass::HangProne
                || self.hang_prone_stalled < MAX_HANG_PRONE_STALLS)
    }

    /// Duplicates remote `handle_value` from `proc_handle` and resolves its disk path on the
    /// probe worker, respawning the worker after a stall.
    fn resolve_path(
        &mut self,
        proc_handle: HANDLE,
        handle_value: usize,
        lane: AccessMaskClass,
    ) -> Option<String> {
        let prober = self.prober.as_ref()?;
        let mut dup_raw: HANDLE = ptr::null_mut();
        // SAFETY: Duplicates handle into current process with `FILE_READ_ATTRIBUTES` for path query.
        let ok = unsafe {
            DuplicateHandle(
                proc_handle,
                handle_value as HANDLE,
                self.current_proc,
                &mut dup_raw,
                FILE_READ_ATTRIBUTES,
                FALSE,
                0,
            )
        };
        if ok == 0 || dup_raw.is_null() {
            return None;
        }
        match prober.probe_and_close(dup_raw, PER_HANDLE_PROBE_TIMEOUT) {
            ProbeResult::Path(path) => path,
            ProbeResult::TimedOut => {
                self.stalled += 1;
                if lane == AccessMaskClass::HangProne {
                    self.hang_prone_stalled += 1;
                }
                // Respawn a fresh probe worker; the wedged one is abandoned.
                self.prober = if self.stalled < MAX_STALLED_HANDLES {
                    HandlePathProber::spawn().ok()
                } else {
                    None
                };
                None
            }
        }
    }
}

enum ProbeResult {
    Path(Option<String>),
    TimedOut,
}

/// Isolated single worker thread for probing duplicated file handles with strict timeout
/// and `CancelSynchronousIo` cancellation so wedged pipes/devices can never hang the caller.
struct HandlePathProber {
    req_tx: mpsc::Sender<usize>,
    resp_rx: mpsc::Receiver<Option<String>>,
    worker_thread: Option<OwnedHandle>,
}

impl HandlePathProber {
    fn spawn() -> Result<Self, PalError> {
        let (req_tx, req_rx) = mpsc::channel::<usize>();
        let (resp_tx, resp_rx) = mpsc::channel::<Option<String>>();
        let (tid_tx, tid_rx) = mpsc::channel::<u32>();

        std::thread::Builder::new()
            .name("loom-filelock-probe".into())
            .spawn(move || {
                // SAFETY: Returns calling Win32 thread ID.
                let tid = unsafe { GetCurrentThreadId() };
                let _ = tid_tx.send(tid);
                while let Ok(raw_val) = req_rx.recv() {
                    let Some(handle) = OwnedHandle::from_raw(raw_val as HANDLE) else {
                        if resp_tx.send(None).is_err() {
                            break;
                        }
                        continue;
                    };
                    // SAFETY: Only resolve final path for real disk files/directories (`FILE_TYPE_DISK`).
                    let path = if unsafe { GetFileType(handle.as_raw()) } == FILE_TYPE_DISK {
                        query_handle_final_path(handle.as_raw())
                    } else {
                        None
                    };
                    drop(handle);
                    if resp_tx.send(path).is_err() {
                        break;
                    }
                }
            })
            .map_err(PalError::Io)?;

        let worker_thread = tid_rx
            .recv_timeout(Duration::from_secs(1))
            .ok()
            .and_then(|tid| {
                // SAFETY: Opens worker thread for `CancelSynchronousIo` on timeout.
                let raw = unsafe { OpenThread(CANCEL_IO_THREAD_ACCESS, FALSE, tid) };
                OwnedHandle::from_raw(raw)
            });

        Ok(Self {
            req_tx,
            resp_rx,
            worker_thread,
        })
    }

    /// Transfers ownership of `dup_handle` to the worker thread, waits up to `timeout` for
    /// its final path, and cancels synchronous I/O if stalled.
    fn probe_and_close(&self, dup_handle: HANDLE, timeout: Duration) -> ProbeResult {
        if self.req_tx.send(dup_handle as usize).is_err() {
            // Worker already exited; close handle here.
            drop(OwnedHandle::from_raw(dup_handle));
            return ProbeResult::TimedOut;
        }
        match self.resp_rx.recv_timeout(timeout) {
            Ok(path) => ProbeResult::Path(path),
            Err(_) => {
                if let Some(ref thread) = self.worker_thread {
                    // SAFETY: Best-effort cancellation of any blocked kernel IRP on the probe thread.
                    unsafe {
                        let _ = CancelSynchronousIo(thread.as_raw());
                    }
                }
                ProbeResult::TimedOut
            }
        }
    }
}
