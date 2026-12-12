//! Process lifecycle and policy operations: termination, tree kill, EcoQoS efficiency mode,
//! priority class, UAC virtualization, and suspend/resume with critical-process protection.

use std::ffi::c_void;
use std::mem::{size_of, transmute, zeroed};
use std::path::Path;
use std::ptr;
use std::sync::Arc;

use loom_pal_api::PalError;
use loom_types::{
    IoPriority, PagePriority, ProcessKey, ProcessPriority, TreeKillItem, TreeKillReport,
};
use windows_sys::Wdk::System::Threading::{ProcessIoPriority, ProcessPagePriority};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    FALSE, GetLastError, HANDLE, HWND, LPARAM, STATUS_ACCESS_DENIED, STATUS_PROCESS_IS_TERMINATING,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ELEVATION, TOKEN_QUERY,
    TokenElevation, TokenVirtualizationAllowed, TokenVirtualizationEnabled,
};
use windows_sys::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, CreateProcessW, GetProcessIdOfThread,
    HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, OpenProcess, OpenProcessToken,
    OpenThread, PROCESS_INFORMATION, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SUSPEND_RESUME,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, ProcessPowerThrottling, QueryFullProcessImageNameW,
    REALTIME_PRIORITY_CLASS, ResumeThread, STARTUPINFOW, SetPriorityClass, SetProcessInformation,
    SuspendThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME, TerminateProcess,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
    IsWindowVisible, PostMessageW, WM_CLOSE, WS_EX_TOOLWINDOW,
};
use windows_sys::core::BOOL;

use super::shell::{duplicate_shell_primary_token, spawn_with_token_app};
use crate::handle::{
    OwnedHandle, OwnedModule, map_ntstatus_error, map_win32_error, nt_set_information_process,
    open_verified_process, to_wide_null,
};

type NtProcessControlFn = unsafe extern "system" fn(HANDLE) -> i32;
type IsProcessCriticalFn = unsafe extern "system" fn(HANDLE, *mut BOOL) -> BOOL;

/// Image names that must never be suspended/resumed to protect desktop and kernel stability.
const PROTECTED_SUSPEND_NAMES: [&str; 6] = [
    "dwm.exe",
    "csrss.exe",
    "smss.exe",
    "wininit.exe",
    "winlogon.exe",
    "lsass.exe",
];

pub(super) fn is_protected_suspend_image(image_name: &str) -> bool {
    PROTECTED_SUSPEND_NAMES
        .iter()
        .any(|blocked| image_name.eq_ignore_ascii_case(blocked))
}

pub(super) fn terminate_process(key: ProcessKey) -> Result<(), PalError> {
    let handle = open_verified_process(key, PROCESS_TERMINATE)?;

    // SAFETY: `handle` is validated against `key` and opened with `PROCESS_TERMINATE`.
    let ok = unsafe { TerminateProcess(handle.as_raw(), 1) };
    if ok == 0 {
        // SAFETY: Reads last Win32 error set by `TerminateProcess`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, Some(key), "TerminateProcess"));
    }

    Ok(())
}

pub(super) fn terminate_process_tree(targets: &[ProcessKey]) -> Result<TreeKillReport, PalError> {
    let Some(&root) = targets.last() else {
        return Err(PalError::InvalidArgument(
            "terminate_process_tree requires at least one target".into(),
        ));
    };

    let mut items = Vec::with_capacity(targets.len());

    for &key in targets {
        let name = best_effort_process_short_name(key);
        match terminate_process(key) {
            Ok(()) | Err(PalError::ProcessNotFound(_)) => {
                items.push(TreeKillItem {
                    key,
                    name,
                    terminated: true,
                    error: None,
                });
            }
            Err(err) => {
                items.push(TreeKillItem {
                    key,
                    name,
                    terminated: false,
                    error: Some(err.to_string()),
                });
            }
        }
    }

    Ok(TreeKillReport { root, items })
}

