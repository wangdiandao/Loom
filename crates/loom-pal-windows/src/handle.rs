//! RAII Win32 handle/resource wrappers and verified process-opening helpers.
//!
//! Ensures Loom never holds target process handles across sampling ticks,
//! validates [`ProcessKey::create_time_100ns`] before every read or control
//! operation to eliminate Windows PID-reuse races, and centralizes RAII guards
//! for kernel handles, registry keys, dynamically loaded DLLs, and `LocalAlloc` buffers.

use std::ffi::{OsStr, c_void};
use std::mem::{size_of, transmute};
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::OnceLock;

use loom_pal_api::PalError;
use loom_types::ProcessKey;
use parking_lot::RwLock;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_ELEVATION_REQUIRED,
    ERROR_INVALID_PARAMETER, ERROR_SUCCESS, FALSE, FILETIME, FreeLibrary, GetLastError, HANDLE,
    HMODULE, INVALID_HANDLE_VALUE, LUID, LocalFree, STATUS_ACCESS_DENIED, STATUS_INVALID_CID,
    STATUS_PRIVILEGE_NOT_HELD, STATUS_PROCESS_IS_TERMINATING, STATUS_SUCCESS,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_DEBUG_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Registry::{HKEY, RegCloseKey};
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

/// NT `PROCESSINFOCLASS::ProcessSequenceNumber` (`92`, Windows 10 20H1+).
const PROCESS_SEQUENCE_NUMBER_CLASS: i32 = 92;

type FarProc = unsafe extern "system" fn() -> isize;
type FnNtQueryInformationProcess = unsafe extern "system" fn(
    process_handle: HANDLE,
    process_information_class: i32,
    process_information: *mut c_void,
    process_information_length: u32,
    return_length: *mut u32,
) -> i32;
pub(crate) type FnNtSetInformationProcess = unsafe extern "system" fn(
    process_handle: HANDLE,
    process_information_class: i32,
    process_information: *const c_void,
    process_information_length: u32,
) -> i32;

/// RAII owner of a Win32 kernel `HANDLE` that invokes `CloseHandle` on drop.
#[derive(Debug)]
pub(crate) struct OwnedHandle(HANDLE);

// Win32 kernel handles are thread-safe to transfer across threads.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Wraps a raw Win32 `HANDLE`, returning `None` for null or `INVALID_HANDLE_VALUE`.
    #[inline]
    pub(crate) fn from_raw(raw: HANDLE) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(raw))
        }
    }

    /// Returns the underlying raw `HANDLE` for immediate FFI calls.
    #[inline]
    pub(crate) fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an exclusively owned valid kernel handle.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// RAII owner of a Win32 registry `HKEY` calling `RegCloseKey` on drop.
#[derive(Debug)]
pub(crate) struct OwnedRegKey(HKEY);

impl OwnedRegKey {
    /// Wraps a raw Win32 `HKEY`, returning `None` if null.
    #[inline]
    pub(crate) fn from_raw(raw: HKEY) -> Option<Self> {
        if raw.is_null() { None } else { Some(Self(raw)) }
    }

    /// Returns the underlying raw `HKEY` for immediate FFI calls.
    #[inline]
    pub(crate) fn as_raw(&self) -> HKEY {
        self.0
    }
}

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned valid registry key handle.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

/// RAII wrapper over a dynamically loaded Win32 DLL module (`FreeLibrary` on drop).
///
/// Always loads system DLLs strictly via `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)`
/// to prevent DLL sideloading from user-writable directories.
#[derive(Debug)]
pub(crate) struct OwnedModule(HMODULE);

// Win32 HMODULE values are process-global immutable addresses safe to share across threads.
unsafe impl Send for OwnedModule {}
unsafe impl Sync for OwnedModule {}

