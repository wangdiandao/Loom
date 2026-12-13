//! On-demand Process Inspector queries: security/token details, kernel thread list, and
//! PEB-free virtual memory module enumeration.
//!
//! Strictly upholds Loom's Windows anti-hang & zero-injection red lines:
//! - Module enumeration NEVER calls `ReadProcessMemory`, `CreateToolhelp32Snapshot(TH32CS_SNAPMODULE)`,
//!   or `EnumProcessModules*` (which read remote PEBs or inject threads); it exclusively walks
//!   `NtQueryVirtualMemory(MemoryBasicInformation)` and queries `MemoryMappedFilenameInformation`
//!   with `PROCESS_QUERY_INFORMATION` under a strict `300 ms` wall-clock budget and region cap.
//! - Thread enumeration uses a single handle-free `NtQuerySystemInformation(SystemProcessInformation)`
//!   sweep validated against `ProcessKey::create_time_100ns`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_pal_api::PalError;
use loom_types::{
    IntegrityLevel, ProcessKey, ProcessModuleInfo, ProcessSecurityInfo, ProcessThreadInfo,
    SignatureStatus, ThreadState,
};
use parking_lot::{Mutex, RwLock};
use windows_sys::Wdk::Storage::FileSystem::{MemoryBasicInformation, NtQueryVirtualMemory};
use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows_sys::Win32::Foundation::{
    HANDLE, STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH,
    STATUS_SUCCESS, UNICODE_STRING,
};
use windows_sys::Win32::System::Memory::{MEM_IMAGE, MEMORY_BASIC_INFORMATION};
use windows_sys::Win32::System::Threading::{
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::WindowsProgramming::{
    CLIENT_ID, SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
};

use super::WindowsSlowProber;
use super::pe_version::read_pe_version_info;
use super::process_meta::{
    query_io_priority, query_page_priority, query_process_image_path,
    query_process_image_path_no_handle, query_process_package_family_name,
    query_process_protection, query_token_security_details,
};
use crate::fast_sampler::query_logical_cpu_count;
use crate::handle::{
    NtDosDriveMap, current_system_time_100ns, map_ntstatus_error, open_verified_process,
};

/// NT `MEMORY_INFORMATION_CLASS::MemoryMappedFilenameInformation` (`2`).
const MEMORY_MAPPED_FILENAME_INFORMATION: i32 = 2;

/// Maximum wall-clock budget for a single `list_process_modules` walk.
const MODULE_ENUM_BUDGET: Duration = Duration::from_millis(300);

/// Upper bound on `NtQueryVirtualMemory(MemoryBasicInformation)` iterations per process.
const MAX_VM_REGIONS: usize = 65_536;

/// Upper bound on distinct `MEM_IMAGE` modules collected per process.
const MAX_MODULES: usize = 2_048;

/// Upper bound on cached `(description, publisher)` PE version lookups for loaded modules.
const MAX_MODULE_VERSION_CACHE_ENTRIES: usize = 4_096;

/// Maximum buffer size accepted when retrying `NtQuerySystemInformation(SystemProcessInformation)`.
const MAX_SYSTEM_PROC_BUF_BYTES: usize = 64 * 1024 * 1024;

/// Complete Windows NT `SYSTEM_PROCESS_INFORMATION` ABI header matching kernel layout.
#[repr(C)]
#[derive(Clone, Copy)]
struct NtSystemProcessInformation {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UNICODE_STRING,
    base_priority: i32,
    unique_process_id: HANDLE,
    inherited_from_unique_process_id: HANDLE,
    handle_count: u32,
    session_id: u32,
    unique_process_key: usize,
    peak_virtual_size: usize,
    virtual_size: usize,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_page_count: usize,
    read_operation_count: i64,
    write_operation_count: i64,
    other_operation_count: i64,
    read_transfer_count: i64,
    write_transfer_count: i64,
    other_transfer_count: i64,
}

const _: () = {
    assert!(
        size_of::<NtSystemProcessInformation>() == size_of::<SYSTEM_PROCESS_INFORMATION>(),
        "NtSystemProcessInformation size must match SYSTEM_PROCESS_INFORMATION"
    );
};

/// Complete Windows NT `SYSTEM_THREAD_INFORMATION` ABI entry immediately following
/// `SYSTEM_PROCESS_INFORMATION`.
#[repr(C)]
#[derive(Clone, Copy)]
struct NtSystemThreadInformation {
    kernel_time: i64,
    user_time: i64,
    create_time: i64,
    wait_time: u32,
    start_address: *mut c_void,
    client_id: CLIENT_ID,
    priority: i32,
    base_priority: i32,
    context_switches: u32,
    thread_state: u32,
    wait_reason: u32,
}

const _: () = {
    assert!(
        size_of::<NtSystemThreadInformation>() == size_of::<SYSTEM_THREAD_INFORMATION>(),
        "NtSystemThreadInformation size must match SYSTEM_THREAD_INFORMATION"
    );
};

/// Per-`ProcessKey` previous thread CPU sample cache for computing `ProcessThreadInfo::cpu_permille`.
#[derive(Debug, Default)]
pub(super) struct ThreadCpuCache {
    inner: Mutex<Option<ThreadCpuSampleState>>,
}

#[derive(Debug)]
struct ThreadCpuSampleState {
    key: ProcessKey,
    sampled_at_100ns: u64,
    tid_cpu_100ns: HashMap<u32, u64>,
}

/// Pure helper computing a thread's instantaneous CPU utilization in permille (`0..=1000`)
/// normalized by total logical CPU capacity (matching process-level `cpu_permille`).
#[inline]
pub(super) fn compute_thread_cpu_permille(
    prev_cpu_100ns: Option<u64>,
    curr_cpu_100ns: u64,
    wall_delta_100ns: u64,
    logical_cpus: u32,
) -> u16 {
    let Some(prev) = prev_cpu_100ns else {
        return 0;
    };
    if wall_delta_100ns == 0 || logical_cpus == 0 {
        return 0;
    }
    let cpu_delta = curr_cpu_100ns.saturating_sub(prev);
    let capacity = u128::from(wall_delta_100ns) * u128::from(logical_cpus);
    if capacity == 0 {
        return 0;
    }
    let permille = (u128::from(cpu_delta) * 1_000) / capacity;
    permille.min(1_000) as u16
}

/// Cached PE `(description, publisher)` lookup map for loaded modules.
pub(super) type ModuleVersionCache = RwLock<HashMap<String, (Option<Arc<str>>, Option<Arc<str>>)>>;

/// Probes security, token, protection, priority, and cached Authenticode metadata for `key`.
pub(super) fn probe_process_security(
    prober: &WindowsSlowProber,
    key: ProcessKey,
) -> Result<ProcessSecurityInfo, PalError> {
    if key.pid == 0 {
        return Ok(ProcessSecurityInfo {
            integrity_level: IntegrityLevel::System,
            is_elevated: Some(true),
            ..Default::default()
        });
    }

    let handle = open_verified_process(key, PROCESS_QUERY_LIMITED_INFORMATION)?;

    let protection = query_process_protection(handle.as_raw());
    let io_priority = query_io_priority(handle.as_raw());
    let page_priority = query_page_priority(handle.as_raw());
    let package_family_name =
        query_process_package_family_name(handle.as_raw()).map(Arc::<str>::from);
    let (integrity_level, is_app_container, is_elevated) =
        query_token_security_details(handle.as_raw());

    let exe_path = query_process_image_path(handle.as_raw())
        .or_else(|| query_process_image_path_no_handle(key.pid, &prober.nt_drive_map));

    let (signature_status, signer_name) = match exe_path.as_deref() {
        Some(path) => prober.probe_signature_cached(path),
        None => (SignatureStatus::Unknown, None),
    };

    Ok(ProcessSecurityInfo {
        integrity_level,
        protection,
        is_app_container,
        package_family_name,
        is_elevated,
        io_priority,
        page_priority,
        signature_status,
        signer_name,
    })
}

/// Enumerates live OS threads for `key` via a single `NtQuerySystemInformation(SystemProcessInformation)` pass.
pub(super) fn list_process_threads(
    cache: &ThreadCpuCache,
    key: ProcessKey,
) -> Result<Vec<ProcessThreadInfo>, PalError> {
    let raw_buf = query_system_process_buffer()?;
    let now_100ns = current_system_time_100ns();
    let logical_cpus = query_logical_cpu_count().max(1);

    let raw_threads = parse_threads_for_process(&raw_buf, key)?;

    let mut guard = cache.inner.lock();
    let (wall_delta, prev_map) = match guard.as_ref() {
        Some(prev) if prev.key == key && now_100ns > prev.sampled_at_100ns => (
            now_100ns.saturating_sub(prev.sampled_at_100ns),
            Some(&prev.tid_cpu_100ns),
        ),
        _ => (0, None),
    };

    let mut next_tid_map = HashMap::with_capacity(raw_threads.len());
    let mut out = Vec::with_capacity(raw_threads.len());

    for t in raw_threads {
        let tid = t.client_id.UniqueThread as usize as u32;
        let cpu_time_100ns =
            (t.kernel_time.max(0) as u64).saturating_add(t.user_time.max(0) as u64);
        let prev_cpu = prev_map.and_then(|m| m.get(&tid).copied());
        let cpu_permille =
            compute_thread_cpu_permille(prev_cpu, cpu_time_100ns, wall_delta, logical_cpus);
        next_tid_map.insert(tid, cpu_time_100ns);

        out.push(ProcessThreadInfo {
            tid,
            state: ThreadState::from_kthread_state(t.thread_state),
            wait_reason: t.wait_reason,
            priority: t.priority,
            base_priority: t.base_priority,
            cpu_time_100ns,
            cycle_time: 0,
            cpu_permille,
            start_address: t.start_address as usize as u64,
        });
    }

    *guard = Some(ThreadCpuSampleState {
        key,
        sampled_at_100ns: now_100ns,
        tid_cpu_100ns: next_tid_map,
    });

    Ok(out)
}

fn query_system_process_buffer() -> Result<Vec<u8>, PalError> {
    let mut cap = 512 * 1024usize;
    for _ in 0..8 {
        let mut buf = vec![0u8; cap];
        let mut return_len: u32 = 0;
        // SAFETY: `buf` is writable for `buf.len()` bytes matching `SystemProcessInformation`.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &mut return_len,
            )
        };
        if status == STATUS_SUCCESS {
            let used = if return_len > 0 && (return_len as usize) <= buf.len() {
                return_len as usize
            } else {
                buf.len()
            };
            buf.truncate(used);
            return Ok(buf);
        }
        if status == STATUS_INFO_LENGTH_MISMATCH || status == STATUS_BUFFER_TOO_SMALL {
            let next = (return_len as usize)
                .saturating_add(64 * 1024)
                .max(cap.saturating_mul(2));
            if next > MAX_SYSTEM_PROC_BUF_BYTES {
                return Err(map_ntstatus_error(
                    status,
                    None,
                    "NtQuerySystemInformation(SystemProcessInformation)",
                ));
            }
            cap = next;
            continue;
        }
        return Err(map_ntstatus_error(
            status,
            None,
            "NtQuerySystemInformation(SystemProcessInformation)",
        ));
    }

    Err(PalError::OsError {
        code: STATUS_INFO_LENGTH_MISMATCH,
        message: "NtQuerySystemInformation(SystemProcessInformation) exceeded retry limit".into(),
    })
}

