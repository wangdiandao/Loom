//! Windows kernel diagnostics: Wait Chain Traversal (WCT) and cancellable streaming MiniDump.
//!
//! Both `advapi32.dll` WCT entry points and `dbghelp.dll` `MiniDumpWriteDump` are loaded
//! dynamically via `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` / `GetProcAddress`
//! with RAII guards so Loom carries no static link dependency on `dbghelp.dll` and never
//! leaks sessions or kernel handles.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString, c_void};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use loom_pal_api::PalError;
use loom_types::{ProcessKey, WaitChainNode};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_BUSY, ERROR_CANCELLED, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_INVALID_HANDLE, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, FALSE, FILETIME,
    GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
    FileDispositionInfo, FlushFileBuffers, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, SetFileInformationByHandle,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ, QueryFullProcessImageNameW,
};
use windows_sys::core::BOOL;

pub(crate) use crate::handle::OwnedModule;
use crate::handle::{
    OwnedHandle, decode_wide_nul_nonempty, filetime_to_u64, map_win32_error, open_verified_process,
    os_str_to_wide_null,
};

/// Maximum WCT chain length per Win32 `WCT_MAX_NODE_COUNT`.
const WCT_MAX_NODE_COUNT: usize = 16;

/// Maximum UTF-16 characters in `WAITCHAIN_NODE_INFO::LockObject::ObjectName`.
const WCT_OBJNAME_LENGTH: usize = 128;

/// Enable cross-process wait chain traversal (`WCT_OUT_OF_PROC_FLAG`).
const WCT_OUT_OF_PROC_FLAG: u32 = 1;

/// Safety cap on threads inspected per process so pathological thread counts cannot stall diagnostics.
const MAX_THREADS_PER_WCT_SCAN: usize = 512;

/// Win32 `WCT_OBJECT_TYPE` values from `wct.h`.
const WCT_CRITICAL_SECTION_TYPE: i32 = 1;
const WCT_SEND_MESSAGE_TYPE: i32 = 2;
const WCT_MUTEX_TYPE: i32 = 3;
const WCT_ALPC_TYPE: i32 = 4;
const WCT_COM_TYPE: i32 = 5;
const WCT_THREAD_WAIT_TYPE: i32 = 6;
const WCT_PROCESS_WAIT_TYPE: i32 = 7;
const WCT_THREAD_TYPE: i32 = 8;
const WCT_COM_ACTIVATION_TYPE: i32 = 9;
const WCT_UNKNOWN_TYPE: i32 = 10;
const WCT_SOCKET_IO_TYPE: i32 = 11;
const WCT_SMB_IO_TYPE: i32 = 12;

/// Win32 `MINIDUMP_TYPE` flags for full-memory diagnostic dumps.
const MINIDUMP_WITH_FULL_MEMORY: u32 = 0x0000_0002;
const MINIDUMP_WITH_HANDLE_DATA: u32 = 0x0000_0004;
const MINIDUMP_WITH_UNLOADED_MODULES: u32 = 0x0000_0020;
const MINIDUMP_WITH_THREAD_INFO: u32 = 0x0000_1000;

/// Win32 `MINIDUMP_CALLBACK_TYPE::CancelCallback` (`6` in `minidumpapiset.h`).
const MINIDUMP_CANCEL_CALLBACK: u32 = 6;

/// `HRESULT_FROM_WIN32(ERROR_CANCELLED)` (`0x800704C7`).
const HRESULT_ERROR_CANCELLED: u32 = 0x8007_04C7;