impl OwnedModule {
    /// Loads `dll_name` strictly from `%SystemRoot%\System32`.
    pub(crate) fn load(dll_name: &str) -> Result<Self, PalError> {
        let wide = to_wide_null(dll_name);
        // SAFETY: `wide` is a valid null-terminated UTF-16 system DLL name loaded strictly from
        // `%SystemRoot%\System32` to prevent DLL sideloading from user-writable directories.
        let module =
            unsafe { LoadLibraryExW(wide.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            // SAFETY: Reads thread-local Win32 error set by `LoadLibraryExW`.
            let err = unsafe { GetLastError() };
            return Err(map_win32_error(err, None, dll_name));
        }
        Ok(Self(module))
    }

    /// Wraps an already-loaded `HMODULE` acquired via `LoadLibraryExW`.
    #[inline]
    pub(crate) fn from_raw(raw: HMODULE) -> Option<Self> {
        if raw.is_null() { None } else { Some(Self(raw)) }
    }

    /// Resolves a NUL-terminated ASCII export symbol address from this module.
    pub(crate) fn proc_addr(&self, symbol: &[u8]) -> Option<*const c_void> {
        debug_assert!(symbol.ends_with(b"\0"));
        // SAFETY: `self.0` is a loaded module and `symbol` is a null-terminated ASCII name.
        let addr = unsafe { GetProcAddress(self.0, symbol.as_ptr()) };
        addr.map(|f| f as *const c_void)
    }

    /// Resolves a NUL-terminated ASCII export symbol as a raw `FarProc` pointer.
    #[inline]
    pub(crate) fn proc_raw(&self, symbol: &[u8]) -> Option<FarProc> {
        debug_assert!(symbol.ends_with(b"\0"));
        // SAFETY: `self.0` is a loaded module and `symbol` is a null-terminated ASCII name.
        unsafe { GetProcAddress(self.0, symbol.as_ptr()) }
    }
}

impl Drop for OwnedModule {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned `HMODULE` acquired via `LoadLibraryExW`.
            unsafe {
                FreeLibrary(self.0);
            }
        }
    }
}

/// RAII guard releasing a Win32 `LocalAlloc` buffer (security descriptor, SID string, ACL)
/// via `LocalFree` on drop.
pub(crate) struct LocalAllocGuard(*mut c_void);

impl LocalAllocGuard {
    /// Creates a new guard taking ownership of a `LocalAlloc`-allocated pointer (may be null).
    #[inline]
    pub(crate) fn new(ptr: *mut c_void) -> Self {
        Self(ptr)
    }
}

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Paired with a Win32 API returning a `LocalAlloc` buffer.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

/// Converts a Win32 `FILETIME` (100-nanosecond intervals since 1601-01-01 UTC) into `u64`.
#[inline]
pub(crate) fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// Returns the current system UTC time in 100-nanosecond `FILETIME` units.
#[inline]
pub(crate) fn current_system_time_100ns() -> u64 {
    let mut ft = FILETIME::default();
    // SAFETY: `ft` is an initialized stack `FILETIME` out-parameter.
    unsafe {
        GetSystemTimeAsFileTime(&mut ft);
    }
    filetime_to_u64(ft)
}

/// Attempts once per process lifetime to activate `SeDebugPrivilege` on the current process token.
///
/// Even when Loom runs elevated as Administrator, Windows keeps `SeDebugPrivilege` disabled in the
/// primary token by default. Without enabling it, `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`
/// fails with `ERROR_ACCESS_DENIED` on `LOCAL SERVICE`, `NETWORK SERVICE`, and hardened service
/// processes whose DACLs exclude `BUILTIN\Administrators`.
///
/// On standard (non-elevated) tokens this silently returns `false` without prompting UAC.
pub(crate) fn ensure_debug_privilege_enabled() -> bool {
    static DEBUG_PRIVILEGE_ENABLED: OnceLock<bool> = OnceLock::new();
    *DEBUG_PRIVILEGE_ENABLED.get_or_init(try_enable_debug_privilege)
}

