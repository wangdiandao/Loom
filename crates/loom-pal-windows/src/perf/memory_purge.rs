//! Manual-only Windows memory list purge via
//! `NtSetSystemInformation(SystemMemoryListInformation = 80)`.
//!
//! Strictly user-triggered — never invoked automatically by background samplers.
//! Requires Administrator elevation and `SeProfileSingleProcessPrivilege` (plus
//! `SeIncreaseQuotaPrivilege` when emptying active working sets).

use std::ffi::c_void;
use std::mem::{size_of, transmute};
use std::ptr;

use loom_pal_api::{PalError, SystemOperator};
use loom_types::MemoryPurgeKind;
use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, FALSE, GetLastError, HANDLE, LUID, STATUS_ACCESS_DENIED,
    STATUS_INVALID_INFO_CLASS, STATUS_NOT_IMPLEMENTED, STATUS_PRIVILEGE_NOT_HELD, STATUS_SUCCESS,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_INCREASE_QUOTA_NAME,
    SE_PRIVILEGE_ENABLED, SE_PROF_SINGLE_PROCESS_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    TOKEN_QUERY,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::PCWSTR;

use crate::handle::{OwnedHandle, to_wide_null};
use crate::operator::WindowsSystemOperator;

/// NT `SYSTEM_INFORMATION_CLASS::SystemMemoryListInformation` (`80`).
const SYSTEM_MEMORY_LIST_INFORMATION_CLASS: i32 = 80;

/// NT `SYSTEM_MEMORY_LIST_COMMAND::MemoryEmptyWorkingSets` (`2`).
const MEMORY_EMPTY_WORKING_SETS: i32 = 2;
/// NT `SYSTEM_MEMORY_LIST_COMMAND::MemoryFlushModifiedList` (`3`).
const MEMORY_FLUSH_MODIFIED_LIST: i32 = 3;
/// NT `SYSTEM_MEMORY_LIST_COMMAND::MemoryPurgeStandbyList` (`4`).
const MEMORY_PURGE_STANDBY_LIST: i32 = 4;

type FarProc = unsafe extern "system" fn() -> isize;
type FnNtSetSystemInformation = unsafe extern "system" fn(
    system_information_class: i32,
    system_information: *const c_void,
    system_information_length: u32,
) -> i32;

/// Maps a [`MemoryPurgeKind`] to its Windows NT `SYSTEM_MEMORY_LIST_COMMAND` integer value.
#[inline]
pub(crate) const fn memory_list_command_for_kind(kind: MemoryPurgeKind) -> i32 {
    match kind {
        MemoryPurgeKind::EmptyWorkingSets => MEMORY_EMPTY_WORKING_SETS,
        MemoryPurgeKind::ModifiedPageList => MEMORY_FLUSH_MODIFIED_LIST,
        MemoryPurgeKind::StandbyList => MEMORY_PURGE_STANDBY_LIST,
    }
}

/// Returns the static Windows privilege names that must be enabled on the current process token
/// before issuing `NtSetSystemInformation(SystemMemoryListInformation)` for `kind`.
#[inline]
fn required_privileges(kind: MemoryPurgeKind) -> &'static [PCWSTR] {
    match kind {
        MemoryPurgeKind::EmptyWorkingSets => &[SE_PROF_SINGLE_PROCESS_NAME, SE_INCREASE_QUOTA_NAME],
        MemoryPurgeKind::ModifiedPageList | MemoryPurgeKind::StandbyList => {
            &[SE_PROF_SINGLE_PROCESS_NAME]
        }
    }
}

/// Performs an explicit, user-triggered Windows memory list purge via
/// `NtSetSystemInformation(SystemMemoryListInformation = 80)`.
///
/// Enables `SeProfileSingleProcessPrivilege` (and `SeIncreaseQuotaPrivilege` for
/// [`MemoryPurgeKind::EmptyWorkingSets`]) on the current process token before issuing the
/// kernel call. Returns [`PalError::ElevationRequired`] when running unelevated or when a
/// required privilege cannot be assigned.
pub(crate) fn purge_memory_list(kind: MemoryPurgeKind) -> Result<(), PalError> {
    if !WindowsSystemOperator::new().is_elevated() {
        return Err(PalError::ElevationRequired);
    }

    for &privilege in required_privileges(kind) {
        if !enable_current_token_privilege(privilege) {
            return Err(PalError::ElevationRequired);
        }
    }

    let nt_set_sys_info = resolve_nt_set_system_information().ok_or(PalError::Unsupported(
        "NtSetSystemInformation is unavailable in ntdll.dll",
    ))?;

    let command: i32 = memory_list_command_for_kind(kind);
    // SAFETY: `command` is a valid stack-allocated 4-byte `SYSTEM_MEMORY_LIST_COMMAND` matching
    // `SystemMemoryListInformation (80)`.
    let status = unsafe {
        nt_set_sys_info(
            SYSTEM_MEMORY_LIST_INFORMATION_CLASS,
            (&command as *const i32).cast::<c_void>(),
            size_of::<i32>() as u32,
        )
    };
    map_nt_set_system_info_status(status)
}