#[repr(C)]
#[derive(Clone, Copy)]
struct WctLockObject {
    object_name: [u16; WCT_OBJNAME_LENGTH],
    timeout: i64,
    alertable: BOOL,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WctThreadObject {
    process_id: u32,
    thread_id: u32,
    wait_time: u32,
    context_switches: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union WctNodeUnion {
    lock_object: WctLockObject,
    thread_object: WctThreadObject,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WaitChainNodeInfo {
    object_type: i32,
    object_status: i32,
    data: WctNodeUnion,
}

impl Default for WaitChainNodeInfo {
    fn default() -> Self {
        // SAFETY: `WaitChainNodeInfo` is plain C POD data.
        unsafe { zeroed() }
    }
}

type OpenThreadWaitChainSessionFn = unsafe extern "system" fn(u32, *const c_void) -> *mut c_void;
type CloseThreadWaitChainSessionFn = unsafe extern "system" fn(*mut c_void);
type GetThreadWaitChainFn = unsafe extern "system" fn(
    *mut c_void,
    usize,
    u32,
    u32,
    *mut u32,
    *mut WaitChainNodeInfo,
    *mut BOOL,
) -> BOOL;

/// RAII guard ensuring `CloseThreadWaitChainSession` always runs even on early error returns.
struct WctSessionGuard {
    handle: *mut c_void,
    close_fn: CloseThreadWaitChainSessionFn,
}

impl Drop for WctSessionGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` is a valid WCT session opened by `OpenThreadWaitChainSession`.
            unsafe {
                (self.close_fn)(self.handle);
            }
        }
    }
}

/// Inspects the Windows Wait Chain Traversal (WCT) dependency graph for all threads of `key`.
pub(crate) fn analyze_wait_chain(key: ProcessKey) -> Result<Vec<WaitChainNode>, PalError> {
    if key.pid == 0 || key.pid == 4 {
        return Err(PalError::Unsupported(
            "wait chain analysis is not supported for Windows kernel system processes",
        ));
    }

    // Verify target process identity before opening WCT session.
    let _verified_proc = open_verified_process(key, PROCESS_QUERY_LIMITED_INFORMATION)?;

    let advapi32 = OwnedModule::load("advapi32.dll")?;
    let open_addr =
        advapi32
            .proc_addr(b"OpenThreadWaitChainSession\0")
            .ok_or(PalError::Unsupported(
                "OpenThreadWaitChainSession is unavailable on this Windows version",
            ))?;
    let close_addr =
        advapi32
            .proc_addr(b"CloseThreadWaitChainSession\0")
            .ok_or(PalError::Unsupported(
                "CloseThreadWaitChainSession is unavailable on this Windows version",
            ))?;
    let get_addr = advapi32
        .proc_addr(b"GetThreadWaitChain\0")
        .ok_or(PalError::Unsupported(
            "GetThreadWaitChain is unavailable on this Windows version",
        ))?;

    // SAFETY: Signatures match Win32 `wct.h` definitions in `advapi32.dll`.
    let open_session: OpenThreadWaitChainSessionFn = unsafe { std::mem::transmute(open_addr) };
    let close_session: CloseThreadWaitChainSessionFn = unsafe { std::mem::transmute(close_addr) };
    let get_chain: GetThreadWaitChainFn = unsafe { std::mem::transmute(get_addr) };

    // Open a synchronous WCT session (flags = 0, callback = NULL).
    // SAFETY: Synchronous session takes flags 0 and null callback.
    let session_handle = unsafe { open_session(0, ptr::null()) };
    if session_handle.is_null() {
        // SAFETY: Reads thread-local Win32 error set by `OpenThreadWaitChainSession`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            Some(key),
            "OpenThreadWaitChainSession",
        ));
    }
    let session = WctSessionGuard {
        handle: session_handle,
        close_fn: close_session,
    };

    let thread_ids = enumerate_process_threads(key.pid)?;
    let mut proc_cache: HashMap<u32, (Option<ProcessKey>, Option<Arc<str>>)> = HashMap::new();
    let mut roots = Vec::new();

    for tid in thread_ids.into_iter().take(MAX_THREADS_PER_WCT_SCAN) {
        let mut nodes = [WaitChainNodeInfo::default(); WCT_MAX_NODE_COUNT];
        let mut node_count = WCT_MAX_NODE_COUNT as u32;
        let mut is_cycle: BOOL = 0;

        // SAFETY: `session.handle` is valid and `nodes` has `WCT_MAX_NODE_COUNT` capacity.
        let ok = unsafe {
            get_chain(
                session.handle,
                0,
                WCT_OUT_OF_PROC_FLAG,
                tid,
                &mut node_count,
                nodes.as_mut_ptr(),
                &mut is_cycle,
            )
        };
        if ok == 0 {
            continue;
        }

        let count = (node_count as usize).min(WCT_MAX_NODE_COUNT);
        let deadlocked = is_cycle != 0;
        // Skip threads that are running normally (single self-thread node, no wait dependency).
        if count <= 1 && !deadlocked {
            continue;
        }

        if let Some(root) = build_wait_chain_tree(&nodes[..count], deadlocked, &mut proc_cache) {
            roots.push(root);
        }
    }

    Ok(roots)
}

/// Enumerates all thread IDs owned by `pid` via `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD)`.
fn enumerate_process_threads(pid: u32) -> Result<Vec<u32>, PalError> {
    // SAFETY: `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)` takes no pointers.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    let Some(snapshot) = OwnedHandle::from_raw(raw) else {
        // SAFETY: Reads thread-local Win32 error set by `CreateToolhelp32Snapshot`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "CreateToolhelp32Snapshot"));
    };

    // SAFETY: `THREADENTRY32` is C POD with `dwSize` initialized before calling `Thread32First`.
    let mut entry: THREADENTRY32 = unsafe { zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;

    let mut tids = Vec::new();
    // SAFETY: `snapshot` is a valid thread snapshot handle and `entry.dwSize` is set.
    let mut has_next = unsafe { Thread32First(snapshot.as_raw(), &mut entry) };
    while has_next != 0 {
        if entry.th32OwnerProcessID == pid {
            tids.push(entry.th32ThreadID);
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: Continues iteration over the valid thread snapshot.
        has_next = unsafe { Thread32Next(snapshot.as_raw(), &mut entry) };
    }

    Ok(tids)
}

/// Folds a linear WCT node array `[n0, n1, ..., nk]` into a nested [`WaitChainNode`] tree.
fn build_wait_chain_tree(
    nodes: &[WaitChainNodeInfo],
    is_deadlocked: bool,
    proc_cache: &mut HashMap<u32, (Option<ProcessKey>, Option<Arc<str>>)>,
) -> Option<WaitChainNode> {
    let mut child: Option<WaitChainNode> = None;

    for info in nodes.iter().rev() {
        let mut node = convert_wct_node(info, is_deadlocked, proc_cache);
        if let Some(next_child) = child.take() {
            node.children.push(next_child);
        }
        child = Some(node);
    }

    child
}

fn convert_wct_node(
    info: &WaitChainNodeInfo,
    is_deadlocked: bool,
    proc_cache: &mut HashMap<u32, (Option<ProcessKey>, Option<Arc<str>>)>,
) -> WaitChainNode {
    if info.object_type == WCT_THREAD_TYPE {
        // SAFETY: `object_type == WCT_THREAD_TYPE` selects `data.thread_object`.
        let thread = unsafe { info.data.thread_object };
        let (process_key, process_name) = resolve_process_identity(thread.process_id, proc_cache);
        WaitChainNode {
            thread_id: thread.thread_id,
            process_key,
            process_name,
            object_type: Arc::from("Thread"),
            object_name: None,
            is_deadlocked,
            children: Vec::new(),
        }
    } else {
        // SAFETY: All non-thread `WCT_OBJECT_TYPE` variants select `data.lock_object`.
        let lock = unsafe { info.data.lock_object };
        let object_name = decode_wide_nul_nonempty(&lock.object_name).map(Arc::<str>::from);
        WaitChainNode {
            thread_id: 0,
            process_key: None,
            process_name: None,
            object_type: Arc::from(wct_object_type_label(info.object_type)),
            object_name,
            is_deadlocked,
            children: Vec::new(),
        }
    }
}

/// Maps a Win32 `WCT_OBJECT_TYPE` discriminant to a stable human-readable name.
pub(crate) fn wct_object_type_label(object_type: i32) -> &'static str {
    match object_type {
        WCT_CRITICAL_SECTION_TYPE => "CriticalSection",
        WCT_SEND_MESSAGE_TYPE => "SendMessage",
        WCT_MUTEX_TYPE => "Mutex",
        WCT_ALPC_TYPE => "Alpc",
        WCT_COM_TYPE => "Com",
        WCT_THREAD_WAIT_TYPE => "ThreadWait",
        WCT_PROCESS_WAIT_TYPE => "ProcessWait",
        WCT_THREAD_TYPE => "Thread",
        WCT_COM_ACTIVATION_TYPE => "ComActivation",
        WCT_SOCKET_IO_TYPE => "SocketIo",
        WCT_SMB_IO_TYPE => "SmbIo",
        WCT_UNKNOWN_TYPE => "Unknown",
        _ => "Unknown",
    }
}

/// Resolves `(Option<ProcessKey>, Option<short_name>)` for `pid`, memoizing per scan.
fn resolve_process_identity(
    pid: u32,
    cache: &mut HashMap<u32, (Option<ProcessKey>, Option<Arc<str>>)>,
) -> (Option<ProcessKey>, Option<Arc<str>>) {
    if pid == 0 {
        return (None, None);
    }
    if let Some(entry) = cache.get(&pid) {
        return entry.clone();
    }

    let resolved = (|| {
        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is read-only.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
        let handle = OwnedHandle::from_raw(raw)?;

        let mut create = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: `handle` is valid and all `FILETIME` outputs are stack locals.
        let time_ok = unsafe {
            GetProcessTimes(
                handle.as_raw(),
                &mut create,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        let key = (time_ok != 0).then(|| ProcessKey::new(pid, filetime_to_u64(create)));

        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `handle` has `PROCESS_QUERY_LIMITED_INFORMATION` and `buf` is writable.
        let name_ok =
            unsafe { QueryFullProcessImageNameW(handle.as_raw(), 0, buf.as_mut_ptr(), &mut len) };
        let short_name = if name_ok != 0 && len > 0 {
            let full = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
            Path::new(&full)
                .file_name()
                .and_then(|s| s.to_str())
                .map(Arc::<str>::from)
        } else {
            None
        };

        Some((key, short_name))
    })()
    .unwrap_or((None, None));

    cache.insert(pid, resolved.clone());
    resolved
}

// ---------------------------------------------------------------------------
// Lock-free `dbghelp.dll` concurrency gate
// ---------------------------------------------------------------------------

/// Process-wide lock-free serialization gate for `dbghelp.dll::MiniDumpWriteDump`.
///
/// `dbghelp.dll` is not reentrant across threads. Using a single `AtomicBool` (instead of a
/// blocking mutex) also allows a future native crash handler (`SetUnhandledExceptionFilter`)
/// to coordinate without risking deadlock.
static DBGHELP_DUMP_GATE: AtomicBool = AtomicBool::new(false);

/// Monotonic counter generating unique sibling temporary filenames for atomic minidumps.
static MINIDUMP_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Maximum `CreateFileW(CREATE_NEW)` attempts on transient filename collisions.
const MAX_TEMP_CREATE_ATTEMPTS: usize = 32;

/// Attempts to acquire the process-wide lock-free `dbghelp.dll` minidump gate.
///
/// Returns `true` if the caller now exclusively owns `dbghelp.dll` dumping and must
/// subsequently call [`release_dbghelp_dump`]. Returns `false` if another dump is in progress.
pub(crate) fn try_acquire_dbghelp_dump() -> bool {
    DBGHELP_DUMP_GATE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Releases the process-wide lock-free `dbghelp.dll` minidump gate acquired via
/// [`try_acquire_dbghelp_dump`].
pub(crate) fn release_dbghelp_dump() {
    DBGHELP_DUMP_GATE.store(false, Ordering::Release);
}

/// RAII guard for `DBGHELP_DUMP_GATE` that automatically releases the gate on drop.
struct DbgHelpDumpGuard(());

impl DbgHelpDumpGuard {
    fn try_acquire() -> Option<Self> {
        if try_acquire_dbghelp_dump() {
            Some(Self(()))
        } else {
            None
        }
    }
}

impl Drop for DbgHelpDumpGuard {
    fn drop(&mut self) {
        release_dbghelp_dump();
    }
}

/// Process-wide test mutex serializing tests that touch `DBGHELP_DUMP_GATE` or `write_minidump`.
#[cfg(test)]
pub(crate) fn lock_dbghelp_for_test() -> std::sync::MutexGuard<'static, ()> {
    static TEST_GATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TEST_GATE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Path safety, reparse-point checks, and atomic sibling temporary dump files
// ---------------------------------------------------------------------------

/// Classification of Win32 file attributes returned by `GetFileAttributesW`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathAttrKind {
    Missing,
    RegularFile,
    Directory,
    ReparsePoint,
}

/// Classifies raw Win32 attributes returned by `GetFileAttributesW`.
///
/// Reparse points take precedence over directory/file bits so directory junctions and
/// symbolic links are always rejected as [`PathAttrKind::ReparsePoint`].
fn classify_file_attributes(attrs: u32) -> PathAttrKind {
    if attrs == INVALID_FILE_ATTRIBUTES {
        PathAttrKind::Missing
    } else if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        PathAttrKind::ReparsePoint
    } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        PathAttrKind::Directory
    } else {
        PathAttrKind::RegularFile
    }
}

/// Queries Win32 attributes for `path` without traversing a final-component reparse point.
fn query_path_attr_kind(path: &Path) -> Result<PathAttrKind, PalError> {
    let wide = os_str_to_wide_null(path.as_os_str());
    // SAFETY: `wide` is a valid null-terminated UTF-16 path string.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Reads thread-local Win32 error set by `GetFileAttributesW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            return Ok(PathAttrKind::Missing);
        }
        return Err(map_win32_error(err, None, "GetFileAttributesW"));
    }
    Ok(classify_file_attributes(attrs))
}

