//! Applying verified Windows updates (silent NSIS upgrade & atomic portable EXE swap),
//! post-update `.old` executable cleanup, safe external URL launch, and Explorer reveal.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::time::Duration;

use loom_pal_api::PalError;
use loom_types::{InstallKind, PreparedUpdate};
use windows_sys::Win32::Foundation::{FALSE, GetLastError};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::handle::{
    OwnedHandle, map_win32_error, null_wide_ptr, os_str_to_wide_null, to_wide_null,
};
use crate::slow_prober::ensure_com_initialized;

use super::sha256::{CngSha256, is_valid_sha256_hex};
use super::winhttp::{move_file_replace, reject_reparse_point_if_exists};
use super::zip_extract::extract_single_file_from_zip;

/// CLI flag passed to the newly launched portable binary so it deletes the previous `.old` EXE.
const CLEANUP_OLD_EXE_FLAG: &str = "--loom-cleanup-old-exe";
/// Maximum wait for the previous portable process to exit before retrying `.old` removal.
const OLD_PID_WAIT_TIMEOUT_MS: u32 = 10_000;
/// Maximum number of retries when deleting `<current_exe>.old`.
const CLEANUP_DELETE_RETRIES: usize = 10;
/// Delay between cleanup delete retries.
const CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(200);
/// Portable binary entry name inside `loom-*-windows-*-portable.zip`.
const PORTABLE_EXE_ENTRY_NAME: &str = "loom-app.exe";

/// Inspects early CLI arguments for `--loom-cleanup-old-exe=<pid>` (or `--loom-cleanup-old-exe <pid>`)
/// and spawns a tiny detached background thread to wait for the old process and delete `<current_exe>.old`.
///
/// Never blocks application startup.
pub fn handle_post_update_cleanup_args(args: &[String]) {
    let Some(old_pid) = parse_cleanup_old_exe_pid(args) else {
        return;
    };
    if old_pid == 0 || old_pid == std::process::id() {
        return;
    }

    let Ok(current_exe) = std::env::current_exe() else {
        return;
    };

    let _ = std::thread::Builder::new()
        .name("loom-update-cleanup".into())
        .spawn(move || {
            wait_for_pid_exit(old_pid, OLD_PID_WAIT_TIMEOUT_MS);
            cleanup_stale_portable_files(&current_exe);
        });
}

/// Applies a downloaded and SHA-256-verified update payload.
///
/// Re-verifies the local artifact's SHA-256 digest before executing anything:
/// - [`InstallKind::Installed`]: launches the NSIS setup executable elevated via `ShellExecuteExW("runas")`
///   with `/S /AUTOSTART` (and optional `/RESTORE_ROUTE=<slug>`).
/// - [`InstallKind::Portable`]: extracts `loom-app.exe` to `<parent>\loom-app.exe.new`, atomically
///   swaps `current_exe -> <current_exe>.old` and `.new -> current_exe` with automatic rollback on
///   failure, and launches the new executable with `--loom-cleanup-old-exe=<current_pid>`.
/// - [`InstallKind::DevBuild`]: returns [`PalError::InvalidArgument`] without modifying files.
pub fn apply_prepared_update(
    prepared: &PreparedUpdate,
    restore_route: Option<&str>,
) -> Result<(), PalError> {
    if prepared.install_kind == InstallKind::DevBuild {
        return Err(PalError::InvalidArgument(
            "Development builds cannot be overwritten in place".into(),
        ));
    }

    verify_prepared_artifact_integrity(prepared)?;
    let safe_route = restore_route.and_then(sanitize_restore_route);

    match prepared.install_kind {
        InstallKind::Installed => launch_nsis_silent_upgrade(&prepared.artifact_path, safe_route),
        InstallKind::Portable => apply_portable_zip_swap(&prepared.artifact_path, safe_route),
        InstallKind::DevBuild => unreachable!(),
    }
}

/// Opens a validated `https://` URL (or loopback `http://` in debug/test builds) in the default browser.
pub fn open_external_url(url: &str) -> Result<(), PalError> {
    validate_external_url(url, cfg!(any(debug_assertions, test)))?;
    ensure_com_initialized();

    let wide_verb = to_wide_null("open");
    let wide_url = to_wide_null(url.trim());

    // SAFETY: `wide_verb` and `wide_url` are null-terminated UTF-16 strings.
    let rc = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            wide_verb.as_ptr(),
            wide_url.as_ptr(),
            null_wide_ptr(),
            null_wide_ptr(),
            SW_SHOWNORMAL,
        )
    };
    if (rc as isize) <= 32 {
        // SAFETY: Reads thread-local Win32 error set by `ShellExecuteW`.
        let err = unsafe { GetLastError() };
        return Err(PalError::OsError {
            code: if err != 0 {
                err as i32
            } else {
                rc as isize as i32
            },
            message: format!(
                "ShellExecuteW failed to open external URL (rc={})",
                rc as isize
            ),
        });
    }

    Ok(())
}