fn parse_threads_for_process(
    buf: &[u8],
    key: ProcessKey,
) -> Result<Vec<NtSystemThreadInformation>, PalError> {
    let proc_hdr_size = size_of::<NtSystemProcessInformation>();
    let thread_size = size_of::<NtSystemThreadInformation>();
    let mut offset = 0usize;

    while offset.saturating_add(proc_hdr_size) <= buf.len() {
        // SAFETY: Bounds checked above; `read_unaligned` handles arbitrary byte offsets safely.
        let hdr = unsafe {
            ptr::read_unaligned(
                buf.as_ptr()
                    .add(offset)
                    .cast::<NtSystemProcessInformation>(),
            )
        };
        let pid = hdr.unique_process_id as usize as u32;
        let entry_end = if hdr.next_entry_offset == 0 {
            buf.len()
        } else {
            offset
                .saturating_add(hdr.next_entry_offset as usize)
                .min(buf.len())
        };

        if pid == key.pid {
            if key.pid != 0 && hdr.create_time.max(0) as u64 != key.create_time_100ns {
                return Err(PalError::ProcessIdentityMismatch(key));
            }
            let thread_count = hdr.number_of_threads as usize;
            let threads_start = offset.saturating_add(proc_hdr_size);
            let avail_bytes = entry_end.saturating_sub(threads_start);
            let safe_count = thread_count.min(avail_bytes / thread_size);
            let mut threads = Vec::with_capacity(safe_count);
            for i in 0..safe_count {
                let ptr_t = threads_start + i * thread_size;
                // SAFETY: `ptr_t + thread_size <= entry_end <= buf.len()`.
                let ti = unsafe {
                    ptr::read_unaligned(buf.as_ptr().add(ptr_t).cast::<NtSystemThreadInformation>())
                };
                threads.push(ti);
            }
            return Ok(threads);
        }

        if hdr.next_entry_offset == 0 {
            break;
        }
        let next = offset.saturating_add(hdr.next_entry_offset as usize);
        if next <= offset {
            break;
        }
        offset = next;
    }

    Err(PalError::ProcessNotFound(key))
}

