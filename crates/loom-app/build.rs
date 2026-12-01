//! Windows MSVC binary hardening, application icon, and PE version resource embedding for `loom-app`.
//!
//! 1. Sets `/DEPENDENTLOADFLAG:0x800` (`LOAD_LIBRARY_SEARCH_SYSTEM32`) so the Windows PE
//!    loader resolves static DLL imports strictly from `%SystemRoot%\System32` and never
//!    from the executable's own folder (preventing DLL sideloading when elevated from
//!    user-writable locations such as `Downloads`).
//! 2. Statically links the MSVC VC++ runtime (`libcmt.lib` + `libvcruntime.lib`) while
//!    keeping Windows' built-in Universal CRT (`ucrt.lib`) dynamic, so portable `loom-app.exe`
//!    runs on clean Windows 10/11 installations without requiring the VC++ Redistributable.
//! 3. Compiles `assets/loom.ico` (`RT_ICON` + `RT_GROUP_ICON` ID `1`) and `VS_VERSION_INFO`
//!    (`RT_VERSION` ID `1`, synchronized from `CARGO_PKG_VERSION`) into a single Win32 `.res`
//!    resource file so Windows Explorer, Taskbar, Properties → Details, and Alt+Tab display
//!    Loom's icon and version metadata cleanly.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=../../assets/loom.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }

    configure_windows_msvc_hardening();
    embed_windows_resources();
}

fn configure_windows_msvc_hardening() {
    // Enforce LOAD_LIBRARY_SEARCH_SYSTEM32 (0x800) for all static PE imports.
    println!("cargo:rustc-link-arg=/DEPENDENTLOADFLAG:0x800");

    // Link VC++ runtime statically while keeping OS-provided Universal CRT (`ucrt.lib`) dynamic.
    if write_empty_msvcrt_stub() {
        for lib in [
            "libvcruntimed.lib",
            "vcruntime.lib",
            "vcruntimed.lib",
            "libcmtd.lib",
            "msvcrt.lib",
            "msvcrtd.lib",
            "libucrt.lib",
            "libucrtd.lib",
        ] {
            println!("cargo:rustc-link-arg=/NODEFAULTLIB:{lib}");
        }
        for lib in ["libcmt.lib", "libvcruntime.lib", "ucrt.lib"] {
            println!("cargo:rustc-link-arg=/DEFAULTLIB:{lib}");
        }
    }
}

/// Writes a minimal valid empty COFF object named `msvcrt.lib` into `OUT_DIR` so rustc's
/// default `-lmsvcrt` request resolves cleanly when linking `libcmt.lib` + `libvcruntime.lib`.
fn write_empty_msvcrt_stub() -> bool {
    let machine: &[u8] = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => &[0x64, 0x86],
        Ok("aarch64") => &[0x64, 0xAA],
        Ok("x86") => &[0x4C, 0x01],
        _ => return false,
    };

    // Minimal valid COFF object with a single empty `.drectve` section (matches MSVC arch).
    const EMPTY_COFF_BODY: &[u8] = &[
        1, 0, 94, 3, 96, 98, 60, 0, 0, 0, 1, 0, 0, 0, 0, 0, 132, 1, 46, 100, 114, 101, 99, 116,
        118, 101, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 10, 16, 0, 46, 100, 114, 101, 99, 116, 118, 101, 0, 0, 0, 0, 1, 0, 0, 0, 3, 0, 4, 0,
        0, 0,
    ];

    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return false;
    };
    let stub_path = Path::new(&out_dir).join("msvcrt.lib");
    let mut bytes = Vec::with_capacity(machine.len() + EMPTY_COFF_BODY.len());
    bytes.extend_from_slice(machine);
    bytes.extend_from_slice(EMPTY_COFF_BODY);

    if std::fs::write(&stub_path, &bytes).is_err() {
        return false;
    }
    println!("cargo:rustc-link-search=native={out_dir}");
    true
}