pub(super) fn set_efficiency_mode(key: ProcessKey, enabled: bool) -> Result<(), PalError> {
    // System Idle (PID 0) and System (PID 4) are kernel pseudo-processes that must never
    // be throttled even when Loom runs elevated.
    if key.pid == 0 || key.pid == 4 {
        return Err(PalError::Unsupported(
            "efficiency mode is not supported for Windows kernel system processes",
        ));
    }

    let handle = open_verified_process(key, PROCESS_SET_INFORMATION)?;

    let throttling = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if enabled {
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        },
    };

    // SAFETY: `handle` has `PROCESS_SET_INFORMATION` and `throttling` matches `ProcessPowerThrottling`.
    let ok = unsafe {
        SetProcessInformation(
            handle.as_raw(),
            ProcessPowerThrottling,
            (&throttling as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if ok == 0 {
        // SAFETY: Reads last Win32 error set by `SetProcessInformation`.
        let err = unsafe { GetLastError() };
        if err == ERROR_NOT_SUPPORTED || err == ERROR_INVALID_FUNCTION {
            return Err(PalError::Unsupported(
                "ProcessPowerThrottling is not supported for this process",
            ));
        }
        return Err(map_win32_error(
            err,
            Some(key),
            "SetProcessInformation(ProcessPowerThrottling)",
        ));
    }

    let target_class = if enabled {
        IDLE_PRIORITY_CLASS
    } else {
        NORMAL_PRIORITY_CLASS
    };
    // SAFETY: `handle` has `PROCESS_SET_INFORMATION`.
    let prio_ok = unsafe { SetPriorityClass(handle.as_raw(), target_class) };
    if prio_ok == 0 {
        // SAFETY: Reads last Win32 error set by `SetPriorityClass`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, Some(key), "SetPriorityClass"));
    }

    Ok(())
}

pub(super) fn set_priority(key: ProcessKey, priority: ProcessPriority) -> Result<(), PalError> {
    let handle = open_verified_process(key, PROCESS_SET_INFORMATION)?;
    let class = match priority {
        ProcessPriority::Idle => IDLE_PRIORITY_CLASS,
        ProcessPriority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        ProcessPriority::Normal => NORMAL_PRIORITY_CLASS,
        ProcessPriority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
        ProcessPriority::High => HIGH_PRIORITY_CLASS,
        ProcessPriority::Realtime => REALTIME_PRIORITY_CLASS,
    };

    // SAFETY: `handle` is validated and opened with `PROCESS_SET_INFORMATION`.
    let ok = unsafe { SetPriorityClass(handle.as_raw(), class) };
    if ok == 0 {
        // SAFETY: Reads last Win32 error set by `SetPriorityClass`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, Some(key), "SetPriorityClass"));
    }

    Ok(())
}

pub(super) fn set_uac_virtualization(key: ProcessKey, enabled: bool) -> Result<(), PalError> {
    if key.pid == 0 || key.pid == 4 {
        return Err(PalError::Unsupported(
            "UAC virtualization is not supported for Windows kernel system processes",
        ));
    }

    let proc_handle = open_verified_process(key, PROCESS_QUERY_LIMITED_INFORMATION)?;

    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: `proc_handle` is verified and open with `PROCESS_QUERY_LIMITED_INFORMATION`.
    let open_ok = unsafe {
        OpenProcessToken(
            proc_handle.as_raw(),
            TOKEN_ADJUST_DEFAULT | TOKEN_QUERY,
            &mut raw_token,
        )
    };
    if open_ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `OpenProcessToken`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            Some(key),
            "OpenProcessToken(set_uac_virtualization)",
        ));
    }
    let Some(token) = OwnedHandle::from_raw(raw_token) else {
        return Err(PalError::ElevationRequired);
    };

    // Query `TokenVirtualizationAllowed` first so 64-bit/elevated processes yield a clear Unsupported error.
    let mut allowed: u32 = 0;
    let mut ret_len: u32 = 0;
    // SAFETY: `allowed` is a 4-byte `u32` matching `TokenVirtualizationAllowed`.
    let allowed_ok = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenVirtualizationAllowed,
            (&mut allowed as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
            &mut ret_len,
        )
    };
    if allowed_ok != 0 && allowed == 0 {
        return Err(PalError::Unsupported(
            "UAC virtualization is not allowed for this process",
        ));
    }

    let value: u32 = u32::from(enabled);
    // SAFETY: `token` has `TOKEN_ADJUST_DEFAULT` and `value` is a 4-byte `DWORD`.
    let set_ok = unsafe {
        SetTokenInformation(
            token.as_raw(),
            TokenVirtualizationEnabled,
            (&value as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    if set_ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `SetTokenInformation`.
        let err = unsafe { GetLastError() };
        return match err {
            ERROR_ACCESS_DENIED => Err(PalError::ElevationRequired),
            ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED => Err(PalError::Unsupported(
                "UAC virtualization is not supported for this process",
            )),
            _ => Err(map_win32_error(
                err,
                Some(key),
                "SetTokenInformation(TokenVirtualizationEnabled)",
            )),
        };
    }

    Ok(())
}

/// Suspends or resumes all threads of `key` via dynamically loaded `ntdll!NtSuspendProcess` /
/// `ntdll!NtResumeProcess` after verifying identity, non-criticality, and protected-UI exclusions.
pub(super) fn suspend_or_resume_process(key: ProcessKey, suspend: bool) -> Result<(), PalError> {
    if key.pid == 0 || key.pid == 4 || key.pid == std::process::id() {
        return Err(PalError::Unsupported(
            "cannot suspend or resume kernel processes or Loom itself",
        ));
    }

    let handle = open_verified_process(key, PROCESS_SUSPEND_RESUME)?;

    // Refuse if `IsProcessCritical` reports true OR cannot be queried safely.
    if !verify_not_critical_process(handle.as_raw()) {
        return Err(PalError::Unsupported(
            "cannot suspend or resume a critical or unverified system process",
        ));
    }

    // Refuse core desktop/session processes such as `dwm.exe`.
    if let Some(short_name) = query_short_image_name(handle.as_raw())
        && is_protected_suspend_image(&short_name)
    {
        return Err(PalError::Unsupported(
            "cannot suspend or resume protected Windows desktop/session processes",
        ));
    }

    let ntdll = OwnedModule::load("ntdll.dll")?;
    let symbol: &[u8] = if suspend {
        b"NtSuspendProcess\0"
    } else {
        b"NtResumeProcess\0"
    };
    let fn_addr = ntdll.proc_addr(symbol).ok_or(PalError::Unsupported(
        "NtSuspendProcess/NtResumeProcess is unavailable in ntdll.dll",
    ))?;
    // SAFETY: Signature matches `NTSTATUS NTAPI NtSuspendProcess/NtResumeProcess(HANDLE)`.
    let nt_call: NtProcessControlFn = unsafe { transmute(fn_addr) };

    // SAFETY: `handle` is verified against `key` and opened with `PROCESS_SUSPEND_RESUME`.
    let status = unsafe { nt_call(handle.as_raw()) };
    if status < 0 {
        if status == STATUS_ACCESS_DENIED {
            return Err(PalError::ElevationRequired);
        }
        if status == STATUS_PROCESS_IS_TERMINATING {
            return Err(PalError::ProcessNotFound(key));
        }
        return Err(PalError::OsError {
            code: status,
            message: format!(
                "{} failed with NTSTATUS 0x{:08X}",
                if suspend {
                    "NtSuspendProcess"
                } else {
                    "NtResumeProcess"
                },
                status as u32
            ),
        });
    }

    Ok(())
}

/// Returns `true` ONLY when `kernel32!IsProcessCritical` succeeds and confirms `critical == 0`.
fn verify_not_critical_process(handle: HANDLE) -> bool {
    let Ok(kernel32) = OwnedModule::load("kernel32.dll") else {
        return false;
    };
    let Some(addr) = kernel32.proc_addr(b"IsProcessCritical\0") else {
        return false;
    };
    // SAFETY: Signature matches `BOOL WINAPI IsProcessCritical(HANDLE, PBOOL)`.
    let is_critical_fn: IsProcessCriticalFn = unsafe { transmute(addr) };
    let mut critical: BOOL = 1;
    // SAFETY: `handle` has `PROCESS_QUERY_LIMITED_INFORMATION` and `critical` is a valid out pointer.
    let ok = unsafe { is_critical_fn(handle, &mut critical) };
    ok != 0 && critical == 0
}

fn query_short_image_name(handle: HANDLE) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    // SAFETY: `handle` has `PROCESS_QUERY_LIMITED_INFORMATION` and `buf` is writable for `len`.
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    Path::new(&full)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
}

