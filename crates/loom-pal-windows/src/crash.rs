//! Zero-heap-allocation, lock-free Windows native crash diagnostics handler.
//!
//! Installs a Win32 `SetUnhandledExceptionFilter` callback that records a concise,
//! privacy-safe ASCII crash summary (`loom-crash-<pid>-<tid>-<tick>.txt`) using fixed
//! stack buffers only. Optional native crash minidumps (`loom-crash-<pid>-<tid>-<tick>.dmp`)
//! are disabled by default and enabled only when `LOOM_CRASH_MINIDUMP` is explicitly set
//! to `"1"`, `"true"`, or `"yes"` at process startup.
//!
//! Design invariants:
//! - **Zero cold-start disk I/O**: [`install_native_crash_handler`] validates and caches
//!   the target directory in memory without creating directories or touching the filesystem.
//! - **Zero startup `dbghelp.dll` cost by default**: `dbghelp.dll` is never loaded unless
//!   `LOOM_CRASH_MINIDUMP` is opted-in, in which case `MiniDumpWriteDump` is pre-resolved
//!   at install time via `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` so the
//!   exception filter itself never acquires the Windows loader lock.
//! - **Zero heap allocation, zero locks, zero `tracing` inside the exception filter**:
//!   all formatting and UTF-16 path assembly operate strictly on stack-allocated arrays,
//!   and optional minidump generation coordinates with `diagnostics::write_minidump`
//!   through a single lock-free `AtomicBool` CAS (`try_acquire_dbghelp_dump`).

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use loom_pal_api::PalError;
use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, GENERIC_READ, GENERIC_WRITE, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FlushFileBuffers,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES, WriteFile,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleHandleExW,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId,
};
use windows_sys::core::BOOL;

use crate::diagnostics::{release_dbghelp_dump, try_acquire_dbghelp_dump};
use crate::handle::OwnedModule;

/// Environment variable opting into native crash `.dmp` generation at startup.
const CRASH_MINIDUMP_ENV: &str = "LOOM_CRASH_MINIDUMP";

/// Maximum accepted UTF-16 length for the pre-encoded crash directory (including trailing `\`).
///
/// Leaves ample headroom inside [`PATH_BUF_CAPACITY`] (`2048` UTF-16 code units) for
/// `loom-crash-<pid>-<tid>-<tick>.{txt,dmp}\0`.
const MAX_CRASH_DIR_UTF16: usize = 1900;

/// Fixed stack UTF-16 path buffer capacity used inside the exception filter.
const PATH_BUF_CAPACITY: usize = 2048;

/// Fixed stack ASCII crash record buffer capacity used inside the exception filter.
const RECORD_BUF_CAPACITY: usize = 768;

/// Win32 `MINIDUMP_TYPE` flags for opt-in crash minidumps.
const MINIDUMP_NORMAL: u32 = 0x0000_0000;
const MINIDUMP_WITH_UNLOADED_MODULES: u32 = 0x0000_0020;
const MINIDUMP_WITH_THREAD_INFO: u32 = 0x0000_1000;
const CRASH_MINIDUMP_TYPE: u32 =
    MINIDUMP_NORMAL | MINIDUMP_WITH_THREAD_INFO | MINIDUMP_WITH_UNLOADED_MODULES;

/// Whether [`install_native_crash_handler`] has successfully installed the filter.
static CRASH_HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Re-entrancy guard preventing recursive crash loops if the exception filter itself faults.
static IN_CRASH_HANDLER: AtomicBool = AtomicBool::new(false);

/// Pre-encoded UTF-16 crash directory guaranteed to end with `\` (no trailing NUL).
static CRASH_DIR_WIDE: OnceLock<Box<[u16]>> = OnceLock::new();

/// Static application version recorded in crash summaries.
static APP_VERSION: OnceLock<&'static str> = OnceLock::new();

/// Whether opt-in crash minidumps are active (`LOOM_CRASH_MINIDUMP` enabled and resolved).
static CRASH_MINIDUMP_ENABLED: AtomicBool = AtomicBool::new(false);

/// Pinned `dbghelp.dll` module loaded strictly from `System32` when minidumps are opted-in.
///
/// Stored in a `OnceLock` so `FreeLibrary` is never called while [`MINIDUMP_WRITE_DUMP_FN`]
/// remains published.
static DBGHELP_MODULE: OnceLock<OwnedModule> = OnceLock::new();

/// Pre-resolved `dbghelp.dll!MiniDumpWriteDump` function pointer (`0` when disabled/unavailable).
static MINIDUMP_WRITE_DUMP_FN: AtomicUsize = AtomicUsize::new(0);

/// Win32 `MINIDUMP_EXCEPTION_INFORMATION` (`#include <pshpack4.h>` in `minidumpapiset.h`).
#[repr(C, packed(4))]
struct MiniDumpExceptionInformation {
    thread_id: u32,
    exception_pointers: *mut EXCEPTION_POINTERS,
    client_pointers: BOOL,
}

type CrashMiniDumpWriteDumpFn = unsafe extern "system" fn(
    h_process: HANDLE,
    process_id: u32,
    h_file: HANDLE,
    dump_type: u32,
    exception_param: *const c_void,
    user_stream_param: *const c_void,
    callback_param: *const c_void,
) -> BOOL;

/// Stack-only crash metadata formatted into the privacy-safe ASCII record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CrashRecordData<'a> {
    app_version: &'a str,
    arch: &'a str,
    pid: u32,
    tid: u32,
    tick_ms: u64,
    exception_code: u32,
    exception_flags: u32,
    exception_address: u64,
    module_base: Option<u64>,
}