/// Reveals `path` in Windows File Explorer (selecting the file, or opening the directory directly).
pub fn reveal_in_file_manager(path: &Path) -> Result<(), PalError> {
    let display = path.to_string_lossy();
    if display.trim().is_empty() || display.contains('\0') || display.contains('"') {
        return Err(PalError::InvalidArgument(
            "invalid file path for Explorer reveal".into(),
        ));
    }

    ensure_com_initialized();

    let wide_verb = to_wide_null("open");
    let wide_file = to_wide_null("explorer.exe");
    let params = if path.is_dir() {
        format!("\"{display}\"")
    } else {
        format!("/select,\"{display}\"")
    };
    let wide_params = to_wide_null(&params);

    // SAFETY: `SHELLEXECUTEINFOW` is POD; wide strings remain alive across the FFI call.
    let mut sei: SHELLEXECUTEINFOW = unsafe { zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOASYNC;
    sei.lpVerb = wide_verb.as_ptr();
    sei.lpFile = wide_file.as_ptr();
    sei.lpParameters = wide_params.as_ptr();
    sei.nShow = SW_SHOWNORMAL;

    // SAFETY: All pointers in `sei` reference valid null-terminated UTF-16 buffers.
    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `ShellExecuteExW`.
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "reveal_in_file_manager"));
    }

    Ok(())
}

/// Parses `--loom-cleanup-old-exe=<pid>` or `--loom-cleanup-old-exe <pid>` from CLI arguments.
pub(crate) fn parse_cleanup_old_exe_pid(args: &[String]) -> Option<u32> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix(&format!("{CLEANUP_OLD_EXE_FLAG}=")) {
            return val.trim().parse::<u32>().ok();
        }
        if arg == CLEANUP_OLD_EXE_FLAG {
            return iter.next().and_then(|v| v.trim().parse::<u32>().ok());
        }
    }
    None
}

/// Validates and returns an ASCII lowercase route slug (`[a-z0-9-]`), rejecting unsafe characters.
pub(crate) fn sanitize_restore_route(route: &str) -> Option<&str> {
    let trimmed = route.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        .then_some(trimmed)
}

/// Validates a URL before passing it to `ShellExecuteW("open")`.
pub(crate) fn validate_external_url(url: &str, allow_dev_loopback: bool) -> Result<(), PalError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(PalError::InvalidArgument(
            "external URL must not be empty".into(),
        ));
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err(PalError::InvalidArgument(
            "external URL must not contain whitespace or control characters".into(),
        ));
    }

    if let Some(rest) = trimmed.strip_prefix("https://") {
        let host_part = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host_part.is_empty() {
            return Err(PalError::InvalidArgument(
                "external HTTPS URL is missing a host".into(),
            ));
        }
        return Ok(());
    }

    if allow_dev_loopback
        && let Some(rest) = trimmed.strip_prefix("http://")
        && (rest.starts_with("127.0.0.1:")
            || rest.starts_with("127.0.0.1/")
            || rest == "127.0.0.1"
            || rest.starts_with("localhost:")
            || rest.starts_with("localhost/")
            || rest == "localhost")
    {
        return Ok(());
    }

    Err(PalError::InvalidArgument(format!(
        "refusing to open non-HTTPS external URL '{trimmed}'"
    )))
}

/// Re-verifies that `prepared.artifact_path` exists, is not a reparse point, and matches `prepared.sha256`.
fn verify_prepared_artifact_integrity(prepared: &PreparedUpdate) -> Result<(), PalError> {
    if !is_valid_sha256_hex(&prepared.sha256) {
        return Err(PalError::InvalidArgument(format!(
            "invalid prepared update SHA-256 digest '{}'",
            prepared.sha256
        )));
    }
    if !prepared.artifact_path.is_file() {
        return Err(PalError::InvalidArgument(format!(
            "prepared update artifact '{}' does not exist",
            prepared.artifact_path.display()
        )));
    }
    reject_reparse_point_if_exists(&prepared.artifact_path)?;

    let actual_sha256 = CngSha256::hash_file(&prepared.artifact_path)?;
    if !actual_sha256.eq_ignore_ascii_case(&prepared.sha256) {
        return Err(PalError::OsError {
            code: -1,
            message: format!(
                "prepared update artifact SHA-256 verification failed: expected {}, got {}",
                prepared.sha256, actual_sha256
            ),
        });
    }
    Ok(())
}