/// Generates a standard Win32 32-bit `.res` binary containing the application icon
/// (`RT_ICON` / `RT_GROUP_ICON` ID `1`) and `VS_VERSION_INFO` (`RT_VERSION` ID `1`)
/// and passes it directly to MSVC `link.exe`.
fn embed_windows_resources() {
    let (Ok(manifest_dir), Ok(out_dir)) = (
        std::env::var("CARGO_MANIFEST_DIR"),
        std::env::var("OUT_DIR"),
    ) else {
        return;
    };

    let mut res = Vec::with_capacity(4096);
    // Standard 32-bit `.res` leading empty record.
    append_res_record(&mut res, 0, 0, 0, 0, &[]);

    let ico_path = Path::new(&manifest_dir).join("../../assets/loom.ico");
    match std::fs::read(&ico_path) {
        Ok(ico_bytes) => {
            if !append_win32_icon_records(&mut res, &ico_bytes) {
                println!(
                    "cargo:warning=Invalid ICO file at {}; skipping PE icon embedding",
                    ico_path.display()
                );
            }
        }
        Err(_) => {
            println!(
                "cargo:warning=Could not read application icon at {}; skipping PE icon embedding",
                ico_path.display()
            );
        }
    }

    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let version_info = build_vs_version_info(&pkg_version);
    // RT_VERSION = 16, resource ID = 1, flags = MOVEABLE | PURE (0x1010), lang = en-US (0x0409)
    append_res_record(&mut res, 16, 1, 0x1010, 0x0409, &version_info);

    let res_path = Path::new(&out_dir).join("loom_resources.res");
    if std::fs::write(&res_path, res).is_ok() {
        println!("cargo:rustc-link-arg={}", res_path.display());
    }
}

fn append_win32_icon_records(res: &mut Vec<u8>, ico: &[u8]) -> bool {
    if ico.len() < 6 {
        return false;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    if reserved != 0 || ico_type != 1 || count == 0 {
        return false;
    }

    let Some(dir_end) = usize::from(count)
        .checked_mul(16)
        .and_then(|n| 6usize.checked_add(n))
    else {
        return false;
    };
    if ico.len() < dir_end {
        return false;
    }

    let mut group_dir = Vec::with_capacity(6 + usize::from(count) * 14);
    group_dir.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_dir.extend_from_slice(&1u16.to_le_bytes()); // idType = ICON
    group_dir.extend_from_slice(&count.to_le_bytes()); // idCount

    for index in 0..count {
        let off = 6 + usize::from(index) * 16;
        let width = ico[off];
        let height = ico[off + 1];
        let color_count = ico[off + 2];
        let entry_reserved = ico[off + 3];
        let planes = u16::from_le_bytes([ico[off + 4], ico[off + 5]]);
        let bit_count = u16::from_le_bytes([ico[off + 6], ico[off + 7]]);
        let bytes_in_res =
            u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]);
        let image_offset =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]]);

        let (Ok(start), Ok(len)) = (usize::try_from(image_offset), usize::try_from(bytes_in_res))
        else {
            return false;
        };
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        let Some(frame) = ico.get(start..end) else {
            return false;
        };

        let Some(resource_id) = index.checked_add(1) else {
            return false;
        };
        // RT_ICON = 3, flags = MOVEABLE | PURE (0x1010), lang = en-US (0x0409)
        append_res_record(res, 3, resource_id, 0x1010, 0x0409, frame);

        group_dir.push(width);
        group_dir.push(height);
        group_dir.push(color_count);
        group_dir.push(entry_reserved);
        group_dir.extend_from_slice(&planes.to_le_bytes());
        group_dir.extend_from_slice(&bit_count.to_le_bytes());
        group_dir.extend_from_slice(&bytes_in_res.to_le_bytes());
        group_dir.extend_from_slice(&resource_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, resource ID = 1, flags = MOVEABLE | PURE | DISCARDABLE (0x1030)
    append_res_record(res, 14, 1, 0x1030, 0x0409, &group_dir);
    true
}