fn try_enable_debug_privilege() -> bool {
    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentProcess` returns the current process pseudo-handle; `raw_token` is an out-param.
    let ok = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut raw_token,
        )
    };
    if ok == 0 {
        return false;
    }
    let Some(token) = OwnedHandle::from_raw(raw_token) else {
        return false;
    };

    let mut luid = LUID::default();
    // SAFETY: `SE_DEBUG_NAME` is a valid static NUL-terminated UTF-16 privilege name.
    if unsafe { LookupPrivilegeValueW(ptr::null(), SE_DEBUG_NAME, &mut luid) } == 0 {
        return false;
    }

    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `token` has `TOKEN_ADJUST_PRIVILEGES` and `tp` is a valid single-entry `TOKEN_PRIVILEGES`.
    let adjusted = unsafe {
        AdjustTokenPrivileges(
            token.as_raw(),
            FALSE,
            &tp,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    // `AdjustTokenPrivileges` returns non-zero even on `ERROR_NOT_ALL_ASSIGNED`, so verify `GetLastError`.
    // SAFETY: Reads thread-local Win32 error set by `AdjustTokenPrivileges`.
    let enabled = adjusted != 0 && unsafe { GetLastError() } == ERROR_SUCCESS;
    tracing::debug!(enabled, "SeDebugPrivilege activation check completed");
    enabled
}

/// Maps a Win32 `GetLastError()` code into a structured [`PalError`].
pub(crate) fn map_win32_error(err: u32, key: Option<ProcessKey>, context: &str) -> PalError {
    match err {
        ERROR_ACCESS_DENIED | ERROR_ELEVATION_REQUIRED => PalError::ElevationRequired,
        ERROR_INVALID_PARAMETER => match key {
            Some(k) => PalError::ProcessNotFound(k),
            None => PalError::InvalidArgument(format!("{context}: invalid parameter")),
        },
        ERROR_CANCELLED => PalError::Cancelled,
        _ => PalError::OsError {
            code: err as i32,
            message: format!("{context}: Win32 error {err}"),
        },
    }
}

/// Opens a Win32 process handle with minimal requested rights and verifies its
/// kernel creation timestamp matches [`ProcessKey::create_time_100ns`].
///
/// The returned [`OwnedHandle`] closes immediately when dropped, ensuring target
/// process handles are never retained across ticks.
pub(crate) fn open_verified_process(
    key: ProcessKey,
    desired_access: u32,
) -> Result<OwnedHandle, PalError> {
    if key.pid == 0 {
        return Err(PalError::ElevationRequired);
    }

    let access = desired_access | PROCESS_QUERY_LIMITED_INFORMATION;
    // SAFETY: `OpenProcess` takes plain integer arguments and returns null on error.
    let raw = unsafe { OpenProcess(access, FALSE, key.pid) };
    let Some(handle) = OwnedHandle::from_raw(raw) else {
        // SAFETY: `GetLastError` reads thread-local last error set by `OpenProcess`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, Some(key), "OpenProcess"));
    };

    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();

    // SAFETY: `handle` is valid with `PROCESS_QUERY_LIMITED_INFORMATION` and all output
    // pointers reference initialized stack structs.
    let ok = unsafe {
        GetProcessTimes(
            handle.as_raw(),
            &mut create,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        // SAFETY: `GetLastError` reads thread-local last error set by `GetProcessTimes`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, Some(key), "GetProcessTimes"));
    }

    let actual_create_time = filetime_to_u64(create);
    if actual_create_time != key.create_time_100ns {
        return Err(PalError::ProcessIdentityMismatch(key));
    }

    Ok(handle)
}

/// Encodes a UTF-8 `&str` into a null-terminated UTF-16 `Vec<u16>` for Win32 W-APIs.
pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    let mut buf: Vec<u16> = Vec::with_capacity(s.len().saturating_add(1));
    buf.extend(s.encode_utf16());
    buf.push(0);
    buf
}

/// Encodes an [`OsStr`] into a null-terminated UTF-16 `Vec<u16>` for Win32 W-APIs.
pub(crate) fn os_str_to_wide_null(s: &OsStr) -> Vec<u16> {
    let mut buf: Vec<u16> = s.encode_wide().collect();
    buf.push(0);
    buf
}

/// Decodes a NUL-terminated UTF-16 slice into a trimmed `String`.
#[inline]
pub(crate) fn decode_wide_nul(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).trim().to_owned()
}

/// Decodes a NUL-terminated UTF-16 slice, returning `None` if empty or whitespace-only.
#[inline]
pub(crate) fn decode_wide_nul_nonempty(buf: &[u16]) -> Option<String> {
    let decoded = decode_wide_nul(buf);
    (!decoded.is_empty()).then_some(decoded)
}

/// Resolves `ntdll.dll!NtQueryInformationProcess` once for additive kernel queries.
fn nt_query_information_process() -> Option<FnNtQueryInformationProcess> {
    static FN_PTR: OnceLock<Option<FnNtQueryInformationProcess>> = OnceLock::new();
    *FN_PTR.get_or_init(|| {
        let ntdll_name = to_wide_null("ntdll.dll");
        // SAFETY: `ntdll.dll` is permanently loaded in every Windows user-mode process.
        let module = unsafe { GetModuleHandleW(ntdll_name.as_ptr()) };
        if module.is_null() {
            return None;
        }
        // SAFETY: Resolving documented `NtQueryInformationProcess` export from `ntdll.dll`.
        let proc_ptr =
            unsafe { GetProcAddress(module, c"NtQueryInformationProcess".as_ptr().cast()) }?;
        // SAFETY: `FnNtQueryInformationProcess` matches the exact NT syscall prototype.
        Some(unsafe { transmute::<FarProc, FnNtQueryInformationProcess>(proc_ptr) })
    })
}

/// Queries the kernel-assigned monotonic process sequence number via
/// `NtQueryInformationProcess(ProcessSequenceNumber = 92)` as an additive PID-reuse guard.
///
/// Returns `None` gracefully on invalid handles or older Windows builds (prior to Windows 10
/// 20H1) that do not implement information class `92`.
pub(crate) fn query_process_sequence_number(handle: HANDLE) -> Option<u64> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let query_fn = nt_query_information_process()?;
    let mut seq: u64 = 0;
    let mut return_len: u32 = 0;

    // SAFETY: `seq` is an initialized stack `u64` matching `ProcessSequenceNumber` (class 92).
    let status = unsafe {
        query_fn(
            handle,
            PROCESS_SEQUENCE_NUMBER_CLASS,
            (&mut seq as *mut u64).cast::<c_void>(),
            size_of::<u64>() as u32,
            &mut return_len,
        )
    };
    if status == STATUS_SUCCESS && (return_len == 0 || return_len as usize >= size_of::<u64>()) {
        Some(seq)
    } else {
        None
    }
}

/// Maps a Windows `NTSTATUS` code into a structured [`PalError`].
pub(crate) fn map_ntstatus_error(status: i32, key: Option<ProcessKey>, context: &str) -> PalError {
    match status {
        STATUS_ACCESS_DENIED | STATUS_PRIVILEGE_NOT_HELD => PalError::ElevationRequired,
        STATUS_PROCESS_IS_TERMINATING | STATUS_INVALID_CID => match key {
            Some(k) => PalError::ProcessNotFound(k),
            None => PalError::InvalidArgument(format!(
                "{context}: process not found (NTSTATUS 0x{:08X})",
                status as u32
            )),
        },
        _ => PalError::OsError {
            code: status,
            message: format!("{context} failed with NTSTATUS 0x{:08X}", status as u32),
        },
    }
}

/// Resolves `ntdll.dll!NtSetInformationProcess` once for kernel priority mutations.
pub(crate) fn nt_set_information_process() -> Option<FnNtSetInformationProcess> {
    static FN_PTR: OnceLock<Option<FnNtSetInformationProcess>> = OnceLock::new();
    *FN_PTR.get_or_init(|| {
        let ntdll_name = to_wide_null("ntdll.dll");
        // SAFETY: `ntdll.dll` is permanently loaded in every Windows user-mode process.
        let module = unsafe { GetModuleHandleW(ntdll_name.as_ptr()) };
        if module.is_null() {
            return None;
        }
        // SAFETY: Resolving documented `NtSetInformationProcess` export from `ntdll.dll`.
        let proc_ptr =
            unsafe { GetProcAddress(module, c"NtSetInformationProcess".as_ptr().cast()) }?;
        // SAFETY: `FnNtSetInformationProcess` matches the exact NT syscall prototype.
        Some(unsafe { transmute::<FarProc, FnNtSetInformationProcess>(proc_ptr) })
    })
}

/// Cached NT device-object (`\Device\HarddiskVolumeN`) to DOS drive-letter (`C:`) lookup map.
///
/// Populated lazily via `QueryDosDeviceW` for `A:`..=`Z:` and refreshed on cache miss so newly
/// mounted volumes or subst drives resolve without restarting Loom.
#[derive(Debug, Default)]
pub(crate) struct NtDosDriveMap {
    /// Sorted by descending NT device prefix length so longest-prefix matches win.
    entries: RwLock<Vec<(String, String)>>,
}

impl NtDosDriveMap {
    /// Creates an empty map that populates lazily on first conversion.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Converts an NT device path (e.g., `\Device\HarddiskVolume3\Windows\System32\lsass.exe`)
    /// into a Win32 DOS path (`C:\Windows\System32\lsass.exe`), refreshing the drive map once
    /// on miss.
    pub(crate) fn nt_to_dos(&self, nt_path: &str) -> Option<String> {
        let trimmed = nt_path.trim();
        if trimmed.is_empty() {
            return None;
        }

        // Fast path for non-volume NT paths (`\SystemRoot\...`, `\Device\Mup\...`, or already DOS).
        if let Some(special) = convert_special_nt_path(trimmed) {
            return Some(special);
        }

        {
            let guard = self.entries.read();
            if !guard.is_empty()
                && let Some(mapped) = convert_nt_path_with_table(trimmed, &guard)
            {
                return Some(mapped);
            }
        }

        let refreshed = query_dos_device_table();
        let mapped = convert_nt_path_with_table(trimmed, &refreshed);
        *self.entries.write() = refreshed;
        mapped
    }
}

/// Converts special NT paths that do not depend on `QueryDosDeviceW` drive mappings.
fn convert_special_nt_path(nt_path: &str) -> Option<String> {
    if let Some(rest) = strip_ascii_prefix_ignore_case(nt_path, r"\Device\Mup\") {
        return Some(format!(r"\\{rest}"));
    }
    if let Some(rest) = strip_ascii_prefix_ignore_case(nt_path, r"\Device\LanmanRedirector\") {
        // Format is typically `\;X:0\server\share\...` or `\server\share\...`.
        let cleaned = if let Some(after_semi) = rest.strip_prefix(';') {
            after_semi
                .find('\\')
                .map_or(rest, |idx| &after_semi[idx + 1..])
        } else {
            rest
        };
        return Some(format!(r"\\{cleaned}"));
    }
    if let Some(rest) = strip_ascii_prefix_ignore_case(nt_path, r"\SystemRoot\") {
        let root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| r"C:\Windows".to_owned());
        return Some(format!("{}\\{rest}", root.trim_end_matches('\\')));
    }
    if let Some(rest) = strip_ascii_prefix_ignore_case(nt_path, r"\??\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Some(rest.to_owned());
        }
    }
    let bytes = nt_path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some(nt_path.to_owned());
    }
    None
}

/// Pure helper converting an NT device path using an explicit `(nt_device_prefix, dos_drive)` table.
///
/// Matches case-insensitively on full path component boundaries (exact match or followed by `\`)
/// so `\Device\HarddiskVolume1` never accidentally matches `\Device\HarddiskVolume10\...`.
pub(crate) fn convert_nt_path_with_table(
    nt_path: &str,
    table: &[(String, String)],
) -> Option<String> {
    let trimmed = nt_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(special) = convert_special_nt_path(trimmed) {
        return Some(special);
    }

    let mut best: Option<(&str, &str)> = None;
    for (nt_prefix, dos_drive) in table {
        let prefix = nt_prefix.trim_end_matches('\\');
        if prefix.is_empty() {
            continue;
        }
        let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, prefix) else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with('\\') {
            continue;
        }
        if best.is_none_or(|(best_prefix, _)| prefix.len() > best_prefix.len()) {
            best = Some((prefix, dos_drive.as_str()));
        }
    }

    let (matched_prefix, dos_drive) = best?;
    let suffix = &trimmed[matched_prefix.len()..];
    let drive = dos_drive.trim_end_matches('\\');
    if suffix.is_empty() {
        Some(format!("{drive}\\"))
    } else {
        Some(format!("{drive}{suffix}"))
    }
}

#[inline]
fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_len = prefix.len();
    if s.len() < prefix_len || !s.is_char_boundary(prefix_len) {
        return None;
    }
    if s[..prefix_len].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix_len..])
    } else {
        None
    }
}

/// Queries `QueryDosDeviceW` for drive letters `A:` through `Z:` and returns
/// `(nt_device_prefix, "X:")` pairs sorted by descending NT prefix length.
fn query_dos_device_table() -> Vec<(String, String)> {
    let mut table = Vec::with_capacity(8);
    let mut target_buf = [0u16; 512];

    for letter in b'A'..=b'Z' {
        let device: [u16; 3] = [u16::from(letter), u16::from(b':'), 0];
        // SAFETY: `device` is a valid NUL-terminated UTF-16 drive name (`"X:"`) and
        // `target_buf` is writable for `target_buf.len()` UTF-16 code units.
        let count = unsafe {
            QueryDosDeviceW(
                device.as_ptr(),
                target_buf.as_mut_ptr(),
                target_buf.len() as u32,
            )
        };
        if count == 0 {
            continue;
        }
        let end = (count as usize).min(target_buf.len());
        let first_target = decode_wide_nul(&target_buf[..end]);
        let trimmed = first_target.trim_end_matches('\\');
        if !trimmed.is_empty() {
            table.push((trimmed.to_owned(), format!("{}:", letter as char)));
        }
    }

    table.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    table
}

/// Helper returning a null raw pointer with explicit type inference for optional Win32 strings.
#[inline]
pub(crate) fn null_wide_ptr() -> *const u16 {
    ptr::null()
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    use super::*;

    #[test]
    fn query_process_sequence_number_is_stable_for_current_process_and_rejects_invalid_handles() {
        assert_eq!(query_process_sequence_number(ptr::null_mut()), None);
        assert_eq!(query_process_sequence_number(INVALID_HANDLE_VALUE), None);

        // SAFETY: `GetCurrentProcess` returns the pseudo-handle for this process.
        let current = unsafe { GetCurrentProcess() };
        let first = query_process_sequence_number(current);
        let second = query_process_sequence_number(current);
        assert_eq!(
            first, second,
            "ProcessSequenceNumber must be stable across repeated queries of the same process"
        );
        if let Some(seq) = first {
            assert!(
                seq > 0,
                "ProcessSequenceNumber for a live process should be non-zero"
            );
        }
    }

    #[test]
    fn map_win32_error_maps_elevation_and_cancellation_accurately() {
        assert!(matches!(
            map_win32_error(ERROR_ACCESS_DENIED, None, "test"),
            PalError::ElevationRequired
        ));
        assert!(matches!(
            map_win32_error(ERROR_ELEVATION_REQUIRED, None, "test"),
            PalError::ElevationRequired
        ));
        assert!(matches!(
            map_win32_error(ERROR_CANCELLED, None, "test"),
            PalError::Cancelled
        ));
    }

    #[test]
    fn debug_privilege_activation_is_idempotent_and_system_time_is_nonzero() {
        let first = ensure_debug_privilege_enabled();
        let second = ensure_debug_privilege_enabled();
        assert_eq!(first, second);
        assert!(
            current_system_time_100ns() > 0,
            "GetSystemTimeAsFileTime must return a non-zero FILETIME"
        );
    }

    #[test]
    fn nt_device_path_conversion_respects_boundaries_and_special_prefixes() {
        let table = vec![
            (r"\Device\HarddiskVolume10".to_owned(), "D:".to_owned()),
            (r"\Device\HarddiskVolume1".to_owned(), "C:".to_owned()),
        ];

        assert_eq!(
            convert_nt_path_with_table(
                r"\Device\HarddiskVolume1\Windows\System32\lsass.exe",
                &table
            ),
            Some(r"C:\Windows\System32\lsass.exe".to_owned())
        );
        // Must not partially match `\Device\HarddiskVolume1` against `\Device\HarddiskVolume10`.
        assert_eq!(
            convert_nt_path_with_table(r"\Device\HarddiskVolume10\Apps\tool.exe", &table),
            Some(r"D:\Apps\tool.exe".to_owned())
        );
        // Case-insensitive match and unmapped volume returns None.
        assert_eq!(
            convert_nt_path_with_table(r"\device\harddiskvolume1\foo.exe", &table),
            Some(r"C:\foo.exe".to_owned())
        );
        assert_eq!(
            convert_nt_path_with_table(r"\Device\HarddiskVolume12\bar.exe", &table),
            None
        );
        // Special prefixes: MUP UNC, `\??\`, and `\SystemRoot\`.
        assert_eq!(
            convert_nt_path_with_table(r"\Device\Mup\fileserver\share\app.exe", &table),
            Some(r"\\fileserver\share\app.exe".to_owned())
        );
        assert_eq!(
            convert_nt_path_with_table(r"\??\E:\Tools\demo.exe", &table),
            Some(r"E:\Tools\demo.exe".to_owned())
        );
        let sysroot = convert_nt_path_with_table(r"\SystemRoot\System32\ntdll.dll", &table)
            .expect("SystemRoot should resolve");
        assert!(sysroot.ends_with(r"\System32\ntdll.dll"));
    }

    #[test]
    fn map_ntstatus_error_classifies_access_denied_and_terminating() {
        let key = ProcessKey::new(42, 999);
        assert!(matches!(
            map_ntstatus_error(STATUS_ACCESS_DENIED, Some(key), "test"),
            PalError::ElevationRequired
        ));
        assert!(matches!(
            map_ntstatus_error(STATUS_PRIVILEGE_NOT_HELD, Some(key), "test"),
            PalError::ElevationRequired
        ));
        assert!(matches!(
            map_ntstatus_error(STATUS_PROCESS_IS_TERMINATING, Some(key), "test"),
            PalError::ProcessNotFound(k) if k == key
        ));
    }
}