/// Returns `true` if `path` ends with a Windows path separator (`\` or `/`).
fn has_trailing_separator(path: &Path) -> bool {
    matches!(
        path.as_os_str().encode_wide().last(),
        Some(ch) if ch == u16::from(b'\\') || ch == u16::from(b'/')
    )
}

/// Verifies that `dest` is neither an existing directory nor a reparse point.
fn validate_dest_target_attributes(dest: &Path) -> Result<(), PalError> {
    match query_path_attr_kind(dest)? {
        PathAttrKind::Missing | PathAttrKind::RegularFile => Ok(()),
        PathAttrKind::Directory => Err(PalError::InvalidArgument(format!(
            "minidump destination must not be an existing directory: {}",
            dest.display()
        ))),
        PathAttrKind::ReparsePoint => Err(PalError::InvalidArgument(format!(
            "minidump destination must not be a reparse point: {}",
            dest.display()
        ))),
    }
}

/// Validates that `dest` includes a file name and does not target a directory or reparse point.
///
/// Also rejects an existing parent path that is a reparse point or non-directory without
/// mutating the filesystem.
fn validate_dest_path(dest: &Path) -> Result<&OsStr, PalError> {
    if has_trailing_separator(dest) {
        return Err(PalError::InvalidArgument(format!(
            "minidump destination path must include a file name: {}",
            dest.display()
        )));
    }
    let Some(file_name) = dest.file_name() else {
        return Err(PalError::InvalidArgument(format!(
            "minidump destination path must include a file name: {}",
            dest.display()
        )));
    };
    if file_name.is_empty() {
        return Err(PalError::InvalidArgument(format!(
            "minidump destination path must include a file name: {}",
            dest.display()
        )));
    }

    validate_dest_target_attributes(dest)?;

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        match query_path_attr_kind(parent)? {
            PathAttrKind::ReparsePoint => {
                return Err(PalError::InvalidArgument(format!(
                    "minidump destination parent directory must not be a reparse point: {}",
                    parent.display()
                )));
            }
            PathAttrKind::RegularFile => {
                return Err(PalError::InvalidArgument(format!(
                    "minidump destination parent path is not a directory: {}",
                    parent.display()
                )));
            }
            PathAttrKind::Directory | PathAttrKind::Missing => {}
        }
    }

    Ok(file_name)
}

