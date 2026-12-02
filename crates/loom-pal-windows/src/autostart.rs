//! Per-user silent Windows startup registration (`HKCU\...\Run` + `StartupApproved`).
//!
//! Enables Loom to launch silently into the headless system tray (`--start-in-tray`)
//! at Windows sign-in without requiring UAC elevation, while staying synchronized with
//! Windows Settings / Task Manager `StartupApproved\Run` overrides.

use std::path::{Path, PathBuf};
use std::ptr;

use loom_pal_api::PalError;
use loom_types::LaunchAtStartupStatus;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};

use crate::handle::{OwnedRegKey, map_win32_error, to_wide_null};

/// Standard per-user Windows `Run` registry subkey.
pub const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Standard per-user Windows `StartupApproved\Run` registry subkey.
pub const APPROVED_RUN_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// Registry value name under `HKCU\...\Run` and `StartupApproved\Run` owned by Loom.
pub const AUTOSTART_VALUE_NAME: &str = "Loom";

/// CLI flag appended to the registered startup command for headless silent tray boot.
pub const SILENT_STARTUP_FLAG: &str = "--start-in-tray";

/// Maximum registry payload size accepted when reading the autostart value.
const MAX_VALUE_BYTES: usize = 32 * 1024;

/// Formats the canonical Windows `Run` command line for silent background startup.
pub fn format_autostart_command(exe_path: &Path) -> String {
    let normalized = canonical_exe(exe_path);
    format!("\"{}\" {SILENT_STARTUP_FLAG}", normalized.display())
}

/// Queries the current read-only silent launch-at-startup status for the active user.
pub fn status() -> Result<LaunchAtStartupStatus, PalError> {
    let current_exe = std::env::current_exe().map_err(PalError::Io)?;
    status_in(
        HKEY_CURRENT_USER,
        RUN_SUBKEY,
        APPROVED_RUN_SUBKEY,
        AUTOSTART_VALUE_NAME,
        &current_exe,
    )
}

/// Enables or disables silent launch at Windows sign-in for the active user.
pub fn set_enabled(enabled: bool) -> Result<LaunchAtStartupStatus, PalError> {
    let current_exe = std::env::current_exe().map_err(PalError::Io)?;
    set_enabled_in(
        HKEY_CURRENT_USER,
        RUN_SUBKEY,
        APPROVED_RUN_SUBKEY,
        AUTOSTART_VALUE_NAME,
        &current_exe,
        enabled,
    )
}

fn status_in(
    root: HKEY,
    run_subkey: &str,
    approved_subkey: &str,
    value_name: &str,
    current_exe: &Path,
) -> Result<LaunchAtStartupStatus, PalError> {
    let raw_cmd = read_reg_string_optional(root, run_subkey, value_name)?;
    let approved_enabled = if raw_cmd.is_some() {
        read_startup_approved_optional(root, approved_subkey, value_name)?
    } else {
        None
    };
    Ok(classify_autostart_entry(
        raw_cmd.as_deref(),
        approved_enabled,
        current_exe,
    ))
}

fn set_enabled_in(
    root: HKEY,
    run_subkey: &str,
    approved_subkey: &str,
    value_name: &str,
    current_exe: &Path,
    enabled: bool,
) -> Result<LaunchAtStartupStatus, PalError> {
    if enabled {
        let cmd = format_autostart_command(current_exe);
        write_reg_sz(root, run_subkey, value_name, &cmd)?;
        // Clear any prior external disable entry in `StartupApproved\Run` so Windows
        // immediately honors the newly enabled `Run` value.
        delete_reg_value_if_exists(root, approved_subkey, value_name)?;
    } else {
        delete_reg_value_if_exists(root, run_subkey, value_name)?;
        delete_reg_value_if_exists(root, approved_subkey, value_name)?;
    }
    status_in(root, run_subkey, approved_subkey, value_name, current_exe)
}

/// Classifies the observed `Run` command and optional `StartupApproved` state against
/// the currently running Loom executable path.
fn classify_autostart_entry(
    raw_cmd: Option<&str>,
    approved_enabled: Option<bool>,
    current_exe: &Path,
) -> LaunchAtStartupStatus {
    let Some(cmd) = raw_cmd.map(str::trim).filter(|s| !s.is_empty()) else {
        return LaunchAtStartupStatus {
            supported: true,
            enabled: false,
            ready: false,
            disabled_by_system: false,
            error: None,
        };
    };

    if approved_enabled == Some(false) {
        return LaunchAtStartupStatus {
            supported: true,
            enabled: false,
            ready: false,
            disabled_by_system: true,
            error: None,
        };
    }

    let current_norm = normalize_path_str(&canonical_exe(current_exe));
    let (exe_part, rest_args) = split_command_exe_and_args(cmd);
    let exe_matches = exe_part.is_some_and(|raw_exe| {
        let registered_norm = normalize_path_str(&canonical_exe(Path::new(raw_exe)));
        registered_norm.eq_ignore_ascii_case(&current_norm)
    });
    let has_silent_flag = rest_args
        .split_whitespace()
        .any(|tok| tok == SILENT_STARTUP_FLAG || tok == "--minimized");

    LaunchAtStartupStatus {
        supported: true,
        enabled: true,
        ready: exe_matches && has_silent_flag,
        disabled_by_system: false,
        error: None,
    }
}