/// Sets the process I/O scheduling priority hint via
/// `NtSetInformationProcess(ProcessIoPriority = 33)`.
pub(super) fn set_io_priority(key: ProcessKey, priority: IoPriority) -> Result<(), PalError> {
    if key.pid == 0 || key.pid == 4 {
        return Err(PalError::Unsupported(
            "setting I/O priority is not supported for Windows kernel system processes",
        ));
    }

    let handle = open_verified_process(key, PROCESS_SET_INFORMATION)?;
    let nt_set = nt_set_information_process().ok_or(PalError::Unsupported(
        "NtSetInformationProcess is unavailable in ntdll.dll",
    ))?;

    let raw: u32 = priority.as_raw();
    // SAFETY: `handle` is verified and opened with `PROCESS_SET_INFORMATION`; `raw` is a 4-byte
    // `IO_PRIORITY_HINT` value matching `ProcessIoPriority`.
    let status = unsafe {
        nt_set(
            handle.as_raw(),
            ProcessIoPriority,
            (&raw as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    if status < 0 {
        return Err(map_ntstatus_error(
            status,
            Some(key),
            "NtSetInformationProcess(ProcessIoPriority)",
        ));
    }
    Ok(())
}

/// Sets the process memory page priority via
/// `NtSetInformationProcess(ProcessPagePriority = 39)`.
pub(super) fn set_page_priority(key: ProcessKey, priority: PagePriority) -> Result<(), PalError> {
    if key.pid == 0 || key.pid == 4 {
        return Err(PalError::Unsupported(
            "setting page priority is not supported for Windows kernel system processes",
        ));
    }

    let handle = open_verified_process(key, PROCESS_SET_INFORMATION)?;
    let nt_set = nt_set_information_process().ok_or(PalError::Unsupported(
        "NtSetInformationProcess is unavailable in ntdll.dll",
    ))?;

    let raw: u32 = priority.as_raw();
    // SAFETY: `handle` is verified and opened with `PROCESS_SET_INFORMATION`; `raw` is a 4-byte
    // `MEMORY_PRIORITY_INFORMATION` value matching `ProcessPagePriority`.
    let status = unsafe {
        nt_set(
            handle.as_raw(),
            ProcessPagePriority,
            (&raw as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    if status < 0 {
        return Err(map_ntstatus_error(
            status,
            Some(key),
            "NtSetInformationProcess(ProcessPagePriority)",
        ));
    }
    Ok(())
}

/// Classification of a candidate top-level window enumerated during `close_process_window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseWindowMatch {
    /// Window does not belong to target PID or is not visible.
    Ignore,
    /// Primary unowned, non-toolwindow top-level visible window (preferred close target).
    Primary,
    /// Secondary visible top-level window (owned or `WS_EX_TOOLWINDOW`, used only if no primary exists).
    Secondary,
}

/// Pure filter deciding whether an enumerated top-level window should receive `PostMessageW(WM_CLOSE)`.
#[inline]
pub(super) const fn classify_close_window(
    win_pid: u32,
    target_pid: u32,
    visible: bool,
    has_owner: bool,
    ex_style: u32,
) -> CloseWindowMatch {
    if win_pid != target_pid || !visible {
        return CloseWindowMatch::Ignore;
    }
    if !has_owner && (ex_style & WS_EX_TOOLWINDOW) == 0 {
        CloseWindowMatch::Primary
    } else {
        CloseWindowMatch::Secondary
    }
}

/// Gracefully requests top-level visible windows of `key` to close via non-blocking
/// `PostMessageW(WM_CLOSE)` ONLY (never `SendMessageW` / `SendMessageTimeout`).
pub(super) fn close_process_window(key: ProcessKey) -> Result<(), PalError> {
    if key.pid == 0 || key.pid == 4 || key.pid == std::process::id() {
        return Err(PalError::Unsupported(
            "graceful window close is not supported for kernel processes or Loom itself",
        ));
    }

    // Verify process identity against `key.create_time_100ns` before posting any window messages.
    let _verified = open_verified_process(key, PROCESS_QUERY_LIMITED_INFORMATION)?;

    struct EnumCtx {
        target_pid: u32,
        primary: Vec<HWND>,
        secondary: Vec<HWND>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack-local `EnumCtx` for the duration of `EnumWindows`.
        let ctx = unsafe { &mut *(lparam as *mut EnumCtx) };
        let mut win_pid: u32 = 0;
        // SAFETY: Pure kernel-side window attribute queries; zero cross-process IPC.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut win_pid);
            let visible = IsWindowVisible(hwnd) != 0;
            let has_owner = !GetWindow(hwnd, GW_OWNER).is_null();
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            match classify_close_window(win_pid, ctx.target_pid, visible, has_owner, ex_style) {
                CloseWindowMatch::Primary => ctx.primary.push(hwnd),
                CloseWindowMatch::Secondary => ctx.secondary.push(hwnd),
                CloseWindowMatch::Ignore => {}
            }
        }
        1
    }

    let mut ctx = EnumCtx {
        target_pid: key.pid,
        primary: Vec::new(),
        secondary: Vec::new(),
    };
    // SAFETY: `enum_proc` executes synchronously during `EnumWindows` with exclusive access to `ctx`.
    unsafe {
        EnumWindows(Some(enum_proc), (&mut ctx as *mut EnumCtx) as LPARAM);
    }

    let targets = if !ctx.primary.is_empty() {
        ctx.primary
    } else {
        ctx.secondary
    };
    if targets.is_empty() {
        return Err(PalError::Unsupported(
            "process has no visible top-level windows to close",
        ));
    }

    let mut posted_any = false;
    let mut last_err = 0u32;
    for hwnd in targets {
        // SAFETY: `PostMessageW` is strictly asynchronous and never blocks on hung target queues.
        let ok = unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        if ok != 0 {
            posted_any = true;
        } else {
            // SAFETY: Reads thread-local Win32 error set by `PostMessageW`.
            last_err = unsafe { GetLastError() };
        }
    }

    if !posted_any && last_err != 0 {
        return Err(map_win32_error(
            last_err,
            Some(key),
            "PostMessageW(WM_CLOSE)",
        ));
    }

    Ok(())
}

/// Terminates the verified process `key` and relaunches it with its original executable path and
/// command line, preferring the desktop-shell token for de-elevated relaunch when Loom is elevated
/// and the target process was non-elevated.
pub(super) fn restart_process(
    caller_elevated: bool,
    key: ProcessKey,
    exe_path: &str,
    command_line: &str,
) -> Result<(), PalError> {
    if key.pid == 0 || key.pid == 4 || key.pid == std::process::id() {
        return Err(PalError::Unsupported(
            "restarting kernel processes or Loom itself is not supported",
        ));
    }

    let handle = open_verified_process(key, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE)?;

    let effective_exe = {
        let trimmed = exe_path.trim();
        if !trimmed.is_empty() {
            trimmed.to_owned()
        } else {
            query_full_image_path(handle.as_raw()).ok_or_else(|| {
                PalError::InvalidArgument(
                    "cannot restart process: executable path is unavailable".into(),
                )
            })?
        }
    };

    let target_is_elevated = query_process_handle_elevated(handle.as_raw());
    let effective_cmd = build_restart_command_line(&effective_exe, command_line);

    // SAFETY: `handle` is validated against `key` and opened with `PROCESS_TERMINATE | PROCESS_SYNCHRONIZE`.
    let terminated = unsafe { TerminateProcess(handle.as_raw(), 1) };
    if terminated == 0 {
        // SAFETY: Reads last Win32 error set by `TerminateProcess`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            Some(key),
            "TerminateProcess(restart_process)",
        ));
    }

    // Bounded wait so single-instance apps release mutexes/files cleanly before relaunch.
    // SAFETY: `handle` has `PROCESS_SYNCHRONIZE`.
    unsafe {
        WaitForSingleObject(handle.as_raw(), 2_000);
    }
    drop(handle);

    // If Loom is elevated and the target process was NOT elevated, prefer launching de-elevated
    // under the desktop shell primary token so we do not inadvertently elevate the restarted app.
    if caller_elevated
        && target_is_elevated == Some(false)
        && let Some(token) = duplicate_shell_primary_token()
        && spawn_with_token_app(&token, Some(&effective_exe), &effective_cmd).is_some()
    {
        return Ok(());
    }

    let wide_app = to_wide_null(&effective_exe);
    let mut wide_cmd = to_wide_null(&effective_cmd);
    // SAFETY: `STARTUPINFOW` and `PROCESS_INFORMATION` are plain C POD structs.
    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };

    // SAFETY: `wide_app` is null-terminated UTF-16 and `wide_cmd` is mutable null-terminated UTF-16.
    let ok = unsafe {
        CreateProcessW(
            wide_app.as_ptr(),
            wide_cmd.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            FALSE,
            0,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `CreateProcessW`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            Some(key),
            "CreateProcessW(restart_process)",
        ));
    }

    let _proc = OwnedHandle::from_raw(pi.hProcess);
    let _thread = OwnedHandle::from_raw(pi.hThread);
    Ok(())
}