/// Zero-allocation stack guard resetting [`IN_CRASH_HANDLER`] on exit from the filter.
struct ReentrancyGuard;

impl ReentrancyGuard {
    #[inline]
    fn try_enter() -> Option<Self> {
        IN_CRASH_HANDLER
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for ReentrancyGuard {
    #[inline]
    fn drop(&mut self) {
        IN_CRASH_HANDLER.store(false, Ordering::Release);
    }
}

/// Zero-allocation stack guard releasing the lock-free `dbghelp.dll` concurrency gate.
struct DbgHelpCrashGateGuard;

impl DbgHelpCrashGateGuard {
    #[inline]
    fn try_acquire() -> Option<Self> {
        if try_acquire_dbghelp_dump() {
            Some(Self)
        } else {
            None
        }
    }
}

impl Drop for DbgHelpCrashGateGuard {
    #[inline]
    fn drop(&mut self) {
        release_dbghelp_dump();
    }
}

/// Installs Loom's process-wide zero-allocation Windows native crash diagnostics handler.
///
/// This function is idempotent: once installed, subsequent calls return `Ok(())` without
/// modifying state or performing any I/O. Installation performs **zero disk I/O** so cold
/// startup remains unaffected; the crash directory is created lazily only if an unhandled
/// exception actually occurs.
///
/// # Errors
///
/// Returns [`PalError::InvalidArgument`] if `crash_dir` is empty, whitespace-only, contains
/// interior NUL characters, or exceeds `1899` UTF-16 code units after trailing-separator
/// normalization.
pub fn install_native_crash_handler(
    crash_dir: &Path,
    app_version: &'static str,
) -> Result<(), PalError> {
    if CRASH_HANDLER_INSTALLED.load(Ordering::Acquire) {
        return Ok(());
    }

    let encoded_dir = encode_crash_dir_wide(crash_dir)?;

    if CRASH_HANDLER_INSTALLED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }

    let _ = CRASH_DIR_WIDE.set(encoded_dir);
    let _ = APP_VERSION.set(app_version);

    let minidump_opt_in = std::env::var(CRASH_MINIDUMP_ENV)
        .ok()
        .is_some_and(|raw| parse_env_bool(&raw));
    if minidump_opt_in {
        preload_dbghelp_for_crash_dump();
    }

    // SAFETY: `unhandled_exception_filter` has the exact `LPTOP_LEVEL_EXCEPTION_FILTER`
    // calling convention and accesses only pre-initialized lock-free statics and stack
    // buffers.
    unsafe {
        SetUnhandledExceptionFilter(Some(unhandled_exception_filter));
    }

    Ok(())
}

/// Pre-loads `dbghelp.dll` strictly from `System32` and caches `MiniDumpWriteDump`
/// so the exception filter never calls `LoadLibrary`.
fn preload_dbghelp_for_crash_dump() {
    let Ok(module) = OwnedModule::load("dbghelp.dll") else {
        return;
    };
    let Some(proc_addr) = module.proc_addr(b"MiniDumpWriteDump\0") else {
        return;
    };
    let fn_addr = proc_addr as usize;
    if fn_addr == 0 {
        return;
    }

    // Pin the loaded module before publishing the function pointer and opt-in flag.
    if DBGHELP_MODULE.set(module).is_ok() {
        MINIDUMP_WRITE_DUMP_FN.store(fn_addr, Ordering::Release);
        CRASH_MINIDUMP_ENABLED.store(true, Ordering::Release);
    }
}

/// Parses an environment-variable boolean (`"1"`, `"true"`, `"yes"`, ASCII case-insensitive).
#[inline]
fn parse_env_bool(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("yes")
}

/// Validates and pre-encodes `crash_dir` into a UTF-16 slice guaranteed to end with `\`.
fn encode_crash_dir_wide(crash_dir: &Path) -> Result<Box<[u16]>, PalError> {
    let mut wide: Vec<u16> = crash_dir.as_os_str().encode_wide().collect();
    if wide.is_empty()
        || wide
            .iter()
            .all(|&ch| ch == u16::from(b' ') || ch == u16::from(b'\t'))
    {
        return Err(PalError::InvalidArgument(
            "crash diagnostics directory path must not be empty".into(),
        ));
    }
    if wide.contains(&0) {
        return Err(PalError::InvalidArgument(
            "crash diagnostics directory path must not contain NUL characters".into(),
        ));
    }

    // Normalize `/` to `\` so stack-buffer ancestor creation handles all separators uniformly.
    for unit in &mut wide {
        if *unit == u16::from(b'/') {
            *unit = u16::from(b'\\');
        }
    }
    if wide.last() != Some(&u16::from(b'\\')) {
        wide.push(u16::from(b'\\'));
    }

    if wide.len() >= MAX_CRASH_DIR_UTF16 {
        return Err(PalError::InvalidArgument(format!(
            "crash diagnostics directory path exceeds maximum length ({} >= {MAX_CRASH_DIR_UTF16} UTF-16 code units)",
            wide.len()
        )));
    }

    Ok(wide.into_boxed_slice())
}

/// Win32 top-level unhandled exception filter.
///
/// Strictly zero heap allocation, zero locks, zero `tracing`, and zero `LoadLibrary`.
unsafe extern "system" fn unhandled_exception_filter(
    exception_pointers: *const EXCEPTION_POINTERS,
) -> i32 {
    let Some(_reentrancy_guard) = ReentrancyGuard::try_enter() else {
        return EXCEPTION_CONTINUE_SEARCH;
    };

    // `OnceLock::get()` is a single atomic acquire load with zero locking or allocation.
    let Some(dir_wide) = CRASH_DIR_WIDE.get() else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    let app_version = APP_VERSION.get().copied().unwrap_or("unknown");

    // SAFETY: `GetCurrentProcessId`, `GetCurrentThreadId`, and `GetTickCount64` take no
    // pointers and perform no allocations or locks.
    let pid = unsafe { GetCurrentProcessId() };
    let tid = unsafe { GetCurrentThreadId() };
    let tick_ms = unsafe { GetTickCount64() };

    let (exception_code, exception_flags, exception_address) =
        extract_exception_fields(exception_pointers);
    let module_base = resolve_module_base(exception_address);

    let data = CrashRecordData {
        app_version,
        arch: std::env::consts::ARCH,
        pid,
        tid,
        tick_ms,
        exception_code,
        exception_flags,
        exception_address,
        module_base,
    };

    let mut path_buf = [0u16; PATH_BUF_CAPACITY];
    let mut record_buf = [0u8; RECORD_BUF_CAPACITY];

    if !ensure_safe_crash_dir_wide(dir_wide, &mut path_buf) {
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let _ = write_crash_record_into_verified_dir(dir_wide, &data, &mut path_buf, &mut record_buf);

    if CRASH_MINIDUMP_ENABLED.load(Ordering::Acquire) {
        let fn_addr = MINIDUMP_WRITE_DUMP_FN.load(Ordering::Acquire);
        if fn_addr != 0 {
            write_crash_minidump_into_verified_dir(
                dir_wide,
                pid,
                tid,
                tick_ms,
                exception_pointers,
                fn_addr,
                &mut path_buf,
            );
        }
    }

    EXCEPTION_CONTINUE_SEARCH
}

/// Defensively extracts `(exception_code, exception_flags, exception_address)` from
/// `EXCEPTION_POINTERS`, returning zeroes if any pointer is null.
fn extract_exception_fields(exception_pointers: *const EXCEPTION_POINTERS) -> (u32, u32, u64) {
    if exception_pointers.is_null() {
        return (0, 0, 0);
    }
    // SAFETY: `exception_pointers` was checked for null and is provided by the OS
    // exception dispatcher for the duration of `unhandled_exception_filter`.
    let record_ptr = unsafe { (*exception_pointers).ExceptionRecord };
    if record_ptr.is_null() {
        return (0, 0, 0);
    }
    // SAFETY: `record_ptr` was checked for null and points to a valid `EXCEPTION_RECORD`.
    let (code, flags, addr) = unsafe {
        (
            (*record_ptr).ExceptionCode as u32,
            (*record_ptr).ExceptionFlags,
            (*record_ptr).ExceptionAddress as usize as u64,
        )
    };
    (code, flags, addr)
}

/// Resolves the base address of the module containing `address` without modifying its refcount.
fn resolve_module_base(address: u64) -> Option<u64> {
    if address == 0 {
        return None;
    }
    let mut module: HMODULE = ptr::null_mut();
    // SAFETY: `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT`
    // interprets the second parameter as an instruction/data address and writes the containing
    // module base into stack local `module` without incrementing its refcount.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            (address as usize) as *const u16,
            &mut module,
        )
    };
    if ok != 0 && !module.is_null() {
        Some(module as usize as u64)
    } else {
        None
    }
}