/// Lists loaded `MEM_IMAGE` modules for `key` purely via `NtQueryVirtualMemory`
/// (`MemoryBasicInformation` + `MemoryMappedFilenameInformation`) — zero `ReadProcessMemory`,
/// zero Toolhelp module snapshots, zero `EnumProcessModules`.
pub(super) fn list_process_modules(
    prober: &WindowsSlowProber,
    key: ProcessKey,
) -> Result<Vec<ProcessModuleInfo>, PalError> {
    if key.pid == 0 || key.pid == 4 {
        return Err(PalError::Unsupported(
            "module enumeration is not supported for Windows kernel system processes",
        ));
    }

    let handle = open_verified_process(key, PROCESS_QUERY_INFORMATION)?;
    let started = Instant::now();

    // Pass 1: Walk user-mode address space collecting total mapped size per MEM_IMAGE AllocationBase.
    let mut image_sizes: BTreeMap<u64, u64> = BTreeMap::new();
    let mut addr: usize = 0;

    for _ in 0..MAX_VM_REGIONS {
        if started.elapsed() >= MODULE_ENUM_BUDGET || image_sizes.len() >= MAX_MODULES {
            break;
        }

        // SAFETY: `MEMORY_BASIC_INFORMATION` is plain C POD.
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { zeroed() };
        let mut return_len: usize = 0;
        // SAFETY: `handle` has `PROCESS_QUERY_INFORMATION` and `mbi` matches `MemoryBasicInformation`.
        let status = unsafe {
            NtQueryVirtualMemory(
                handle.as_raw(),
                addr as *const c_void,
                MemoryBasicInformation,
                (&mut mbi as *mut MEMORY_BASIC_INFORMATION).cast::<c_void>(),
                size_of::<MEMORY_BASIC_INFORMATION>(),
                &mut return_len,
            )
        };
        if status != STATUS_SUCCESS {
            break;
        }

        let region_base = mbi.BaseAddress as usize;
        let region_size = mbi.RegionSize;
        if region_size == 0 {
            break;
        }

        if mbi.Type == MEM_IMAGE && !mbi.AllocationBase.is_null() {
            let alloc_base = mbi.AllocationBase as usize as u64;
            let entry = image_sizes.entry(alloc_base).or_insert(0);
            *entry = entry.saturating_add(region_size as u64);
        }

        let Some(next_addr) = region_base.checked_add(region_size) else {
            break;
        };
        if next_addr <= addr {
            break;
        }
        addr = next_addr;
    }

    // Pass 2: Resolve mapped NT filename -> DOS path + cached PE version info within budget.
    let mut modules = Vec::with_capacity(image_sizes.len());
    for (base_address, size_bytes) in image_sizes {
        if started.elapsed() >= MODULE_ENUM_BUDGET {
            break;
        }

        let Some(nt_path) = query_mapped_filename(handle.as_raw(), base_address as usize) else {
            continue;
        };
        let dos_path = prober.nt_drive_map.nt_to_dos(&nt_path).unwrap_or(nt_path);
        let name = extract_module_basename(&dos_path);

        let (description, publisher) =
            if !prober.is_network_path(&dos_path) && started.elapsed() < MODULE_ENUM_BUDGET {
                lookup_or_read_module_version(&prober.module_version_cache, &dos_path)
            } else {
                (None, None)
            };

        modules.push(ProcessModuleInfo {
            name: Arc::from(name),
            path: Arc::from(dos_path),
            base_address,
            size_bytes,
            description,
            publisher,
        });
    }

    Ok(modules)
}