/// Resolves `ntdll!NtSetSystemInformation` from the permanently mapped `ntdll.dll` module.
fn resolve_nt_set_system_information() -> Option<FnNtSetSystemInformation> {
    let ntdll_name = to_wide_null("ntdll.dll");
    // SAFETY: `ntdll.dll` is permanently mapped in every Windows user-mode process.
    let ntdll = unsafe { GetModuleHandleW(ntdll_name.as_ptr()) };
    if ntdll.is_null() {
        return None;
    }
    // SAFETY: Export name is NUL-terminated ASCII; signature matches `ntexapi.h`.
    unsafe { GetProcAddress(ntdll, c"NtSetSystemInformation".as_ptr().cast()) }
        .map(|proc| unsafe { transmute::<FarProc, FnNtSetSystemInformation>(proc) })
}

/// Enables a single named privilege on the current process token.
///
/// Returns `true` only when `AdjustTokenPrivileges` succeeds with `GetLastError() == ERROR_SUCCESS`
/// (rejecting `ERROR_NOT_ALL_ASSIGNED`).
fn enable_current_token_privilege(privilege_name: PCWSTR) -> bool {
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
    // SAFETY: `privilege_name` is a static NUL-terminated UTF-16 privilege name.
    if unsafe { LookupPrivilegeValueW(ptr::null(), privilege_name, &mut luid) } == 0 {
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
    // SAFETY: Reads thread-local Win32 last error set by `AdjustTokenPrivileges`.
    adjusted != 0 && unsafe { GetLastError() } == ERROR_SUCCESS
}

/// Maps an `NTSTATUS` from `NtSetSystemInformation(SystemMemoryListInformation)` to [`PalError`].
fn map_nt_set_system_info_status(status: i32) -> Result<(), PalError> {
    if status == STATUS_SUCCESS {
        return Ok(());
    }
    if status == STATUS_ACCESS_DENIED || status == STATUS_PRIVILEGE_NOT_HELD {
        return Err(PalError::ElevationRequired);
    }
    if status == STATUS_INVALID_INFO_CLASS || status == STATUS_NOT_IMPLEMENTED {
        return Err(PalError::Unsupported(
            "SystemMemoryListInformation purge is not supported on this Windows version",
        ));
    }
    Err(PalError::OsError {
        code: status,
        message: format!(
            "NtSetSystemInformation(SystemMemoryListInformation) failed: 0x{:08X}",
            status as u32
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_purge_kind_maps_to_expected_nt_commands() {
        assert_eq!(
            memory_list_command_for_kind(MemoryPurgeKind::EmptyWorkingSets),
            2
        );
        assert_eq!(
            memory_list_command_for_kind(MemoryPurgeKind::ModifiedPageList),
            3
        );
        assert_eq!(
            memory_list_command_for_kind(MemoryPurgeKind::StandbyList),
            4
        );
    }

    #[test]
    fn required_privileges_include_quota_only_for_empty_working_sets() {
        assert_eq!(required_privileges(MemoryPurgeKind::StandbyList).len(), 1);
        assert_eq!(
            required_privileges(MemoryPurgeKind::ModifiedPageList).len(),
            1
        );
        assert_eq!(
            required_privileges(MemoryPurgeKind::EmptyWorkingSets).len(),
            2
        );
    }

    #[test]
    fn nt_set_system_info_status_mapping_handles_success_elevation_and_unsupported() {
        assert!(map_nt_set_system_info_status(STATUS_SUCCESS).is_ok());
        assert!(matches!(
            map_nt_set_system_info_status(STATUS_ACCESS_DENIED),
            Err(PalError::ElevationRequired)
        ));
        assert!(matches!(
            map_nt_set_system_info_status(STATUS_PRIVILEGE_NOT_HELD),
            Err(PalError::ElevationRequired)
        ));
        assert!(matches!(
            map_nt_set_system_info_status(STATUS_INVALID_INFO_CLASS),
            Err(PalError::Unsupported(_))
        ));
        assert!(matches!(
            map_nt_set_system_info_status(STATUS_NOT_IMPLEMENTED),
            Err(PalError::Unsupported(_))
        ));
        assert!(matches!(
            map_nt_set_system_info_status(-1),
            Err(PalError::OsError { code: -1, .. })
        ));
    }

    #[test]
    fn ntdll_exposes_nt_set_system_information() {
        assert!(
            resolve_nt_set_system_information().is_some(),
            "ntdll.dll must export NtSetSystemInformation"
        );
    }
}