fn canonical_exe(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(&raw))
}

fn normalize_path_str(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('/', "\\")
}

fn split_command_exe_and_args(cmd: &str) -> (Option<&str>, &str) {
    let trimmed = cmd.trim();
    if let Some(after_open_quote) = trimmed.strip_prefix('"') {
        if let Some(end_quote) = after_open_quote.find('"') {
            let exe = after_open_quote[..end_quote].trim();
            let rest = &after_open_quote[end_quote + 1..];
            return ((!exe.is_empty()).then_some(exe), rest.trim());
        }
        return (None, "");
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => {
            let exe = &trimmed[..idx];
            let rest = trimmed[idx..].trim();
            ((!exe.is_empty()).then_some(exe), rest)
        }
        None => ((!trimmed.is_empty()).then_some(trimmed), ""),
    }
}

fn open_reg_key_optional(
    root: HKEY,
    subkey: &str,
    sam_desired: u32,
    context: &str,
) -> Result<Option<OwnedRegKey>, PalError> {
    let wide_sub = to_wide_null(subkey);
    let mut hkey: HKEY = ptr::null_mut();
    // SAFETY: `wide_sub` is null-terminated UTF-16 and `hkey` receives the opened handle.
    let status = unsafe { RegOpenKeyExW(root, wide_sub.as_ptr(), 0, sam_desired, &mut hkey) };
    if status == ERROR_SUCCESS {
        Ok(OwnedRegKey::from_raw(hkey))
    } else if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        Ok(None)
    } else {
        Err(map_win32_error(status, None, context))
    }
}

fn query_reg_value_raw(
    hkey: HKEY,
    value_name: &str,
    context: &str,
) -> Result<Option<(u32, Vec<u8>)>, PalError> {
    let wide_name = to_wide_null(value_name);
    let mut stack_buf = [0u8; 512];
    let mut reg_type: u32 = 0;
    let mut byte_len: u32 = stack_buf.len() as u32;

    // SAFETY: `stack_buf` is writable for `byte_len` bytes and `wide_name` is null-terminated.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            wide_name.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            stack_buf.as_mut_ptr(),
            &mut byte_len,
        )
    };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }
    if status == ERROR_SUCCESS {
        let len = (byte_len as usize).min(stack_buf.len());
        return Ok(Some((reg_type, stack_buf[..len].to_vec())));
    }
    if status == ERROR_MORE_DATA {
        let required = (byte_len as usize).min(MAX_VALUE_BYTES);
        let mut heap_buf = vec![0u8; required];
        let mut retry_len = heap_buf.len() as u32;
        // SAFETY: `heap_buf` is writable for `retry_len` bytes.
        let retry_status = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                ptr::null_mut(),
                &mut reg_type,
                heap_buf.as_mut_ptr(),
                &mut retry_len,
            )
        };
        if retry_status == ERROR_FILE_NOT_FOUND || retry_status == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if retry_status != ERROR_SUCCESS {
            return Err(map_win32_error(retry_status, None, context));
        }
        heap_buf.truncate((retry_len as usize).min(heap_buf.len()));
        return Ok(Some((reg_type, heap_buf)));
    }

    Err(map_win32_error(status, None, context))
}

fn read_reg_string_optional(
    root: HKEY,
    subkey: &str,
    value_name: &str,
) -> Result<Option<String>, PalError> {
    let Some(key) = open_reg_key_optional(root, subkey, KEY_QUERY_VALUE, "RegOpenKeyExW(Run)")?
    else {
        return Ok(None);
    };
    let Some((reg_type, bytes)) =
        query_reg_value_raw(key.as_raw(), value_name, "RegQueryValueExW(Run)")?
    else {
        return Ok(None);
    };
    if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
        return Ok(None);
    }

    let u16_count = bytes.len() / 2;
    let mut wide = Vec::with_capacity(u16_count);
    for chunk in bytes[..u16_count * 2].as_chunks::<2>().0 {
        let code = u16::from_le_bytes(*chunk);
        if code == 0 {
            break;
        }
        wide.push(code);
    }
    Ok(Some(String::from_utf16_lossy(&wide)))
}