/// Ensures `dest.parent()` (if non-empty) exists as a real directory and is not a reparse point.
fn ensure_safe_parent_dir(dest: &Path) -> Result<PathBuf, PalError> {
    let Some(parent) = dest.parent() else {
        return Ok(PathBuf::new());
    };
    if parent.as_os_str().is_empty() {
        return Ok(PathBuf::new());
    }

    match query_path_attr_kind(parent)? {
        PathAttrKind::ReparsePoint => {
            return Err(PalError::InvalidArgument(format!(
                "minidump destination parent directory must not be a reparse point: {}",
                parent.display()
            )));
        }
        PathAttrKind::RegularFile => {
            return Err(PalError::InvalidArgument(format!(
                "minidump destination parent path is not a directory: {}",
                parent.display()
            )));
        }
        PathAttrKind::Directory | PathAttrKind::Missing => {}
    }

    std::fs::create_dir_all(parent)?;

    match query_path_attr_kind(parent)? {
        PathAttrKind::Directory => Ok(parent.to_path_buf()),
        PathAttrKind::ReparsePoint => Err(PalError::InvalidArgument(format!(
            "minidump destination parent directory must not be a reparse point: {}",
            parent.display()
        ))),
        PathAttrKind::RegularFile | PathAttrKind::Missing => {
            Err(PalError::InvalidArgument(format!(
                "minidump destination parent is not an existing directory: {}",
                parent.display()
            )))
        }
    }
}

/// Formats a sibling temporary filename in `parent` (`.<filename>.loom-tmp-<pid>-<seq>.dmp`).
fn build_sibling_temp_path(parent: &Path, file_name: &OsStr, pid: u32, seq: u64) -> PathBuf {
    let mut temp_name = OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".loom-tmp-{pid}-{seq}.dmp"));
    if parent.as_os_str().is_empty() {
        PathBuf::from(temp_name)
    } else {
        parent.join(temp_name)
    }
}

/// RAII wrapper over an exclusively created sibling temporary minidump file.
///
/// Closes the Win32 file handle and deletes the temporary file on drop unless disarmed
/// after an atomic `MoveFileExW` commit succeeds.
struct PartialDumpFile {
    path: PathBuf,
    handle: Option<OwnedHandle>,
    delete_on_close: bool,
}

