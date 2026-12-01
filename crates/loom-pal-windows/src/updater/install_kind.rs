//! Windows installation-kind detection (`Installed` vs `Portable` vs `DevBuild`).

use std::path::{Component, Path, PathBuf};
use std::ptr;

use loom_types::InstallKind;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_EXPAND_SZ, REG_SZ, RegOpenKeyExW,
    RegQueryValueExW,
};

use crate::handle::{OwnedRegKey, decode_wide_nul_nonempty, to_wide_null};

/// Registry subkey written by the official Loom NSIS per-machine installer.
const INSTALL_REG_SUBKEY: &str = r"Software\Loom\TaskManager";
/// Registry value storing the per-machine NSIS installation root directory.
const INSTALL_DIR_VALUE: &str = "InstallDir";
/// Uninstaller binary placed alongside `loom-app.exe` by the NSIS installer.
const UNINSTALLER_FILENAME: &str = "Uninstall.exe";

/// Detects whether the running binary is an NSIS system install, a portable archive, or a dev build.
pub fn detect_install_kind() -> InstallKind {
    if cfg!(debug_assertions) {
        return InstallKind::DevBuild;
    }

    let Ok(current_exe) = std::env::current_exe() else {
        return InstallKind::Portable;
    };

    let registry_dir = read_install_dir_from_registry();
    let has_uninstall = current_exe
        .parent()
        .is_some_and(|dir| dir.join(UNINSTALLER_FILENAME).is_file());

    classify_install_kind(false, &current_exe, registry_dir.as_deref(), has_uninstall)
}

/// Pure classification helper enabling deterministic unit testing of all installation kinds.
pub(crate) fn classify_install_kind(
    is_debug_build: bool,
    current_exe: &Path,
    registry_install_dir: Option<&Path>,
    has_uninstall_exe: bool,
) -> InstallKind {
    if is_debug_build || is_dev_build_exe_path(current_exe) {
        return InstallKind::DevBuild;
    }

    let Some(exe_parent) = current_exe.parent() else {
        return InstallKind::Portable;
    };
    let Some(install_dir) = registry_install_dir else {
        return InstallKind::Portable;
    };

    if has_uninstall_exe && normalize_windows_dir(exe_parent) == normalize_windows_dir(install_dir)
    {
        InstallKind::Installed
    } else {
        InstallKind::Portable
    }
}

/// Returns `true` if `exe_path` resides under a Cargo `\target\debug\` or `\target\release\` directory.
pub(crate) fn is_dev_build_exe_path(exe_path: &Path) -> bool {
    let normals: Vec<String> = exe_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();

    // Match `...\target\debug\...` or `...\target\release\...` (including target triple subdir).
    for (idx, seg) in normals.iter().enumerate() {
        if seg != "target" {
            continue;
        }
        if let Some(next) = normals.get(idx + 1)
            && (next == "debug" || next == "release")
            && idx + 2 < normals.len()
        {
            return true;
        }
        if let Some(after_triple) = normals.get(idx + 2)
            && (after_triple == "debug" || after_triple == "release")
            && idx + 3 < normals.len()
        {
            return true;
        }
    }

    false
}

/// Canonicalizes (when available) and normalizes a Windows directory path for case-insensitive
/// equality comparisons, stripping any extended-length `\\?\` prefix and trailing separators.
pub(crate) fn normalize_windows_dir(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut normalized = stripped.replace('/', "\\");
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    normalized.to_lowercase()
}

/// Queries `HKLM\Software\Loom\TaskManager` value `"InstallDir"` from the 64-bit registry view.
fn read_install_dir_from_registry() -> Option<PathBuf> {
    let wide_subkey = to_wide_null(INSTALL_REG_SUBKEY);
    let mut raw_key: HKEY = ptr::null_mut();

    // SAFETY: `wide_subkey` is null-terminated UTF-16 and `raw_key` receives the opened `HKEY`.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            wide_subkey.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut raw_key,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedRegKey::from_raw(raw_key)?;

    let wide_val = to_wide_null(INSTALL_DIR_VALUE);
    let mut reg_type: u32 = 0;
    let mut byte_len: u32 = 0;

    // SAFETY: First `RegQueryValueExW` call with null data buffer queries required byte length.
    let size_status = unsafe {
        RegQueryValueExW(
            key.as_raw(),
            wide_val.as_ptr(),
            ptr::null(),
            &mut reg_type,
            ptr::null_mut(),
            &mut byte_len,
        )
    };
    if size_status != ERROR_SUCCESS
        || byte_len == 0
        || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ)
    {
        return None;
    }

    let unit_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; unit_len.saturating_add(1)];
    let mut actual_bytes = (buf.len() * 2) as u32;

    // SAFETY: `buf` is allocated with `actual_bytes` bytes for `RegQueryValueExW`.
    let read_status = unsafe {
        RegQueryValueExW(
            key.as_raw(),
            wide_val.as_ptr(),
            ptr::null(),
            &mut reg_type,
            buf.as_mut_ptr().cast::<u8>(),
            &mut actual_bytes,
        )
    };
    if read_status != ERROR_SUCCESS || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ) {
        return None;
    }

    decode_wide_nul_nonempty(&buf).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_build_detection_handles_debug_flag_and_cargo_target_paths() {
        assert_eq!(
            classify_install_kind(
                true,
                Path::new(r"C:\Program Files\Loom\loom-app.exe"),
                Some(Path::new(r"C:\Program Files\Loom")),
                true,
            ),
            InstallKind::DevBuild
        );

        assert!(is_dev_build_exe_path(Path::new(
            r"E:\repos\Loom\target\debug\loom-app.exe"
        )));
        assert!(is_dev_build_exe_path(Path::new(
            r"E:\repos\Loom\target\release\loom-app.exe"
        )));
        assert!(is_dev_build_exe_path(Path::new(
            r"E:\repos\Loom\TARGET\x86_64-pc-windows-msvc\RELEASE\loom-app.exe"
        )));
        assert!(!is_dev_build_exe_path(Path::new(
            r"C:\Program Files\Loom\loom-app.exe"
        )));
        assert!(!is_dev_build_exe_path(Path::new(
            r"D:\Portable\Loom\loom-app.exe"
        )));
    }

    #[test]
    fn installed_vs_portable_classification_verifies_dir_and_uninstaller() {
        assert_eq!(
            classify_install_kind(
                false,
                Path::new(r"\\?\C:\Program Files\Loom\loom-app.exe"),
                Some(Path::new(r"c:\program files\loom\")),
                true,
            ),
            InstallKind::Installed
        );

        // Missing Uninstall.exe falls back to Portable even when directory matches.
        assert_eq!(
            classify_install_kind(
                false,
                Path::new(r"C:\Program Files\Loom\loom-app.exe"),
                Some(Path::new(r"C:\Program Files\Loom")),
                false,
            ),
            InstallKind::Portable
        );

        // Different directory falls back to Portable even if registry key exists.
        assert_eq!(
            classify_install_kind(
                false,
                Path::new(r"D:\Tools\Loom\loom-app.exe"),
                Some(Path::new(r"C:\Program Files\Loom")),
                true,
            ),
            InstallKind::Portable
        );

        // Missing registry key classifies as Portable.
        assert_eq!(
            classify_install_kind(false, Path::new(r"D:\Tools\Loom\loom-app.exe"), None, true,),
            InstallKind::Portable
        );
    }
}