fn read_startup_approved_optional(
    root: HKEY,
    subkey: &str,
    value_name: &str,
) -> Result<Option<bool>, PalError> {
    let Some(key) = open_reg_key_optional(
        root,
        subkey,
        KEY_QUERY_VALUE,
        "RegOpenKeyExW(StartupApproved)",
    )?
    else {
        return Ok(None);
    };
    let Some((reg_type, bytes)) = query_reg_value_raw(
        key.as_raw(),
        value_name,
        "RegQueryValueExW(StartupApproved)",
    )?
    else {
        return Ok(None);
    };
    if reg_type != REG_BINARY {
        return Ok(None);
    }
    // Windows encodes enabled StartupApproved blobs with an even leading byte (0x02/0x06)
    // and disabled blobs with an odd leading byte (0x03/0x07).
    Ok(bytes.first().map(|first| first % 2 == 0))
}

fn write_reg_sz(root: HKEY, subkey: &str, value_name: &str, value: &str) -> Result<(), PalError> {
    let wide_sub = to_wide_null(subkey);
    let mut hkey: HKEY = ptr::null_mut();
    let mut disposition: u32 = 0;
    // SAFETY: Creates or opens the per-user registry key for setting `REG_SZ`.
    let status = unsafe {
        RegCreateKeyExW(
            root,
            wide_sub.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            ptr::null(),
            &mut hkey,
            &mut disposition,
        )
    };
    let Some(key) = (status == ERROR_SUCCESS)
        .then(|| OwnedRegKey::from_raw(hkey))
        .flatten()
    else {
        return Err(map_win32_error(status, None, "RegCreateKeyExW(Run)"));
    };

    let wide_name = to_wide_null(value_name);
    let wide_val = to_wide_null(value);
    let byte_len = (wide_val.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: `wide_val` is null-terminated UTF-16 matching `byte_len` bytes.
    let write_status = unsafe {
        RegSetValueExW(
            key.as_raw(),
            wide_name.as_ptr(),
            0,
            REG_SZ,
            wide_val.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    if write_status != ERROR_SUCCESS {
        return Err(map_win32_error(write_status, None, "RegSetValueExW(Run)"));
    }
    Ok(())
}

fn delete_reg_value_if_exists(root: HKEY, subkey: &str, value_name: &str) -> Result<(), PalError> {
    let Some(key) = open_reg_key_optional(root, subkey, KEY_SET_VALUE, "RegOpenKeyExW(Delete)")?
    else {
        return Ok(());
    };
    let wide_name = to_wide_null(value_name);
    // SAFETY: `wide_name` is null-terminated UTF-16 and `key` is an open writable registry handle.
    let status = unsafe { RegDeleteValueW(key.as_raw(), wide_name.as_ptr()) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        Ok(())
    } else {
        Err(map_win32_error(status, None, "RegDeleteValueW"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows_sys::Win32::System::Registry::RegDeleteTreeW;

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn classify_autostart_handles_absent_ready_stale_missing_flag_and_system_disabled() {
        let exe = Path::new(r"C:\Program Files\Loom\loom-app.exe");

        // 1. Not registered -> disabled.
        let absent = classify_autostart_entry(None, None, exe);
        assert_eq!(
            absent,
            LaunchAtStartupStatus {
                supported: true,
                enabled: false,
                ready: false,
                disabled_by_system: false,
                error: None,
            }
        );

        // 2. Registered with current exe and `--start-in-tray` -> enabled & ready.
        let ready = classify_autostart_entry(
            Some(r#""C:\Program Files\Loom\loom-app.exe" --start-in-tray"#),
            None,
            exe,
        );
        assert!(ready.supported && ready.enabled && ready.ready && !ready.disabled_by_system);

        // 3. Registered with `--minimized` alias (case-insensitive exe path) -> enabled & ready.
        let ready_alias = classify_autostart_entry(
            Some(r#""c:\program files\loom\loom-app.exe" --minimized"#),
            Some(true),
            exe,
        );
        assert!(ready_alias.enabled && ready_alias.ready);

        // 4. Registered without silent flag -> enabled, needs repair (`ready == false`).
        let no_silent =
            classify_autostart_entry(Some(r#""C:\Program Files\Loom\loom-app.exe""#), None, exe);
        assert!(no_silent.enabled && !no_silent.ready && !no_silent.disabled_by_system);

        // 5. Registered pointing to old/moved exe -> enabled, needs repair (`ready == false`).
        let stale_path = classify_autostart_entry(
            Some(r#""D:\Downloads\Loom\loom-app.exe" --start-in-tray"#),
            None,
            exe,
        );
        assert!(stale_path.enabled && !stale_path.ready && !stale_path.disabled_by_system);

        // 6. Externally disabled in Windows StartupApproved -> disabled with `disabled_by_system`.
        let sys_disabled = classify_autostart_entry(
            Some(r#""C:\Program Files\Loom\loom-app.exe" --start-in-tray"#),
            Some(false),
            exe,
        );
        assert!(!sys_disabled.enabled && !sys_disabled.ready && sys_disabled.disabled_by_system);
    }

    #[test]
    fn hkcu_temp_subkey_round_trips_enable_system_disable_and_disable_cleanly() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root_subkey = format!(
            r"Software\Loom\TestAutoStart_{}_{}",
            std::process::id(),
            seq
        );
        let run_subkey = format!(r"{root_subkey}\Run");
        let approved_subkey = format!(r"{root_subkey}\StartupApproved");
        let exe = Path::new(r"C:\Program Files\Loom\loom-app.exe");

        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let wide = to_wide_null(&self.0);
                // SAFETY: Deletes only this test's isolated temporary subkey under HKCU.
                unsafe {
                    let _ = RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr());
                }
            }
        }
        let _cleanup = Cleanup(root_subkey);

        // Initially absent.
        let s0 = status_in(
            HKEY_CURRENT_USER,
            &run_subkey,
            &approved_subkey,
            AUTOSTART_VALUE_NAME,
            exe,
        )
        .expect("initial status");
        assert!(s0.supported && !s0.enabled && !s0.ready && !s0.disabled_by_system);

        // Enable writes `"<exe>" --start-in-tray`.
        let s1 = set_enabled_in(
            HKEY_CURRENT_USER,
            &run_subkey,
            &approved_subkey,
            AUTOSTART_VALUE_NAME,
            exe,
            true,
        )
        .expect("enable autostart");
        assert!(s1.enabled && s1.ready && !s1.disabled_by_system);
        let raw_cmd =
            read_reg_string_optional(HKEY_CURRENT_USER, &run_subkey, AUTOSTART_VALUE_NAME)
                .expect("read Run value");
        assert_eq!(
            raw_cmd.as_deref(),
            Some(r#""C:\Program Files\Loom\loom-app.exe" --start-in-tray"#)
        );

        // Simulate Windows Settings / Task Manager disabling the startup entry via StartupApproved.
        let wide_app_sub = to_wide_null(&approved_subkey);
        let mut hkey: HKEY = ptr::null_mut();
        let mut disp: u32 = 0;
        let create_rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide_app_sub.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                &mut disp,
            )
        };
        assert_eq!(create_rc, ERROR_SUCCESS);
        let app_key = OwnedRegKey::from_raw(hkey).expect("open approved key");
        let disabled_blob: [u8; 12] = [0x03, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        let wide_name = to_wide_null(AUTOSTART_VALUE_NAME);
        let set_rc = unsafe {
            RegSetValueExW(
                app_key.as_raw(),
                wide_name.as_ptr(),
                0,
                REG_BINARY,
                disabled_blob.as_ptr(),
                disabled_blob.len() as u32,
            )
        };
        assert_eq!(set_rc, ERROR_SUCCESS);
        drop(app_key);

        let s2 = status_in(
            HKEY_CURRENT_USER,
            &run_subkey,
            &approved_subkey,
            AUTOSTART_VALUE_NAME,
            exe,
        )
        .expect("status after system disable");
        assert!(!s2.enabled && !s2.ready && s2.disabled_by_system);

        // Re-enabling clears StartupApproved and restores ready state.
        let s3 = set_enabled_in(
            HKEY_CURRENT_USER,
            &run_subkey,
            &approved_subkey,
            AUTOSTART_VALUE_NAME,
            exe,
            true,
        )
        .expect("re-enable autostart");
        assert!(s3.enabled && s3.ready && !s3.disabled_by_system);

        // Disabling removes both Run and StartupApproved entries cleanly.
        let s4 = set_enabled_in(
            HKEY_CURRENT_USER,
            &run_subkey,
            &approved_subkey,
            AUTOSTART_VALUE_NAME,
            exe,
            false,
        )
        .expect("disable autostart");
        assert!(!s4.enabled && !s4.ready && !s4.disabled_by_system);
        assert_eq!(
            read_reg_string_optional(HKEY_CURRENT_USER, &run_subkey, AUTOSTART_VALUE_NAME)
                .expect("read after disable"),
            None
        );
    }
}