impl PartialDumpFile {
    /// Creates an exclusively owned sibling temporary file in `dest`'s parent directory.
    fn create_sibling(dest: &Path) -> Result<Self, PalError> {
        let file_name = validate_dest_path(dest)?;
        let parent = ensure_safe_parent_dir(dest)?;
        let pid = std::process::id();

        for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
            let seq = MINIDUMP_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let temp_path = build_sibling_temp_path(&parent, file_name, pid, seq);
            let wide = os_str_to_wide_null(temp_path.as_os_str());

            // SAFETY: `wide` is a valid null-terminated UTF-16 path; `CREATE_NEW` enforces
            // exclusive creation, `GENERIC_READ | GENERIC_WRITE` satisfies `MiniDumpWriteDump`,
            // `dwShareMode = 0` prevents external scanners from opening the temp file while we
            // write, `DELETE` permits handle-anchored `FileDispositionInfo` deletion on drop, and
            // `FILE_FLAG_OPEN_REPARSE_POINT` prevents reparse traversal.
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE | DELETE,
                    0,
                    ptr::null(),
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                    ptr::null_mut(),
                )
            };

            if let Some(handle) = OwnedHandle::from_raw(raw) {
                return Ok(Self {
                    path: temp_path,
                    handle: Some(handle),
                    delete_on_close: true,
                });
            }

            // SAFETY: Reads thread-local Win32 error set by `CreateFileW`.
            let err = unsafe { GetLastError() };
            if err == ERROR_FILE_EXISTS || err == ERROR_ALREADY_EXISTS {
                continue;
            }
            return Err(map_win32_error(err, None, "CreateFileW"));
        }

        Err(PalError::OsError {
            code: ERROR_ALREADY_EXISTS as i32,
            message: format!(
                "CreateFileW: failed to create unique temporary minidump file after {MAX_TEMP_CREATE_ATTEMPTS} attempts"
            ),
        })
    }

    #[inline]
    fn handle_raw(&self) -> Option<HANDLE> {
        self.handle.as_ref().map(OwnedHandle::as_raw)
    }

    #[inline]
    fn close_handle(&mut self) {
        drop(self.handle.take());
    }

    #[inline]
    fn disarm(&mut self) {
        self.delete_on_close = false;
    }
}

impl Drop for PartialDumpFile {
    fn drop(&mut self) {
        if self.delete_on_close {
            // Prefer handle-anchored kernel deletion (`FileDispositionInfo`) while we still hold
            // the exclusive `DELETE` handle so external AV scanners cannot race between
            // `CloseHandle` and `remove_file`.
            let mut disposed_via_handle = false;
            if let Some(handle) = self.handle.as_ref() {
                let info = FILE_DISPOSITION_INFO { DeleteFile: true };
                // SAFETY: `handle` was opened with `DELETE` access and `info` matches
                // `FileDispositionInfo`'s `FILE_DISPOSITION_INFO` layout.
                let ok = unsafe {
                    SetFileInformationByHandle(
                        handle.as_raw(),
                        FileDispositionInfo,
                        (&info as *const FILE_DISPOSITION_INFO).cast::<c_void>(),
                        size_of::<FILE_DISPOSITION_INFO>() as u32,
                    )
                };
                disposed_via_handle = ok != 0;
            }
            // Always close the Win32 file handle to finalize handle-anchored deletion or allow
            // path-based removal fallback.
            drop(self.handle.take());
            if !disposed_via_handle {
                remove_file_with_retry(&self.path);
            }
        } else {
            drop(self.handle.take());
        }
    }
}

/// Removes a closed temporary file, retrying briefly on transient `ERROR_SHARING_VIOLATION`
/// caused by filesystem minifilters (e.g., Windows Defender) inspecting newly closed files.
fn remove_file_with_retry(path: &Path) {
    for attempt in 0..5u32 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err)
                if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) && attempt < 4 =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => return,
        }
    }
}