/// Builds a Win32 `VS_VERSION_INFO` binary block (`en-US`, Unicode codepage `040904B0`).
fn build_vs_version_info(pkg_version: &str) -> Vec<u8> {
    let core = pkg_version.split(['-', '+']).next().unwrap_or("0.1.0");
    let mut parts = core.split('.').map(|s| s.parse::<u16>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let build: u16 = 0;

    let file_ver_ms = (u32::from(major) << 16) | u32::from(minor);
    let file_ver_ls = (u32::from(patch) << 16) | u32::from(build);
    let file_flags: u32 = if pkg_version.contains('-') {
        0x0000_0002
    } else {
        0
    }; // VS_FF_PRERELEASE
    let file_version_str = format!("{major}.{minor}.{patch}.{build}");

    let mut fixed = Vec::with_capacity(52);
    for word in [
        0xFEEF_04BDu32, // dwSignature
        0x0001_0000u32, // dwStrucVersion (1.0)
        file_ver_ms,    // dwFileVersionMS
        file_ver_ls,    // dwFileVersionLS
        file_ver_ms,    // dwProductVersionMS
        file_ver_ls,    // dwProductVersionLS
        0x0000_003Fu32, // dwFileFlagsMask (VS_FFI_FILEFLAGSMASK)
        file_flags,     // dwFileFlags
        0x0004_0004u32, // dwFileOS (VOS_NT_WINDOWS32)
        0x0000_0001u32, // dwFileType (VFT_APP)
        0u32,           // dwFileSubtype
        0u32,           // dwFileDateMS
        0u32,           // dwFileDateLS
    ] {
        fixed.extend_from_slice(&word.to_le_bytes());
    }

    let entries = [
        ("CompanyName", "Loom Contributors"),
        ("FileDescription", "Loom Task Manager"),
        ("FileVersion", file_version_str.as_str()),
        ("InternalName", "loom-app"),
        (
            "LegalCopyright",
            "Copyright (c) Loom Contributors (Apache-2.0)",
        ),
        ("OriginalFilename", "loom-app.exe"),
        ("ProductName", "Loom Task Manager"),
        ("ProductVersion", pkg_version),
    ];

    let mut string_children = Vec::new();
    for (key, value) in entries {
        pad_to_dword(&mut string_children);
        let value_utf16 = encode_utf16_nul(value);
        let value_words = u16::try_from(value_utf16.len() / 2).unwrap_or(0);
        let entry = build_version_block(key, 1, value_words, &value_utf16, &[]);
        string_children.extend_from_slice(&entry);
    }

    let string_table = build_version_block("040904B0", 1, 0, &[], &string_children);
    let string_file_info = build_version_block("StringFileInfo", 1, 0, &[], &string_table);

    let mut translation = Vec::with_capacity(4);
    translation.extend_from_slice(&0x0409u16.to_le_bytes()); // en-US
    translation.extend_from_slice(&0x04B0u16.to_le_bytes()); // Unicode (1200)
    let var_block = build_version_block("Translation", 0, 4, &translation, &[]);
    let var_file_info = build_version_block("VarFileInfo", 1, 0, &[], &var_block);

    let mut root_children = Vec::with_capacity(string_file_info.len() + var_file_info.len() + 4);
    root_children.extend_from_slice(&string_file_info);
    pad_to_dword(&mut root_children);
    root_children.extend_from_slice(&var_file_info);

    build_version_block(
        "VS_VERSION_INFO",
        0,
        u16::try_from(fixed.len()).unwrap_or(0),
        &fixed,
        &root_children,
    )
}

fn build_version_block(
    key: &str,
    w_type: u16,
    w_value_length: u16,
    value_bytes: &[u8],
    children_bytes: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(64 + value_bytes.len() + children_bytes.len());
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength placeholder
    buf.extend_from_slice(&w_value_length.to_le_bytes());
    buf.extend_from_slice(&w_type.to_le_bytes());
    buf.extend_from_slice(&encode_utf16_nul(key));

    if !value_bytes.is_empty() {
        pad_to_dword(&mut buf);
        buf.extend_from_slice(value_bytes);
    }
    if !children_bytes.is_empty() {
        pad_to_dword(&mut buf);
        buf.extend_from_slice(children_bytes);
    }

    let len = u16::try_from(buf.len()).unwrap_or(u16::MAX);
    buf[0..2].copy_from_slice(&len.to_le_bytes());
    buf
}

fn encode_utf16_nul(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn pad_to_dword(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn append_res_record(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    memory_flags: u16,
    lang_id: u16,
    data: &[u8],
) {
    let data_size = u32::try_from(data.len()).unwrap_or(0);
    out.extend_from_slice(&data_size.to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize (32 bytes for numeric Type + Name)
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Numeric Type prefix
    out.extend_from_slice(&type_id.to_le_bytes()); // Type ID
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Numeric Name prefix
    out.extend_from_slice(&name_id.to_le_bytes()); // Name ID
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&lang_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