/// Returns `true` iff raw `GetFileAttributesW` flags describe a real, non-reparse directory.
#[inline]
fn is_safe_crash_dir_attributes(attrs: u32) -> bool {
    attrs != INVALID_FILE_ATTRIBUTES
        && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
        && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0
}

/// Computes the UTF-16 slice length of `dir_wide` with any non-root trailing `\` trimmed.
fn trim_dir_trailing_sep(dir_wide: &[u16]) -> usize {
    let mut len = dir_wide.len();
    while len > 1 && dir_wide[len - 1] == u16::from(b'\\') {
        // Preserve drive root `X:\` and extended drive root `\\?\X:\`.
        let is_drive_root = len == 3 && dir_wide[1] == u16::from(b':');
        let is_extended_drive_root = len == 7
            && dir_wide[0] == u16::from(b'\\')
            && dir_wide[1] == u16::from(b'\\')
            && dir_wide[2] == u16::from(b'?')
            && dir_wide[3] == u16::from(b'\\')
            && dir_wide[5] == u16::from(b':');
        if is_drive_root || is_extended_drive_root {
            break;
        }
        len -= 1;
    }
    len
}

/// Computes the starting UTF-16 offset past any Windows drive, UNC, or `\\?\` prefix.
fn ancestor_scan_start(buf: &[u16]) -> usize {
    let sep = u16::from(b'\\');
    let colon = u16::from(b':');
    let qmark = u16::from(b'?');

    // `\\?\UNC\server\share\...`
    if buf.len() >= 8
        && buf[0] == sep
        && buf[1] == sep
        && buf[2] == qmark
        && buf[3] == sep
        && buf[4].eq(&u16::from(b'U'))
        && buf[5].eq(&u16::from(b'N'))
        && buf[6].eq(&u16::from(b'C'))
        && buf[7] == sep
    {
        return skip_two_segments(buf, 8);
    }

    // `\\?\X:\...`
    if buf.len() >= 7
        && buf[0] == sep
        && buf[1] == sep
        && buf[2] == qmark
        && buf[3] == sep
        && buf[5] == colon
        && buf[6] == sep
    {
        return 7;
    }

    // `\\server\share\...`
    if buf.len() >= 2 && buf[0] == sep && buf[1] == sep {
        return skip_two_segments(buf, 2);
    }

    // `X:\...`
    if buf.len() >= 3 && buf[1] == colon && buf[2] == sep {
        return 3;
    }

    // `\...`
    if !buf.is_empty() && buf[0] == sep {
        return 1;
    }

    0
}