/// Builds NSIS silent upgrade arguments (`/S /AUTOSTART` + optional `/RESTORE_ROUTE=<slug>`).
pub(crate) fn build_nsis_upgrade_args(restore_route: Option<&str>) -> String {
    match restore_route.and_then(sanitize_restore_route) {
        Some(slug) => format!("/S /AUTOSTART /RESTORE_ROUTE={slug}"),
        None => "/S /AUTOSTART".to_owned(),
    }
}

fn launch_nsis_silent_upgrade(
    installer_path: &Path,
    restore_route: Option<&str>,
) -> Result<(), PalError> {
    ensure_com_initialized();

    let params = build_nsis_upgrade_args(restore_route);
    let wide_verb = to_wide_null("runas");
    let wide_file = os_str_to_wide_null(installer_path.as_os_str());
    let wide_params = to_wide_null(&params);

    // SAFETY: `SHELLEXECUTEINFOW` is POD; wide buffers remain valid for the duration of the call.
    let mut sei: SHELLEXECUTEINFOW = unsafe { zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOASYNC;
    sei.lpVerb = wide_verb.as_ptr();
    sei.lpFile = wide_file.as_ptr();
    sei.lpParameters = wide_params.as_ptr();
    sei.nShow = SW_SHOWNORMAL;

    // SAFETY: All pointers in `sei` reference valid null-terminated UTF-16 buffers.
    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if ok == 0 {
        // SAFETY: Reads thread-local Win32 error set by `ShellExecuteExW` (`ERROR_CANCELLED` maps
        // cleanly to `PalError::Cancelled` when the user declines the UAC prompt).
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, None, "ShellExecuteExW(nsis_upgrade)"));
    }

    Ok(())
}

fn apply_portable_zip_swap(zip_path: &Path, restore_route: Option<&str>) -> Result<(), PalError> {
    let current_exe = std::env::current_exe()?;
    let parent_dir = current_exe.parent().ok_or_else(|| {
        PalError::InvalidArgument("current executable has no parent directory".into())
    })?;

    ensure_dir_writable(parent_dir)?;

    let new_exe = parent_dir.join(format!("{PORTABLE_EXE_ENTRY_NAME}.new"));
    let old_exe = append_path_suffix(&current_exe, ".old");
    reject_reparse_point_if_exists(&new_exe)?;
    reject_reparse_point_if_exists(&old_exe)?;

    // Remove any stale staging `.new` binary before extraction.
    if new_exe.exists() {
        let _ = fs::remove_file(&new_exe);
    }

    extract_single_file_from_zip(zip_path, PORTABLE_EXE_ENTRY_NAME, &new_exe)?;

    // Perform atomic running-EXE swap with automatic rollback on any failure.
    if old_exe.exists()
        && let Err(err) = fs::remove_file(&old_exe)
    {
        let _ = fs::remove_file(&new_exe);
        return Err(PalError::Io(err));
    }

    if let Err(err) = move_file_replace(&current_exe, &old_exe) {
        let _ = fs::remove_file(&new_exe);
        return Err(err);
    }

    if let Err(err) = move_file_replace(&new_exe, &current_exe) {
        // Roll back immediately so the user is never left without `loom-app.exe`.
        let _ = move_file_replace(&old_exe, &current_exe);
        let _ = fs::remove_file(&new_exe);
        return Err(err);
    }

    let mut cmd = Command::new(&current_exe);
    cmd.arg(format!("{CLEANUP_OLD_EXE_FLAG}={}", std::process::id()));
    if let Some(slug) = restore_route {
        cmd.arg(format!("--restore-route={slug}"));
    }

    if let Err(spawn_err) = cmd.spawn() {
        // Roll back the swap if the replacement binary failed to launch.
        let _ = move_file_replace(&current_exe, &new_exe);
        let _ = move_file_replace(&old_exe, &current_exe);
        let _ = fs::remove_file(&new_exe);
        return Err(PalError::Io(spawn_err));
    }

    Ok(())
}

