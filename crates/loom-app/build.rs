//! Windows MSVC binary hardening and application icon resource embedding for `loom-app`.
//!
//! 1. Sets `/DEPENDENTLOADFLAG:0x800` (`LOAD_LIBRARY_SEARCH_SYSTEM32`) so the Windows PE
//!    loader resolves static DLL imports strictly from `%SystemRoot%\System32` and never
//!    from the executable's own folder (preventing DLL sideloading when elevated from
//!    user-writable locations such as `Downloads`).
//! 2. Statically links the MSVC VC++ runtime (`libcmt.lib` + `libvcruntime.lib`) while
//!    keeping Windows' built-in Universal CRT (`ucrt.lib`) dynamic, so portable `loom-app.exe`
//!    runs on clean Windows 10/11 installations without requiring the VC++ Redistributable.
//! 3. Compiles `assets/loom.ico` into a standard Win32 `.res` resource file (`RT_ICON` +
//!    `RT_GROUP_ICON` ID `1`) so Windows Explorer, Taskbar, and Alt+Tab display the Loom logo.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/loom.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }

    configure_windows_msvc_hardening();
    embed_windows_app_icon();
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

/// Generates a standard Win32 32-bit `.res` binary containing `RT_ICON` entries and an
/// `RT_GROUP_ICON` (ID `1`) from `assets/loom.ico` and passes it directly to MSVC `link.exe`.
fn embed_windows_app_icon() {
    let (Ok(manifest_dir), Ok(out_dir)) = (
        std::env::var("CARGO_MANIFEST_DIR"),
        std::env::var("OUT_DIR"),
    ) else {
        return;
    };

    let ico_path = Path::new(&manifest_dir).join("../../assets/loom.ico");
    let Ok(ico_bytes) = std::fs::read(&ico_path) else {
        println!(
            "cargo:warning=Could not read application icon at {}; skipping PE icon embedding",
            ico_path.display()
        );
        return;
    };

    let Some(res_bytes) = build_win32_icon_res(&ico_bytes) else {
        println!(
            "cargo:warning=Invalid ICO file at {}; skipping PE icon embedding",
            ico_path.display()
        );
        return;
    };

    let res_path = Path::new(&out_dir).join("loom_icon.res");
    if std::fs::write(&res_path, res_bytes).is_ok() {
        println!("cargo:rustc-link-arg={}", res_path.display());
    }
}

fn build_win32_icon_res(ico: &[u8]) -> Option<Vec<u8>> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    if reserved != 0 || ico_type != 1 || count == 0 {
        return None;
    }

    let dir_end = 6usize.checked_add(usize::from(count).checked_mul(16)?)?;
    if ico.len() < dir_end {
        return None;
    }

    let mut res = Vec::with_capacity(ico.len() + 256);
    // Standard 32-bit `.res` leading empty record.
    append_res_record(&mut res, 0, 0, 0, 0, &[]);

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

        let start = usize::try_from(image_offset).ok()?;
        let len = usize::try_from(bytes_in_res).ok()?;
        let end = start.checked_add(len)?;
        let frame = ico.get(start..end)?;

        let resource_id = index.checked_add(1)?;
        // RT_ICON = 3, flags = MOVEABLE | PURE (0x1010), lang = en-US (0x0409)
        append_res_record(&mut res, 3, resource_id, 0x1010, 0x0409, frame);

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
    append_res_record(&mut res, 14, 1, 0x1030, 0x0409, &group_dir);
    Some(res)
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