fn skip_two_segments(buf: &[u16], start: usize) -> usize {
    let sep = u16::from(b'\\');
    let mut idx = start;
    let mut skipped = 0usize;
    while idx < buf.len() {
        if buf[idx] == sep {
            skipped += 1;
            idx += 1;
            if skipped == 2 {
                return idx;
            }
        } else {
            idx += 1;
        }
    }
    buf.len()
}

/// Ensures `dir_wide` (and any missing ancestor directories) exists as a real non-reparse
/// directory using strictly `scratch` with zero heap allocations.
fn ensure_safe_crash_dir_wide(dir_wide: &[u16], scratch: &mut [u16]) -> bool {
    let dir_len = trim_dir_trailing_sep(dir_wide);
    if dir_len == 0 || dir_len >= scratch.len() {
        return false;
    }

    scratch[..dir_len].copy_from_slice(&dir_wide[..dir_len]);
    scratch[dir_len] = 0;

    // Fast path: directory already exists.
    // SAFETY: `scratch[..=dir_len]` is a valid null-terminated UTF-16 path.
    let existing_attrs = unsafe { GetFileAttributesW(scratch.as_ptr()) };
    if existing_attrs != INVALID_FILE_ATTRIBUTES {
        return is_safe_crash_dir_attributes(existing_attrs);
    }

    // Slow path: create any missing ancestor components in-place inside `scratch`.
    let sep = u16::from(b'\\');
    let scan_start = ancestor_scan_start(&scratch[..dir_len]);
    for idx in scan_start..dir_len {
        if idx > scan_start && scratch[idx] == sep {
            scratch[idx] = 0;
            // SAFETY: `scratch[..=idx]` is a valid null-terminated UTF-16 ancestor path.
            let attrs = unsafe { GetFileAttributesW(scratch.as_ptr()) };
            if attrs == INVALID_FILE_ATTRIBUTES {
                // SAFETY: Creating a missing ancestor directory with default security attributes.
                let _ = unsafe { CreateDirectoryW(scratch.as_ptr(), ptr::null()) };
            } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                scratch[idx] = sep;
                return false;
            }
            scratch[idx] = sep;
        }
    }

    // Create the leaf crash directory itself (ignoring `ERROR_ALREADY_EXISTS`).
    // SAFETY: `scratch[..=dir_len]` is a valid null-terminated UTF-16 directory path.
    let _ = unsafe { CreateDirectoryW(scratch.as_ptr(), ptr::null()) };

    // Re-check final attributes to guarantee a real directory and reject reparse points.
    // SAFETY: `scratch[..=dir_len]` is a valid null-terminated UTF-16 path.
    let final_attrs = unsafe { GetFileAttributesW(scratch.as_ptr()) };
    is_safe_crash_dir_attributes(final_attrs)
}

/// Ensures `dir_wide` is a safe non-reparse directory and writes the formatted ASCII crash
/// record to `<dir_wide>loom-crash-<pid>-<tid>-<tick>.txt` using strictly stack buffers.
#[cfg_attr(not(test), allow(dead_code))]
fn write_crash_record_to_dir(
    dir_wide: &[u16],
    data: &CrashRecordData<'_>,
    path_buf: &mut [u16],
    record_buf: &mut [u8],
) -> bool {
    if !ensure_safe_crash_dir_wide(dir_wide, path_buf) {
        return false;
    }
    write_crash_record_into_verified_dir(dir_wide, data, path_buf, record_buf)
}