fn query_mapped_filename(handle: HANDLE, base_address: usize) -> Option<String> {
    let mut stack_buf = [0u64; 128]; // 1024 bytes, 8-byte aligned
    let mut return_len: usize = 0;

    // SAFETY: `stack_buf` is 8-byte aligned and writable for 1024 bytes.
    let status = unsafe {
        NtQueryVirtualMemory(
            handle,
            base_address as *const c_void,
            MEMORY_MAPPED_FILENAME_INFORMATION,
            stack_buf.as_mut_ptr().cast::<c_void>(),
            std::mem::size_of_val(&stack_buf),
            &mut return_len,
        )
    };
    if status == STATUS_SUCCESS {
        return decode_unicode_string_in_buf(&stack_buf);
    }

    if (status != STATUS_BUFFER_OVERFLOW
        && status != STATUS_INFO_LENGTH_MISMATCH
        && status != STATUS_BUFFER_TOO_SMALL)
        || return_len == 0
        || return_len > 128 * 1024
    {
        return None;
    }

    let u64_len = return_len.saturating_add(64).div_ceil(size_of::<u64>());
    let mut heap_buf = vec![0u64; u64_len];
    let mut ret_len2: usize = 0;
    // SAFETY: `heap_buf` is 8-byte aligned and sized to at least `return_len` bytes.
    let status2 = unsafe {
        NtQueryVirtualMemory(
            handle,
            base_address as *const c_void,
            MEMORY_MAPPED_FILENAME_INFORMATION,
            heap_buf.as_mut_ptr().cast::<c_void>(),
            heap_buf.len() * size_of::<u64>(),
            &mut ret_len2,
        )
    };
    if status2 == STATUS_SUCCESS {
        decode_unicode_string_in_buf(&heap_buf)
    } else {
        None
    }
}