/// Flushes, closes, re-verifies `dest`, and atomically commits `partial` onto `dest`.
///
/// On any failure prior to a successful `MoveFileExW`, `partial` remains armed and its
/// `Drop` implementation deletes the sibling temporary file cleanly.
fn commit_partial_dump(mut partial: PartialDumpFile, dest: &Path) -> Result<(), PalError> {
    // Re-validate `dest` while `partial` still holds its exclusive `DELETE` handle so a raced
    // directory/reparse destination triggers handle-anchored `FileDispositionInfo` deletion.
    validate_dest_target_attributes(dest)?;

    if let Some(handle) = partial.handle.as_ref() {
        // SAFETY: `handle` is an open writable file handle owned by `partial`.
        let flushed = unsafe { FlushFileBuffers(handle.as_raw()) };
        if flushed == 0 {
            // SAFETY: Reads thread-local Win32 error set by `FlushFileBuffers`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(err, None, "FlushFileBuffers"));
        }
    }

    partial.close_handle();
    validate_dest_target_attributes(dest)?;

    let temp_wide = os_str_to_wide_null(partial.path.as_os_str());
    let dest_wide = os_str_to_wide_null(dest.as_os_str());
    // SAFETY: Both `temp_wide` and `dest_wide` are valid null-terminated UTF-16 paths and
    // `partial`'s file handle has already been closed.
    let moved = unsafe {
        MoveFileExW(
            temp_wide.as_ptr(),
            dest_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        // SAFETY: Reads thread-local Win32 error set by `MoveFileExW`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "MoveFileExW"));
    }

    partial.disarm();
    Ok(())
}

// ---------------------------------------------------------------------------
// Streaming MiniDump (`dbghelp.dll::MiniDumpWriteDump` with `CancelCallback`)
// ---------------------------------------------------------------------------

/// `MINIDUMP_CALLBACK_INPUT` header prefix (`#include <pshpack4.h>` in `minidumpapiset.h`).
#[repr(C, packed(4))]
struct MiniDumpCallbackInputHeader {
    process_id: u32,
    process_handle: HANDLE,
    callback_type: u32,
}

/// `MINIDUMP_CALLBACK_OUTPUT` payload for `CancelCallback` (`#include <pshpack4.h>`).
#[repr(C)]
struct MiniDumpCancelOutput {
    check_cancel: BOOL,
    cancel: BOOL,
}

type MiniDumpCallbackRoutine = unsafe extern "system" fn(
    callback_param: *mut c_void,
    callback_input: *const MiniDumpCallbackInputHeader,
    callback_output: *mut c_void,
) -> BOOL;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[repr(C, packed(4))]
struct MiniDumpCallbackInformation {
    callback_routine: MiniDumpCallbackRoutine,
    callback_param: *mut c_void,
}

#[cfg(target_arch = "x86")]
#[repr(C)]
struct MiniDumpCallbackInformation {
    callback_routine: MiniDumpCallbackRoutine,
    callback_param: *mut c_void,
}

type MiniDumpWriteDumpFn = unsafe extern "system" fn(
    h_process: HANDLE,
    process_id: u32,
    h_file: HANDLE,
    dump_type: u32,
    exception_param: *const c_void,
    user_stream_param: *const c_void,
    callback_param: *const MiniDumpCallbackInformation,
) -> BOOL;

/// `dbghelp.dll` callback routine polling the shared cancellation `AtomicBool` on `CancelCallback`.
unsafe extern "system" fn minidump_cancel_callback(
    callback_param: *mut c_void,
    callback_input: *const MiniDumpCallbackInputHeader,
    callback_output: *mut c_void,
) -> BOOL {
    if callback_param.is_null() || callback_input.is_null() || callback_output.is_null() {
        return 1;
    }

    // SAFETY: `callback_input` is valid for the duration of the callback; read unaligned because
    // `MiniDumpCallbackInputHeader` is `packed(4)`.
    let callback_type = unsafe { ptr::addr_of!((*callback_input).callback_type).read_unaligned() };
    if callback_type == MINIDUMP_CANCEL_CALLBACK {
        // SAFETY: `callback_param` points to the caller's `&AtomicBool` for the duration of `MiniDumpWriteDump`.
        let cancel_flag = unsafe { &*(callback_param as *const AtomicBool) };
        // SAFETY: For `CancelCallback`, `callback_output` points to `{ BOOL CheckCancel; BOOL Cancel; }`.
        let out = unsafe { &mut *(callback_output as *mut MiniDumpCancelOutput) };
        out.check_cancel = 1;
        out.cancel = if cancel_flag.load(Ordering::Relaxed) {
            1
        } else {
            0
        };
    }

    1
}

/// Streams a process memory minidump to `dest`, periodically checking `cancel`.
///
/// Serializes `dbghelp.dll` access via the lock-free `DBGHELP_DUMP_GATE`, rejects reparse points
/// and directories, streams into an exclusively created sibling temporary file, and atomically
/// commits via `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`. If cancelled
/// or if an error occurs, the temporary file handle is closed and removed cleanly without
/// corrupting any existing file at `dest`.
pub(crate) fn write_minidump(
    key: ProcessKey,
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), PalError> {
    if key.pid == 0 || key.pid == 4 {
        return Err(PalError::Unsupported(
            "minidump is not supported for Windows kernel system processes",
        ));
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(PalError::Cancelled);
    }

    let _dump_guard = DbgHelpDumpGuard::try_acquire().ok_or_else(|| PalError::OsError {
        code: ERROR_BUSY as i32,
        message: "another minidump operation is already in progress".into(),
    })?;

    validate_dest_path(dest)?;

    let proc_handle = open_verified_process(key, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;

    let dbghelp = OwnedModule::load("dbghelp.dll")?;
    let write_dump_addr =
        dbghelp
            .proc_addr(b"MiniDumpWriteDump\0")
            .ok_or(PalError::Unsupported(
                "MiniDumpWriteDump is unavailable in dbghelp.dll",
            ))?;

    // SAFETY: Signature matches `MiniDumpWriteDump` in `dbghelp.dll`.
    let write_dump: MiniDumpWriteDumpFn = unsafe { std::mem::transmute(write_dump_addr) };

    if cancel.load(Ordering::Relaxed) {
        return Err(PalError::Cancelled);
    }

    let partial = PartialDumpFile::create_sibling(dest)?;
    let temp_handle = partial.handle_raw().ok_or_else(|| PalError::OsError {
        code: ERROR_INVALID_HANDLE as i32,
        message: "temporary minidump file handle was unexpectedly closed".into(),
    })?;

    let callback_info = MiniDumpCallbackInformation {
        callback_routine: minidump_cancel_callback,
        callback_param: (cancel as *const AtomicBool) as *mut c_void,
    };

    let dump_type = MINIDUMP_WITH_FULL_MEMORY
        | MINIDUMP_WITH_HANDLE_DATA
        | MINIDUMP_WITH_UNLOADED_MODULES
        | MINIDUMP_WITH_THREAD_INFO;

    // SAFETY: `proc_handle` has `PROCESS_QUERY_INFORMATION | PROCESS_VM_READ`, `temp_handle` is
    // an open writable file handle owned by `partial`, and `callback_info` + `cancel` outlive
    // the synchronous `MiniDumpWriteDump` call.
    let ok = unsafe {
        write_dump(
            proc_handle.as_raw(),
            key.pid,
            temp_handle,
            dump_type,
            ptr::null(),
            ptr::null(),
            &callback_info,
        )
    };
    // SAFETY: Captures Win32 error immediately before closing or removing the temp file.
    let last_err = if ok == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };

    if ok == 0 {
        drop(partial);
        if cancel.load(Ordering::Relaxed)
            || last_err == ERROR_CANCELLED
            || last_err == HRESULT_ERROR_CANCELLED
        {
            return Err(PalError::Cancelled);
        }
        return Err(map_win32_error(last_err, Some(key), "MiniDumpWriteDump"));
    }

    if cancel.load(Ordering::Relaxed) {
        drop(partial);
        return Err(PalError::Cancelled);
    }

    commit_partial_dump(partial, dest)
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_ARCHIVE, WriteFile};

    use super::*;

    /// Monotonic counter isolating temporary test directories across parallel unit tests.
    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    /// RAII temporary directory automatically deleted when dropped.
    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "loom-diag-test-{label}-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_all_handle(handle: HANDLE, bytes: &[u8]) {
        let mut written: u32 = 0;
        // SAFETY: `handle` is an open writable Win32 handle and `bytes` is valid for `bytes.len()`.
        let ok = unsafe {
            WriteFile(
                handle,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "WriteFile to temp minidump handle should succeed");
        assert_eq!(written as usize, bytes.len());
    }

    #[test]
    fn abi_struct_layouts_match_windows_sdk() {
        // `WAITCHAIN_NODE_INFO`: 4 (type) + 4 (status) + 272 (LockObject: 256 + 8 + 4 + 4 pad) = 280 bytes.
        assert_eq!(size_of::<WaitChainNodeInfo>(), 280);

        // `MINIDUMP_CALLBACK_INPUT` uses `#include <pshpack4.h>`:
        // ProcessId at 0, ProcessHandle at 4, CallbackType at 4 + pointer size.
        assert_eq!(offset_of!(MiniDumpCallbackInputHeader, process_id), 0);
        assert_eq!(offset_of!(MiniDumpCallbackInputHeader, process_handle), 4);
        assert_eq!(
            offset_of!(MiniDumpCallbackInputHeader, callback_type),
            4 + size_of::<HANDLE>()
        );
    }

    #[test]
    fn wct_object_type_labels_cover_standard_types() {
        assert_eq!(
            wct_object_type_label(WCT_CRITICAL_SECTION_TYPE),
            "CriticalSection"
        );
        assert_eq!(wct_object_type_label(WCT_SEND_MESSAGE_TYPE), "SendMessage");
        assert_eq!(wct_object_type_label(WCT_MUTEX_TYPE), "Mutex");
        assert_eq!(wct_object_type_label(WCT_ALPC_TYPE), "Alpc");
        assert_eq!(wct_object_type_label(WCT_COM_TYPE), "Com");
        assert_eq!(wct_object_type_label(WCT_THREAD_WAIT_TYPE), "ThreadWait");
        assert_eq!(wct_object_type_label(WCT_PROCESS_WAIT_TYPE), "ProcessWait");
        assert_eq!(wct_object_type_label(WCT_THREAD_TYPE), "Thread");
        assert_eq!(wct_object_type_label(999), "Unknown");
    }

    #[test]
    fn dbghelp_dump_guard_enforces_mutual_exclusion_and_raii_release() {
        let _lock = lock_dbghelp_for_test();

        let guard = DbgHelpDumpGuard::try_acquire().expect("first acquisition must succeed");
        assert!(
            DbgHelpDumpGuard::try_acquire().is_none(),
            "second concurrent acquisition must fail while gate is held"
        );
        assert!(
            !try_acquire_dbghelp_dump(),
            "raw lock-free acquire must also observe contention"
        );

        // Contention error path in `write_minidump` must return ERROR_BUSY before touching files.
        let dir = TempTestDir::new("gate-busy");
        let dest = dir.path().join("contended.dmp");
        let cancel = AtomicBool::new(false);
        let err = write_minidump(ProcessKey::new(std::process::id(), 1), &dest, &cancel)
            .expect_err("write_minidump must fail while dbghelp gate is held");
        match err {
            PalError::OsError { code, message } => {
                assert_eq!(code, ERROR_BUSY as i32);
                assert!(
                    message.contains("already in progress"),
                    "unexpected busy error message: {message}"
                );
            }
            other => panic!("expected PalError::OsError(ERROR_BUSY), got {other:?}"),
        }
        assert!(
            !dest.exists(),
            "contended write_minidump must not create destination files"
        );

        drop(guard);

        let reacquired =
            DbgHelpDumpGuard::try_acquire().expect("gate must be released after guard drop");
        drop(reacquired);

        // Verify raw try_acquire / release API used by future native crash handlers.
        assert!(try_acquire_dbghelp_dump());
        assert!(!try_acquire_dbghelp_dump());
        release_dbghelp_dump();
        assert!(try_acquire_dbghelp_dump());
        release_dbghelp_dump();
    }

    #[test]
    fn partial_dump_file_cleans_up_on_drop_and_preserves_when_disarmed() {
        let dir = TempTestDir::new("partial-raii");
        let dest = dir.path().join("target.dmp");

        // Armed drop must close handle and delete the sibling temporary file.
        let temp_path_armed = {
            let partial =
                PartialDumpFile::create_sibling(&dest).expect("create armed sibling temp file");
            let temp_path = partial.path.clone();
            assert_eq!(temp_path.parent(), Some(dir.path()));
            assert!(temp_path.exists(), "temp file must exist while open");
            write_all_handle(
                partial.handle_raw().expect("handle open"),
                b"PARTIAL_ABORTED_DUMP",
            );
            temp_path
        };
        assert!(
            !temp_path_armed.exists(),
            "armed PartialDumpFile must delete temporary file on drop"
        );
        assert!(!dest.exists(), "aborted dump must never create destination");

        // Disarmed drop must preserve the file on disk.
        let temp_path_disarmed = {
            let mut partial =
                PartialDumpFile::create_sibling(&dest).expect("create disarmed sibling temp file");
            let temp_path = partial.path.clone();
            write_all_handle(
                partial.handle_raw().expect("handle open"),
                b"PRESERVED_CONTENT",
            );
            partial.disarm();
            temp_path
        };
        assert!(
            temp_path_disarmed.exists(),
            "disarmed PartialDumpFile must preserve file on drop"
        );
        assert_eq!(
            std::fs::read(&temp_path_disarmed).expect("read preserved temp file"),
            b"PRESERVED_CONTENT"
        );
    }

    #[test]
    fn attribute_classification_and_directory_destination_rejection() {
        assert_eq!(
            classify_file_attributes(INVALID_FILE_ATTRIBUTES),
            PathAttrKind::Missing
        );
        assert_eq!(
            classify_file_attributes(FILE_ATTRIBUTE_NORMAL),
            PathAttrKind::RegularFile
        );
        assert_eq!(
            classify_file_attributes(FILE_ATTRIBUTE_ARCHIVE),
            PathAttrKind::RegularFile
        );
        assert_eq!(
            classify_file_attributes(FILE_ATTRIBUTE_DIRECTORY),
            PathAttrKind::Directory
        );
        assert_eq!(
            classify_file_attributes(FILE_ATTRIBUTE_REPARSE_POINT),
            PathAttrKind::ReparsePoint
        );
        assert_eq!(
            classify_file_attributes(FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT),
            PathAttrKind::ReparsePoint,
            "directory reparse points (junctions/symlinks) must classify as ReparsePoint"
        );

        let _lock = lock_dbghelp_for_test();
        let dir = TempTestDir::new("dest-validation");
        let existing_subdir = dir.path().join("existing-dir");
        std::fs::create_dir_all(&existing_subdir).expect("create existing subdir");

        // Reject existing directory destination via both helper and `write_minidump`.
        let err = validate_dest_path(&existing_subdir)
            .expect_err("directory destination must be rejected");
        assert!(matches!(err, PalError::InvalidArgument(_)));

        let cancel = AtomicBool::new(false);
        let err = write_minidump(
            ProcessKey::new(std::process::id(), 1),
            &existing_subdir,
            &cancel,
        )
        .expect_err("write_minidump must reject directory destination");
        assert!(matches!(err, PalError::InvalidArgument(_)));

        // Reject paths without a file name or with a trailing separator.
        assert!(matches!(
            validate_dest_path(Path::new("")),
            Err(PalError::InvalidArgument(_))
        ));
        assert!(matches!(
            validate_dest_path(Path::new(r"C:\")),
            Err(PalError::InvalidArgument(_))
        ));
        assert!(matches!(
            validate_dest_path(Path::new(r"C:\temp\dir\")),
            Err(PalError::InvalidArgument(_))
        ));

        // Reject parent path that is an existing regular file.
        let file_as_parent = dir.path().join("not-a-dir");
        std::fs::write(&file_as_parent, b"file").expect("create regular file");
        let bad_child = file_as_parent.join("dump.dmp");
        assert!(matches!(
            validate_dest_path(&bad_child),
            Err(PalError::InvalidArgument(_))
        ));
    }

    #[test]
    fn commit_partial_dump_atomically_creates_and_replaces_without_temp_artifacts() {
        let dir = TempTestDir::new("atomic-commit");
        let nested_dest = dir.path().join("nested").join("app.dmp");

        // 1. Atomic creation (including automatic safe parent directory creation).
        let partial_create =
            PartialDumpFile::create_sibling(&nested_dest).expect("create first sibling temp");
        let temp_create_path = partial_create.path.clone();
        write_all_handle(
            partial_create.handle_raw().expect("handle open"),
            b"FIRST_VALID_MINIDUMP",
        );
        commit_partial_dump(partial_create, &nested_dest).expect("atomic commit create");

        assert_eq!(
            std::fs::read(&nested_dest).expect("read committed dump"),
            b"FIRST_VALID_MINIDUMP"
        );
        assert!(
            !temp_create_path.exists(),
            "temp file path must not remain after commit"
        );
        let entries: Vec<_> = std::fs::read_dir(nested_dest.parent().unwrap())
            .expect("list parent dir")
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries,
            vec![OsString::from("app.dmp")],
            "no leftover temporary files may remain after creation commit"
        );

        // 2. Atomic replacement of an existing file at `nested_dest`.
        let partial_replace =
            PartialDumpFile::create_sibling(&nested_dest).expect("create replacement temp");
        let temp_replace_path = partial_replace.path.clone();
        write_all_handle(
            partial_replace.handle_raw().expect("handle open"),
            b"SECOND_REPLACED_MINIDUMP_PAYLOAD",
        );
        commit_partial_dump(partial_replace, &nested_dest).expect("atomic commit replace");

        assert_eq!(
            std::fs::read(&nested_dest).expect("read replaced dump"),
            b"SECOND_REPLACED_MINIDUMP_PAYLOAD"
        );
        assert!(
            !temp_replace_path.exists(),
            "replacement temp file path must not remain after commit"
        );
        let entries_after_replace: Vec<_> = std::fs::read_dir(nested_dest.parent().unwrap())
            .expect("list parent dir after replace")
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries_after_replace,
            vec![OsString::from("app.dmp")],
            "no leftover temporary files may remain after replacement commit"
        );

        // 3. Failure during commit (destination becomes a directory) cleans up the temp file.
        let raced_dest = dir.path().join("raced.dmp");
        let partial_raced =
            PartialDumpFile::create_sibling(&raced_dest).expect("create raced sibling temp");
        let temp_raced_path = partial_raced.path.clone();
        write_all_handle(
            partial_raced.handle_raw().expect("handle open"),
            b"RACED_PAYLOAD",
        );
        std::fs::create_dir(&raced_dest).expect("turn destination into directory before commit");

        let err = commit_partial_dump(partial_raced, &raced_dest)
            .expect_err("commit must reject destination turned into directory");
        assert!(matches!(err, PalError::InvalidArgument(_)));
        assert!(
            !temp_raced_path.exists(),
            "failed commit must clean up sibling temporary file via Drop"
        );
    }
}