/// Writes the formatted ASCII crash record into an already-verified non-reparse `dir_wide`.
fn write_crash_record_into_verified_dir(
    dir_wide: &[u16],
    data: &CrashRecordData<'_>,
    path_buf: &mut [u16],
    record_buf: &mut [u8],
) -> bool {
    let record_len = format_crash_record_to_buf(data, record_buf);
    if build_crash_file_path_wide(
        dir_wide,
        data.pid,
        data.tid,
        data.tick_ms,
        b".txt",
        path_buf,
    )
    .is_none()
    {
        return false;
    }

    // SAFETY: `path_buf` is null-terminated UTF-16; `CREATE_NEW` enforces exclusive file
    // creation and `FILE_FLAG_OPEN_REPARSE_POINT` prevents reparse traversal.
    let handle = unsafe {
        CreateFileW(
            path_buf.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ,
            ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return false;
    }

    let ok = write_all_raw_handle(handle, &record_buf[..record_len]);
    // SAFETY: `handle` is a valid open writable file handle.
    unsafe {
        FlushFileBuffers(handle);
        CloseHandle(handle);
    }
    ok
}

/// Writes an opt-in native crash minidump into an already-verified non-reparse `dir_wide`.
fn write_crash_minidump_into_verified_dir(
    dir_wide: &[u16],
    pid: u32,
    tid: u32,
    tick_ms: u64,
    exception_pointers: *const EXCEPTION_POINTERS,
    fn_addr: usize,
    path_buf: &mut [u16],
) {
    let Some(_gate) = DbgHelpCrashGateGuard::try_acquire() else {
        return;
    };

    if build_crash_file_path_wide(dir_wide, pid, tid, tick_ms, b".dmp", path_buf).is_none() {
        return;
    }

    // SAFETY: `path_buf` is null-terminated UTF-16; `CREATE_NEW` enforces exclusive creation,
    // `dwShareMode = 0` prevents concurrent external reads during write, and
    // `FILE_FLAG_OPEN_REPARSE_POINT` prevents reparse traversal.
    let handle = unsafe {
        CreateFileW(
            path_buf.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return;
    }

    let exc_info = MiniDumpExceptionInformation {
        thread_id: tid,
        exception_pointers: exception_pointers.cast_mut(),
        client_pointers: FALSE,
    };
    let exc_info_ptr = if exception_pointers.is_null() {
        ptr::null()
    } else {
        (&exc_info as *const MiniDumpExceptionInformation).cast::<c_void>()
    };

    // SAFETY: `fn_addr` was resolved from `System32\dbghelp.dll` export `MiniDumpWriteDump`
    // during startup while `DBGHELP_MODULE` pins the module for the lifetime of the process.
    let write_dump: CrashMiniDumpWriteDumpFn = unsafe {
        std::mem::transmute::<*const c_void, CrashMiniDumpWriteDumpFn>(fn_addr as *const c_void)
    };

    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle, `handle` is
    // an open writable file handle, and `exc_info` lives on the stack for the full call.
    unsafe {
        let _ = write_dump(
            GetCurrentProcess(),
            pid,
            handle,
            CRASH_MINIDUMP_TYPE,
            exc_info_ptr,
            ptr::null(),
            ptr::null(),
        );
        CloseHandle(handle);
    }
}

/// Writes `bytes` completely to a raw Win32 file handle using zero allocations.
fn write_all_raw_handle(handle: HANDLE, bytes: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let remaining = &bytes[offset..];
        let chunk_len = remaining.len().min(u32::MAX as usize) as u32;
        let mut written: u32 = 0;
        // SAFETY: `handle` is a valid writable file handle and `remaining` is valid for `chunk_len`.
        let ok = unsafe {
            WriteFile(
                handle,
                remaining.as_ptr(),
                chunk_len,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 || written == 0 {
            return false;
        }
        offset += written as usize;
    }
    true
}

// ---------------------------------------------------------------------------
// Zero-allocation stack formatters (UTF-16 paths and ASCII crash records)
// ---------------------------------------------------------------------------

/// Fixed-capacity zero-allocation UTF-16 path builder.
struct StackWideWriter<'a> {
    buf: &'a mut [u16],
    len: usize,
    overflowed: bool,
}

impl<'a> StackWideWriter<'a> {
    #[inline]
    fn new(buf: &'a mut [u16]) -> Self {
        Self {
            buf,
            len: 0,
            overflowed: false,
        }
    }

    fn push_wide(&mut self, units: &[u16]) {
        if self.overflowed {
            return;
        }
        let Some(end) = self.len.checked_add(units.len()) else {
            self.overflowed = true;
            return;
        };
        if end > self.buf.len() {
            self.overflowed = true;
            return;
        }
        self.buf[self.len..end].copy_from_slice(units);
        self.len = end;
    }

    fn push_ascii(&mut self, bytes: &[u8]) {
        if self.overflowed {
            return;
        }
        let Some(end) = self.len.checked_add(bytes.len()) else {
            self.overflowed = true;
            return;
        };
        if end > self.buf.len() {
            self.overflowed = true;
            return;
        }
        for (dst, &byte) in self.buf[self.len..end].iter_mut().zip(bytes.iter()) {
            *dst = u16::from(byte);
        }
        self.len = end;
    }

    fn push_u64_dec(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut pos = digits.len();
        loop {
            pos -= 1;
            digits[pos] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.push_ascii(&digits[pos..]);
    }

    /// Writes the terminating UTF-16 NUL and returns the length excluding NUL, or `None` on overflow.
    fn finish_nul(self) -> Option<usize> {
        if self.overflowed || self.len >= self.buf.len() {
            return None;
        }
        self.buf[self.len] = 0;
        Some(self.len)
    }
}

/// Builds `<dir_wide>loom-crash-<pid>-<tid>-<tick><ext>\0` in `out` with zero allocations.
fn build_crash_file_path_wide(
    dir_wide: &[u16],
    pid: u32,
    tid: u32,
    tick_ms: u64,
    ext_ascii: &[u8],
    out: &mut [u16],
) -> Option<usize> {
    let mut writer = StackWideWriter::new(out);
    writer.push_wide(dir_wide);
    writer.push_ascii(b"loom-crash-");
    writer.push_u64_dec(u64::from(pid));
    writer.push_ascii(b"-");
    writer.push_u64_dec(u64::from(tid));
    writer.push_ascii(b"-");
    writer.push_u64_dec(tick_ms);
    writer.push_ascii(ext_ascii);
    writer.finish_nul()
}

/// Fixed-capacity zero-allocation ASCII buffer writer with safe truncation.
struct StackAsciiWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> StackAsciiWriter<'a> {
    #[inline]
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    #[inline]
    fn push_byte(&mut self, byte: u8) {
        if self.len < self.buf.len() {
            self.buf[self.len] = byte;
            self.len += 1;
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.len);
        let to_copy = avail.min(bytes.len());
        if to_copy > 0 {
            self.buf[self.len..self.len + to_copy].copy_from_slice(&bytes[..to_copy]);
            self.len += to_copy;
        }
    }

    /// Writes printable ASCII characters (`0x20..=0x7E`), substituting `?` for other bytes.
    fn push_sanitized_ascii(&mut self, text: &str) {
        for byte in text.bytes() {
            let safe = if (0x20..=0x7E).contains(&byte) {
                byte
            } else {
                b'?'
            };
            self.push_byte(safe);
        }
    }

    fn push_u64_dec(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut pos = digits.len();
        loop {
            pos -= 1;
            digits[pos] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.push_bytes(&digits[pos..]);
    }

    fn push_hex_fixed(&mut self, value: u64, width: usize) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let clamped_width = width.min(16);
        let mut digits = [b'0'; 16];
        let mut v = value;
        for idx in (0..16).rev() {
            digits[idx] = HEX[(v & 0xF) as usize];
            v >>= 4;
        }
        let mut start = 16 - clamped_width;
        // Never silently truncate significant non-zero upper hex digits.
        if let Some(first_nonzero) = digits.iter().position(|&d| d != b'0')
            && first_nonzero < start
        {
            start = first_nonzero;
        }
        self.push_bytes(b"0x");
        self.push_bytes(&digits[start..]);
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }
}

/// Formats a concise, privacy-safe ASCII crash record into `out`, returning bytes written.
///
/// Strictly omits file paths, usernames, hostnames, command lines, and process lists.
fn format_crash_record_to_buf(data: &CrashRecordData<'_>, out: &mut [u8]) -> usize {
    let module_rva = data
        .module_base
        .and_then(|base| data.exception_address.checked_sub(base));

    let mut w = StackAsciiWriter::new(out);
    w.push_bytes(b"loom_crash_record=1\n");
    w.push_bytes(b"version=");
    w.push_sanitized_ascii(data.app_version);
    w.push_byte(b'\n');
    w.push_bytes(b"arch=");
    w.push_sanitized_ascii(data.arch);
    w.push_byte(b'\n');
    w.push_bytes(b"pid=");
    w.push_u64_dec(u64::from(data.pid));
    w.push_byte(b'\n');
    w.push_bytes(b"tid=");
    w.push_u64_dec(u64::from(data.tid));
    w.push_byte(b'\n');
    w.push_bytes(b"tick_ms=");
    w.push_u64_dec(data.tick_ms);
    w.push_byte(b'\n');
    w.push_bytes(b"exception_code=");
    w.push_hex_fixed(u64::from(data.exception_code), 8);
    w.push_byte(b'\n');
    w.push_bytes(b"exception_flags=");
    w.push_hex_fixed(u64::from(data.exception_flags), 8);
    w.push_byte(b'\n');
    w.push_bytes(b"exception_address=");
    w.push_hex_fixed(data.exception_address, 16);
    w.push_byte(b'\n');
    w.push_bytes(b"module_base=");
    match data.module_base {
        Some(base) => w.push_hex_fixed(base, 16),
        None => w.push_bytes(b"unavailable"),
    }
    w.push_byte(b'\n');
    w.push_bytes(b"module_rva=");
    match module_rva {
        Some(rva) => w.push_hex_fixed(rva, 8),
        None => w.push_bytes(b"unavailable"),
    }
    w.push_byte(b'\n');
    w.len()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::mem::{offset_of, size_of};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    use windows_sys::Win32::System::Diagnostics::Debug::MINIDUMP_EXCEPTION_INFORMATION;

    use super::*;
    use crate::diagnostics::lock_dbghelp_for_test;

    static CRASH_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempCrashTestDir(PathBuf);

    impl TempCrashTestDir {
        fn new(label: &str) -> Self {
            let seq = CRASH_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "loom-crash-test-{label}-{}-{seq}",
                std::process::id()
            ));
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempCrashTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn format_crash_record_to_buf_formats_exact_fields_rva_and_truncates_safely() {
        let data = CrashRecordData {
            app_version: "0.1.0",
            arch: "x86_64",
            pid: 4242,
            tid: 8192,
            tick_ms: 987_654_321,
            exception_code: 0xC000_0005,
            exception_flags: 0x0000_0001,
            exception_address: 0x0000_7FF7_1234_5678,
            module_base: Some(0x0000_7FF7_1234_0000),
        };

        let mut buf = [0u8; RECORD_BUF_CAPACITY];
        let written = format_crash_record_to_buf(&data, &mut buf);
        let text = std::str::from_utf8(&buf[..written]).expect("crash record must be valid ASCII");
        let expected = concat!(
            "loom_crash_record=1\n",
            "version=0.1.0\n",
            "arch=x86_64\n",
            "pid=4242\n",
            "tid=8192\n",
            "tick_ms=987654321\n",
            "exception_code=0xC0000005\n",
            "exception_flags=0x00000001\n",
            "exception_address=0x00007FF712345678\n",
            "module_base=0x00007FF712340000\n",
            "module_rva=0x00005678\n",
        );
        assert_eq!(text, expected);

        // Unavailable module base (or underflowing base > address) reports `unavailable` cleanly.
        let no_module = CrashRecordData {
            module_base: None,
            ..data
        };
        let n = format_crash_record_to_buf(&no_module, &mut buf);
        let no_mod_text = std::str::from_utf8(&buf[..n]).expect("valid ASCII");
        assert!(no_mod_text.contains("module_base=unavailable\n"));
        assert!(no_mod_text.contains("module_rva=unavailable\n"));

        let underflow_module = CrashRecordData {
            exception_address: 0x1000,
            module_base: Some(0x2000),
            ..data
        };
        let n_under = format_crash_record_to_buf(&underflow_module, &mut buf);
        let under_text = std::str::from_utf8(&buf[..n_under]).expect("valid ASCII");
        assert!(under_text.contains("module_base=0x0000000000002000\n"));
        assert!(under_text.contains("module_rva=unavailable\n"));

        // Truncation safety on tiny stack buffers must never panic or overflow.
        let mut tiny = [0u8; 32];
        let tiny_len = format_crash_record_to_buf(&data, &mut tiny);
        assert_eq!(tiny_len, 32);
        assert_eq!(&tiny[..tiny_len], &expected.as_bytes()[..32]);

        let mut empty = [0u8; 0];
        assert_eq!(format_crash_record_to_buf(&data, &mut empty), 0);
    }

    #[test]
    fn stack_wide_path_encoding_and_filename_construction_enforce_bounds() {
        // Empty, whitespace-only, and NUL-containing paths are rejected.
        assert!(matches!(
            encode_crash_dir_wide(Path::new("")),
            Err(PalError::InvalidArgument(_))
        ));
        assert!(matches!(
            encode_crash_dir_wide(Path::new("   \t  ")),
            Err(PalError::InvalidArgument(_))
        ));
        let nul_os = OsString::from_wide(&[u16::from(b'C'), u16::from(b':'), 0, u16::from(b'a')]);
        assert!(matches!(
            encode_crash_dir_wide(Path::new(&nul_os)),
            Err(PalError::InvalidArgument(_))
        ));

        // Normalizes forward slashes and appends trailing `\`.
        let encoded = encode_crash_dir_wide(Path::new("C:/Temp/Loom/crashes"))
            .expect("valid crash dir encodes cleanly");
        assert_eq!(
            OsString::from_wide(&encoded),
            OsString::from(r"C:\Temp\Loom\crashes\")
        );

        // Exact boundary check: 1899 UTF-16 units (including trailing `\`) succeeds, 1900 fails.
        let max_ok = format!(r"C:\{}", "a".repeat(MAX_CRASH_DIR_UTF16 - 5));
        let max_ok_encoded =
            encode_crash_dir_wide(Path::new(&max_ok)).expect("1899 UTF-16 units must fit");
        assert_eq!(max_ok_encoded.len(), MAX_CRASH_DIR_UTF16 - 1);

        let too_long = format!(r"C:\{}", "a".repeat(MAX_CRASH_DIR_UTF16 - 4));
        assert!(matches!(
            encode_crash_dir_wide(Path::new(&too_long)),
            Err(PalError::InvalidArgument(_))
        ));

        // Stack UTF-16 filename construction for `.txt` and `.dmp`.
        let mut path_buf = [0u16; PATH_BUF_CAPACITY];
        let txt_len = build_crash_file_path_wide(&encoded, 123, 456, 7890, b".txt", &mut path_buf)
            .expect("txt path fits");
        assert_eq!(path_buf[txt_len], 0);
        assert_eq!(
            OsString::from_wide(&path_buf[..txt_len]),
            OsString::from(r"C:\Temp\Loom\crashes\loom-crash-123-456-7890.txt")
        );

        let dmp_len = build_crash_file_path_wide(&encoded, 123, 456, 7890, b".dmp", &mut path_buf)
            .expect("dmp path fits");
        assert_eq!(path_buf[dmp_len], 0);
        assert_eq!(
            OsString::from_wide(&path_buf[..dmp_len]),
            OsString::from(r"C:\Temp\Loom\crashes\loom-crash-123-456-7890.dmp")
        );

        // Overflowing output buffer fails cleanly with `None`.
        let mut small_buf = [0u16; 16];
        assert_eq!(
            build_crash_file_path_wide(&encoded, 123, 456, 7890, b".txt", &mut small_buf),
            None
        );
    }

    #[test]
    fn parse_env_bool_recognizes_truthy_and_rejects_falsy_values() {
        for truthy in ["1", "true", "TRUE", "True", "yes", "YES", "  YeS \t\n"] {
            assert!(
                parse_env_bool(truthy),
                "expected `{truthy}` to parse as true"
            );
        }
        for falsy in [
            "", "   ", "0", "false", "FALSE", "no", "NO", "2", "on", "enabled",
        ] {
            assert!(
                !parse_env_bool(falsy),
                "expected `{falsy}` to parse as false"
            );
        }
    }

    #[test]
    fn minidump_exception_information_abi_layout_matches_windows_sdk() {
        // `#include <pshpack4.h>` in `minidumpapiset.h`:
        // ThreadId at 0 (4 bytes), ExceptionPointers at 4 (pointer width),
        // ClientPointers at 4 + pointer width (4 bytes).
        assert_eq!(offset_of!(MiniDumpExceptionInformation, thread_id), 0);
        assert_eq!(
            offset_of!(MiniDumpExceptionInformation, exception_pointers),
            4
        );
        assert_eq!(
            offset_of!(MiniDumpExceptionInformation, client_pointers),
            4 + size_of::<*mut EXCEPTION_POINTERS>()
        );
        assert_eq!(
            size_of::<MiniDumpExceptionInformation>(),
            8 + size_of::<*mut EXCEPTION_POINTERS>()
        );
        assert_eq!(
            size_of::<MiniDumpExceptionInformation>(),
            size_of::<MINIDUMP_EXCEPTION_INFORMATION>(),
            "packed(4) ABI size must match windows-sys MINIDUMP_EXCEPTION_INFORMATION"
        );
    }

    #[test]
    fn write_crash_record_to_dir_creates_nested_dir_enforces_create_new_and_rejects_reparse() {
        // Attribute helper strictly rejects reparse points and regular files.
        assert!(is_safe_crash_dir_attributes(FILE_ATTRIBUTE_DIRECTORY));
        assert!(!is_safe_crash_dir_attributes(INVALID_FILE_ATTRIBUTES));
        assert!(!is_safe_crash_dir_attributes(FILE_ATTRIBUTE_NORMAL));
        assert!(!is_safe_crash_dir_attributes(FILE_ATTRIBUTE_REPARSE_POINT));
        assert!(!is_safe_crash_dir_attributes(
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT
        ));

        let root = TempCrashTestDir::new("record-write");
        let nested_dir = root
            .path()
            .join("loom")
            .join("Loom")
            .join("data")
            .join("crashes");
        let dir_wide = encode_crash_dir_wide(&nested_dir).expect("encode nested dir");
        assert!(
            !nested_dir.exists(),
            "encoding crash dir must perform zero disk I/O"
        );

        let data = CrashRecordData {
            app_version: "0.1.0",
            arch: std::env::consts::ARCH,
            pid: 9999,
            tid: 1111,
            tick_ms: 42_000,
            exception_code: 0xC000_0005,
            exception_flags: 0,
            exception_address: 0x0000_7FF6_0001_2345,
            module_base: Some(0x0000_7FF6_0001_0000),
        };

        let mut path_buf = [0u16; PATH_BUF_CAPACITY];
        let mut record_buf = [0u8; RECORD_BUF_CAPACITY];

        assert!(
            write_crash_record_to_dir(&dir_wide, &data, &mut path_buf, &mut record_buf),
            "first crash record write into missing nested directory must succeed"
        );

        let expected_file = nested_dir.join("loom-crash-9999-1111-42000.txt");
        assert!(expected_file.is_file(), "crash record file must exist");
        let content = std::fs::read_to_string(&expected_file).expect("read written crash record");
        let expected_len = format_crash_record_to_buf(&data, &mut record_buf);
        let expected_text =
            std::str::from_utf8(&record_buf[..expected_len]).expect("valid ASCII record");
        assert_eq!(content, expected_text);

        // Second write with identical `(pid, tid, tick_ms)` must fail cleanly due to `CREATE_NEW`.
        assert!(
            !write_crash_record_to_dir(&dir_wide, &data, &mut path_buf, &mut record_buf),
            "CREATE_NEW must reject overwriting an existing crash record"
        );

        // Regular file occupying the crash directory path must be rejected safely.
        let file_as_dir = root.path().join("not-a-directory");
        std::fs::write(&file_as_dir, b"occupied").expect("create regular file");
        let bad_dir_wide = encode_crash_dir_wide(&file_as_dir).expect("encode regular file path");
        assert!(
            !write_crash_record_to_dir(&bad_dir_wide, &data, &mut path_buf, &mut record_buf),
            "crash directory path occupied by a regular file must be rejected"
        );
    }

    #[test]
    fn dbghelp_crash_gate_integrates_with_diagnostics_lock_free_gate() {
        let _lock = lock_dbghelp_for_test();

        let guard =
            DbgHelpCrashGateGuard::try_acquire().expect("crash gate must acquire when idle");
        assert!(
            !try_acquire_dbghelp_dump(),
            "diagnostics gate must observe lock-free contention while crash gate is held"
        );
        assert!(
            DbgHelpCrashGateGuard::try_acquire().is_none(),
            "second crash gate acquisition must fail without blocking"
        );
        drop(guard);

        assert!(
            try_acquire_dbghelp_dump(),
            "diagnostics gate must be free immediately after crash gate drops"
        );
        assert!(
            DbgHelpCrashGateGuard::try_acquire().is_none(),
            "crash gate must observe contention when diagnostics holds dbghelp gate"
        );
        release_dbghelp_dump();

        let reacquired =
            DbgHelpCrashGateGuard::try_acquire().expect("crash gate must reacquire cleanly");
        drop(reacquired);
    }

    #[test]
    fn install_native_crash_handler_validates_is_zero_io_and_idempotent() {
        let dir = TempCrashTestDir::new("install-zero-io");
        let missing_subdir = dir.path().join("never-created-at-startup").join("crashes");

        // Before installation, invalid paths must be rejected cleanly.
        if !CRASH_HANDLER_INSTALLED.load(Ordering::Acquire) {
            assert!(matches!(
                install_native_crash_handler(Path::new(""), "0.1.0"),
                Err(PalError::InvalidArgument(_))
            ));
        }

        install_native_crash_handler(&missing_subdir, "0.1.0")
            .expect("installing crash handler must succeed");
        assert!(
            !missing_subdir.exists(),
            "install_native_crash_handler must perform zero disk I/O"
        );
        assert!(
            !dir.path().exists(),
            "install_native_crash_handler must not create parent directories"
        );

        // Idempotent repeated call returns Ok(()) cleanly.
        install_native_crash_handler(&missing_subdir, "0.1.0")
            .expect("repeated install_native_crash_handler call must be idempotent");
    }
}