/// Formats the command line passed to `CreateProcessW` when restarting a process.
pub(super) fn build_restart_command_line(exe_path: &str, command_line: &str) -> String {
    let trimmed_cmd = command_line.trim();
    if !trimmed_cmd.is_empty() {
        trimmed_cmd.to_owned()
    } else if exe_path.contains(char::is_whitespace) && !exe_path.starts_with('"') {
        format!("\"{exe_path}\"")
    } else {
        exe_path.to_owned()
    }
}

/// Suspends or resumes an individual OS thread by `tid` after verifying its owning process is
/// neither a kernel process, Loom itself, a critical process, nor a protected desktop/session image.
pub(super) fn suspend_or_resume_thread(tid: u32, suspend: bool) -> Result<(), PalError> {
    if tid == 0 {
        return Err(PalError::InvalidArgument("thread ID cannot be 0".into()));
    }

    // SAFETY: Opens the target thread with least privilege required for suspend/resume and PID query.
    let raw_thread = unsafe {
        OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
            FALSE,
            tid,
        )
    };
    let Some(thread) = OwnedHandle::from_raw(raw_thread) else {
        // SAFETY: Reads thread-local Win32 error set by `OpenThread`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "OpenThread"));
    };

    // SAFETY: `thread` has `THREAD_QUERY_LIMITED_INFORMATION`.
    let owner_pid = unsafe { GetProcessIdOfThread(thread.as_raw()) };
    if owner_pid == 0 || owner_pid == 4 || owner_pid == std::process::id() {
        return Err(PalError::Unsupported(
            "cannot suspend or resume threads of kernel processes or Loom itself",
        ));
    }

    // Open owning process with minimal query rights to enforce critical + protected-image guards.
    // SAFETY: Plain integer PID; returns null on failure.
    let raw_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, owner_pid) };
    let Some(proc_handle) = OwnedHandle::from_raw(raw_proc) else {
        // SAFETY: Reads thread-local Win32 error set by `OpenProcess`.
        let err = unsafe { GetLastError() };
        if err == ERROR_ACCESS_DENIED {
            return Err(PalError::ElevationRequired);
        }
        return Err(PalError::Unsupported(
            "cannot verify owning process safety before suspending or resuming thread",
        ));
    };

    if !verify_not_critical_process(proc_handle.as_raw()) {
        return Err(PalError::Unsupported(
            "cannot suspend or resume threads of a critical or unverified system process",
        ));
    }

    if let Some(short_name) = query_short_image_name(proc_handle.as_raw())
        && is_protected_suspend_image(&short_name)
    {
        return Err(PalError::Unsupported(
            "cannot suspend or resume threads of protected Windows desktop/session processes",
        ));
    }

    // SAFETY: `thread` is valid and opened with `THREAD_SUSPEND_RESUME`.
    let prev_count = unsafe {
        if suspend {
            SuspendThread(thread.as_raw())
        } else {
            ResumeThread(thread.as_raw())
        }
    };
    if prev_count == u32::MAX {
        // SAFETY: Reads thread-local Win32 error set by `SuspendThread`/`ResumeThread`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(
            err,
            None,
            if suspend {
                "SuspendThread"
            } else {
                "ResumeThread"
            },
        ));
    }

    Ok(())
}

fn query_process_handle_elevated(proc_handle: HANDLE) -> Option<bool> {
    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: `proc_handle` has `PROCESS_QUERY_LIMITED_INFORMATION`.
    if unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut raw_token) } == 0 {
        return None;
    }
    let token = OwnedHandle::from_raw(raw_token)?;
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut ret_len: u32 = 0;
    // SAFETY: `elevation` matches `TokenElevation` output size.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    (ok != 0).then_some(elevation.TokenIsElevated != 0)
}

fn query_full_image_path(handle: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `handle` has `PROCESS_QUERY_LIMITED_INFORMATION` and `buf` is writable for `len`.
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 || len == 0 {
        return None;
    }
    let decoded = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Best-effort short image filename lookup used for enriching [`TreeKillItem`].
fn best_effort_process_short_name(key: ProcessKey) -> Arc<str> {
    let Ok(handle) = open_verified_process(key, PROCESS_QUERY_LIMITED_INFORMATION) else {
        return Arc::from("");
    };
    query_short_image_name(handle.as_raw())
        .map(Arc::<str>::from)
        .unwrap_or_else(|| Arc::from(""))
}