fn ensure_dir_writable(dir: &Path) -> Result<(), PalError> {
    let probe = dir.join(format!(
        ".loom-update-write-probe-{}.tmp",
        std::process::id()
    ));
    match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(PalError::Io(err)),
    }
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn wait_for_pid_exit(pid: u32, timeout_ms: u32) {
    // SAFETY: `OpenProcess` with `PROCESS_SYNCHRONIZE` requests wait-only access.
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, FALSE, pid) };
    let Some(handle) = OwnedHandle::from_raw(raw) else {
        return;
    };
    // SAFETY: `handle` is valid with `PROCESS_SYNCHRONIZE` and bounded by `timeout_ms`.
    unsafe {
        WaitForSingleObject(handle.as_raw(), timeout_ms);
    }
}

fn cleanup_stale_portable_files(current_exe: &Path) {
    let old_exe = append_path_suffix(current_exe, ".old");
    for _ in 0..CLEANUP_DELETE_RETRIES {
        if !old_exe.exists() {
            break;
        }
        if fs::remove_file(&old_exe).is_ok() {
            break;
        }
        std::thread::sleep(CLEANUP_RETRY_DELAY);
    }

    if let Some(parent) = current_exe.parent() {
        let stale_new = parent.join(format!("{PORTABLE_EXE_ENTRY_NAME}.new"));
        if stale_new.exists() {
            let _ = fs::remove_file(&stale_new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_flag_parser_handles_equals_and_space_forms() {
        assert_eq!(
            parse_cleanup_old_exe_pid(&[
                "--restore-route=about".into(),
                "--loom-cleanup-old-exe=4242".into(),
            ]),
            Some(4242)
        );
        assert_eq!(
            parse_cleanup_old_exe_pid(&["--loom-cleanup-old-exe".into(), "9001".into()]),
            Some(9001)
        );
        assert_eq!(
            parse_cleanup_old_exe_pid(&["--loom-cleanup-old-exe=notanumber".into()]),
            None
        );
        assert_eq!(parse_cleanup_old_exe_pid(&["--other".into()]), None);
    }

    #[test]
    fn nsis_upgrade_args_sanitize_restore_route() {
        assert_eq!(build_nsis_upgrade_args(None), "/S /AUTOSTART");
        assert_eq!(
            build_nsis_upgrade_args(Some("about-page-1")),
            "/S /AUTOSTART /RESTORE_ROUTE=about-page-1"
        );
        // Unsafe characters or uppercase must be ignored rather than injected into command line.
        assert_eq!(
            build_nsis_upgrade_args(Some("about /D=C:\\evil")),
            "/S /AUTOSTART"
        );
        assert_eq!(build_nsis_upgrade_args(Some("ABOUT")), "/S /AUTOSTART");
    }

    #[test]
    fn external_url_validator_enforces_https_and_rejects_control_chars() {
        assert!(validate_external_url("https://github.com/wangdiandao/Loom", false).is_ok());
        assert!(validate_external_url("http://github.com/wangdiandao/Loom", false).is_err());
        assert!(validate_external_url("http://127.0.0.1:8080/release", false).is_err());
        assert!(validate_external_url("http://127.0.0.1:8080/release", true).is_ok());
        assert!(validate_external_url("file:///C:/Windows/System32/calc.exe", true).is_err());
        assert!(validate_external_url("https://github.com/a b", true).is_err());
        assert!(validate_external_url("https://github.com/a\r\nb", true).is_err());
    }

    #[test]
    fn apply_prepared_update_rejects_dev_build_and_tampered_sha256() {
        let dev = PreparedUpdate {
            version: "0.2.0".into(),
            artifact_path: PathBuf::from(r"C:\nonexistent\loom.zip"),
            sha256: "a".repeat(64),
            install_kind: InstallKind::DevBuild,
        };
        let err = apply_prepared_update(&dev, None).expect_err("dev build must fail");
        assert!(matches!(err, PalError::InvalidArgument(_)));

        let temp_file =
            std::env::temp_dir().join(format!("loom-apply-tamper-test-{}.zip", std::process::id()));
        fs::write(&temp_file, b"tampered-content").expect("write temp artifact");
        let tampered = PreparedUpdate {
            version: "0.2.0".into(),
            artifact_path: temp_file.clone(),
            sha256: "0".repeat(64),
            install_kind: InstallKind::Installed,
        };
        let err = apply_prepared_update(&tampered, None).expect_err("hash mismatch must fail");
        let _ = fs::remove_file(&temp_file);
        assert!(matches!(err, PalError::OsError { .. }));
    }
}