fn decode_unicode_string_in_buf(buf: &[u64]) -> Option<String> {
    let buf_bytes = std::mem::size_of_val(buf);
    if buf_bytes < size_of::<UNICODE_STRING>() {
        return None;
    }
    // SAFETY: Buffer is 8-byte aligned and holds at least `UNICODE_STRING`.
    let us = unsafe { ptr::read(buf.as_ptr().cast::<UNICODE_STRING>()) };
    if us.Length == 0 || us.Buffer.is_null() {
        return None;
    }
    let base = buf.as_ptr() as usize;
    let end = base.saturating_add(buf_bytes);
    let ptr_addr = us.Buffer as usize;
    let byte_len = usize::from(us.Length);
    if ptr_addr < base || ptr_addr.saturating_add(byte_len) > end {
        return None;
    }
    let code_units = byte_len / size_of::<u16>();
    // SAFETY: Validated `us.Buffer` slice lies strictly within `buf`.
    let wide = unsafe { std::slice::from_raw_parts(us.Buffer, code_units) };
    let decoded = String::from_utf16_lossy(wide);
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn extract_module_basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

fn lookup_or_read_module_version(
    cache: &ModuleVersionCache,
    dos_path: &str,
) -> (Option<Arc<str>>, Option<Arc<str>>) {
    let key = dos_path.to_ascii_lowercase();
    if let Some(hit) = cache.read().get(&key) {
        return hit.clone();
    }

    let (publisher, description) = read_pe_version_info(dos_path);
    let value = (description, publisher);

    let mut guard = cache.write();
    if guard.len() >= MAX_MODULE_VERSION_CACHE_ENTRIES {
        guard.clear();
    }
    guard.insert(key, value.clone());
    value
}

#[allow(dead_code)]
fn _assert_drive_map_type(_: &NtDosDriveMap) {}
