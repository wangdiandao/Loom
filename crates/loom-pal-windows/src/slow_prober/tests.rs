use std::io::Cursor;
use std::mem::{align_of, offset_of, size_of};
use std::sync::Barrier;
use std::time::Duration;

use loom_types::ProcessArch;
use windows_sys::Win32::System::Diagnostics::Debug::IMAGE_LOAD_CONFIG_DIRECTORY64;
use windows_sys::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
    IMAGE_FILE_MACHINE_I386, IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_MACHINE_INFORMATION, ProcessMachineTypeInfo,
};

use super::icon::fetch_extract_icon_ex;
use super::pe_arch::{
    CHPE_METADATA_POINTER_OFFSET, MAX_PE_SECTIONS, MIN_LOAD_CONFIG_SIZE_FOR_CHPE, PeImageArchInfo,
    parse_pe_arch_info,
};
use super::process_meta::{Wow64Process2Info, classify_process_arch};
use super::*;
use crate::handle::{OwnedHandle, to_wide_null};

#[test]
fn network_path_detection_handles_unc_extended_and_local_paths() {
    let prober = WindowsSlowProber::new();

    // Standard and extended UNC paths must always be detected as network paths.
    assert!(is_unc_path(r"\\server\share\app.exe"));
    assert!(is_unc_path(r"\\?\UNC\server\share\app.exe"));
    assert!(is_unc_path(r"\\.\UNC\fileserver\tools\tool.exe"));
    assert!(is_unc_path("//server/share/app.exe"));
    assert!(prober.is_network_path(r"\\server\share\app.exe"));
    assert!(prober.is_network_path(r"\\?\UNC\server\share\app.exe"));

    // Local system drive paths must NOT be flagged as UNC or network paths.
    assert!(!is_unc_path(r"C:\Windows\notepad.exe"));
    assert!(!is_unc_path(r"\\?\C:\Windows\notepad.exe"));
    assert!(!prober.is_network_path(r"C:\Windows\notepad.exe"));
    assert!(!prober.is_network_path(r"\\?\C:\Windows\notepad.exe"));

    // Target keys group by drive letter or UNC share.
    assert_eq!(circuit_target_key(r"C:\Windows\notepad.exe"), "C:");
    assert_eq!(circuit_target_key(r"\\?\d:\Apps\demo.exe"), "D:");
    assert_eq!(
        circuit_target_key(r"\\filesrv\share\bin\tool.exe"),
        r"\\filesrv\share"
    );
    assert_eq!(
        circuit_target_key(r"\\?\UNC\filesrv\share\bin\tool.exe"),
        r"\\filesrv\share"
    );
}

#[test]
fn premultiplied_lanczos_preserves_transparent_edge_color_without_dark_halo() {
    // 4x4 image: left half solid white (255,255,255,255), right half fully transparent black (0,0,0,0).
    let mut src = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..2 {
            let idx = (y * 4 + x) * 4;
            src[idx] = 255;
            src[idx + 1] = 255;
            src[idx + 2] = 255;
            src[idx + 3] = 255;
        }
    }
    // Downsample 4x4 -> 3x3 (fractional boundary where straight-alpha leaks dark fringe).
    let dst = resample_rgba_premultiplied(&src, 4, 4, 3, 3);
    assert_eq!(dst.len(), 3 * 3 * 4);
    // Any semi-transparent or opaque pixel must retain pure white RGB (255,255,255), never darkened gray!
    for px in dst.as_chunks::<4>().0 {
        if px[3] > 0 {
            assert!(
                px[0] >= 250 && px[1] >= 250 && px[2] >= 250,
                "expected clean white edge without dark halo, got {:?}",
                px
            );
        }
    }
}

/// Builds a synthetic PE32+ image in memory with one `.rdata` section (`RVA 0x2000`, raw offset `0x400`).
fn build_synthetic_pe32_plus(
    machine: IMAGE_FILE_MACHINE,
    load_config: Option<(u32, u32, u64)>,
) -> Vec<u8> {
    // Layout:
    // 0x000..0x040: DOS header (`e_lfanew = 0x80`)
    // 0x080..0x098: `PE\0\0` + 20-byte COFF FileHeader (`NumberOfSections = 1`, `SizeOfOptionalHeader = 0xF0`)
    // 0x098..0x188: PE32+ Optional Header (`0xF0` bytes, 16 data directories)
    // 0x188..0x1B0: Section header #0 (`.rdata`, RVA `0x2000`, VirtualSize `0x400`, RawSize `0x400`, RawPtr `0x400`)
    // 0x400..0x800: `.rdata` payload (Load Config at RVA `0x2000` -> file offset `0x400`)
    let mut img = vec![0u8; 0x800];

    // DOS header
    img[0..2].copy_from_slice(b"MZ");
    let e_lfanew: u32 = 0x80;
    img[0x3C..0x40].copy_from_slice(&e_lfanew.to_le_bytes());

    // NT signature + COFF header
    let nt = e_lfanew as usize;
    img[nt..nt + 4].copy_from_slice(b"PE\0\0");
    img[nt + 4..nt + 6].copy_from_slice(&machine.to_le_bytes());
    img[nt + 6..nt + 8].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    img[nt + 20..nt + 22].copy_from_slice(&0x00F0u16.to_le_bytes()); // SizeOfOptionalHeader

    // PE32+ Optional Header
    let opt = nt + 24;
    img[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes()); // PE32+ magic
    img[opt + 0x6C..opt + 0x70].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

    if let Some((dir_size, struct_size, chpe_ptr)) = load_config {
        // DataDirectory[10] = IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG at opt + 0xC0
        img[opt + 0xC0..opt + 0xC4].copy_from_slice(&0x2000u32.to_le_bytes());
        img[opt + 0xC4..opt + 0xC8].copy_from_slice(&dir_size.to_le_bytes());

        // IMAGE_LOAD_CONFIG_DIRECTORY64 at raw offset 0x400
        let lc = 0x400usize;
        img[lc..lc + 4].copy_from_slice(&struct_size.to_le_bytes());
        if struct_size >= MIN_LOAD_CONFIG_SIZE_FOR_CHPE {
            let chpe_off = lc + CHPE_METADATA_POINTER_OFFSET as usize;
            img[chpe_off..chpe_off + 8].copy_from_slice(&chpe_ptr.to_le_bytes());
        }
    }

    // Section #0: .rdata
    let sec = opt + 0xF0;
    img[sec..sec + 6].copy_from_slice(b".rdata");
    img[sec + 8..sec + 12].copy_from_slice(&0x400u32.to_le_bytes()); // VirtualSize
    img[sec + 12..sec + 16].copy_from_slice(&0x2000u32.to_le_bytes()); // VirtualAddress
    img[sec + 16..sec + 20].copy_from_slice(&0x400u32.to_le_bytes()); // SizeOfRawData
    img[sec + 20..sec + 24].copy_from_slice(&0x400u32.to_le_bytes()); // PointerToRawData

    img
}

#[test]
fn process_machine_information_and_load_config_abi_layout() {
    assert_eq!(ProcessMachineTypeInfo, 9);
    assert_eq!(size_of::<PROCESS_MACHINE_INFORMATION>(), 8);
    assert_eq!(align_of::<PROCESS_MACHINE_INFORMATION>(), 4);
    assert_eq!(offset_of!(PROCESS_MACHINE_INFORMATION, ProcessMachine), 0);
    assert_eq!(offset_of!(PROCESS_MACHINE_INFORMATION, Res0), 2);
    assert_eq!(
        offset_of!(PROCESS_MACHINE_INFORMATION, MachineAttributes),
        4
    );

    assert_eq!(offset_of!(IMAGE_LOAD_CONFIG_DIRECTORY64, Size), 0);
    assert_eq!(
        offset_of!(IMAGE_LOAD_CONFIG_DIRECTORY64, CHPEMetadataPointer),
        CHPE_METADATA_POINTER_OFFSET as usize
    );
    assert_eq!(CHPE_METADATA_POINTER_OFFSET, 0xC8);
    assert_eq!(MIN_LOAD_CONFIG_SIZE_FOR_CHPE, 0xD0);
}

#[test]
fn classify_process_arch_decision_table() {
    let mut never_call_pe = || -> Option<PeImageArchInfo> {
        panic!("PE inspection must not be called when kernel metadata is already conclusive");
    };

    // Failed / access-denied API calls must NEVER be treated as native.
    assert_eq!(
        classify_process_arch(None, None, &mut never_call_pe),
        ProcessArch::Unknown
    );
    assert_eq!(
        classify_process_arch(Some(IMAGE_FILE_MACHINE_UNKNOWN), None, &mut never_call_pe),
        ProcessArch::Unknown
    );

    // x64 host: native x64 and WOW64 x86 (with and without ProcessMachineTypeInfo).
    let x64_native = Some(Wow64Process2Info {
        process_machine: IMAGE_FILE_MACHINE_UNKNOWN,
        native_machine: IMAGE_FILE_MACHINE_AMD64,
    });
    let x64_wow64_x86 = Some(Wow64Process2Info {
        process_machine: IMAGE_FILE_MACHINE_I386,
        native_machine: IMAGE_FILE_MACHINE_AMD64,
    });
    assert_eq!(
        classify_process_arch(
            Some(IMAGE_FILE_MACHINE_AMD64),
            x64_native,
            &mut never_call_pe
        ),
        ProcessArch::X64
    );
    assert_eq!(
        classify_process_arch(None, x64_native, &mut never_call_pe),
        ProcessArch::X64
    );
    assert_eq!(
        classify_process_arch(
            Some(IMAGE_FILE_MACHINE_I386),
            x64_wow64_x86,
            &mut never_call_pe
        ),
        ProcessArch::X86
    );
    assert_eq!(
        classify_process_arch(None, x64_wow64_x86, &mut never_call_pe),
        ProcessArch::X86
    );

    // Native 32-bit x86 host.
    let x86_native = Some(Wow64Process2Info {
        process_machine: IMAGE_FILE_MACHINE_UNKNOWN,
        native_machine: IMAGE_FILE_MACHINE_I386,
    });
    assert_eq!(
        classify_process_arch(None, x86_native, &mut never_call_pe),
        ProcessArch::X86
    );

    // ARM64 host WITH ProcessMachineTypeInfo (Windows 11+).
    let arm64_non_wow64 = Some(Wow64Process2Info {
        process_machine: IMAGE_FILE_MACHINE_UNKNOWN,
        native_machine: IMAGE_FILE_MACHINE_ARM64,
    });
    let arm64_wow64_x86 = Some(Wow64Process2Info {
        process_machine: IMAGE_FILE_MACHINE_I386,
        native_machine: IMAGE_FILE_MACHINE_ARM64,
    });
    assert_eq!(
        classify_process_arch(
            Some(IMAGE_FILE_MACHINE_ARM64),
            arm64_non_wow64,
            &mut never_call_pe
        ),
        ProcessArch::Arm64
    );
    assert_eq!(
        classify_process_arch(
            Some(IMAGE_FILE_MACHINE_I386),
            arm64_wow64_x86,
            &mut never_call_pe
        ),
        ProcessArch::X86
    );

    // ARM64 host + ProcessMachineTypeInfo = AMD64: CHPE distinguishes Arm64Ec vs emulated X64.
    let mut probed = 0usize;
    assert_eq!(
        classify_process_arch(Some(IMAGE_FILE_MACHINE_AMD64), arm64_non_wow64, || {
            probed += 1;
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_AMD64,
                has_chpe_metadata: true,
            })
        }),
        ProcessArch::Arm64Ec
    );
    assert_eq!(probed, 1);

    assert_eq!(
        classify_process_arch(Some(IMAGE_FILE_MACHINE_AMD64), arm64_non_wow64, || {
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_AMD64,
                has_chpe_metadata: false,
            })
        }),
        ProcessArch::X64
    );
    // ARM64X image running in ARM64EC mode (ProcessMachineTypeInfo reports AMD64, CHPE present).
    assert_eq!(
        classify_process_arch(Some(IMAGE_FILE_MACHINE_AMD64), arm64_non_wow64, || {
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_ARM64,
                has_chpe_metadata: true,
            })
        }),
        ProcessArch::Arm64Ec
    );
    // Network bypass or inaccessible local file falls back cleanly to X64 when kernel says AMD64.
    assert_eq!(
        classify_process_arch(Some(IMAGE_FILE_MACHINE_AMD64), arm64_non_wow64, || None),
        ProcessArch::X64
    );

    // ARM64 host WITHOUT ProcessMachineTypeInfo (Windows 10 fallback).
    assert_eq!(
        classify_process_arch(None, arm64_wow64_x86, &mut never_call_pe),
        ProcessArch::X86
    );
    let arm64_wow64_amd64 = Some(Wow64Process2Info {
        process_machine: IMAGE_FILE_MACHINE_AMD64,
        native_machine: IMAGE_FILE_MACHINE_ARM64,
    });
    assert_eq!(
        classify_process_arch(None, arm64_wow64_amd64, || {
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_AMD64,
                has_chpe_metadata: true,
            })
        }),
        ProcessArch::Arm64Ec
    );
    assert_eq!(
        classify_process_arch(None, arm64_wow64_amd64, || {
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_AMD64,
                has_chpe_metadata: false,
            })
        }),
        ProcessArch::X64
    );

    // Non-WOW64 on ARM64 without ProcessMachineTypeInfo MUST consult local PE metadata and
    // return Unknown (never blindly Arm64) when local PE inspection is unavailable/bypassed.
    assert_eq!(
        classify_process_arch(None, arm64_non_wow64, || {
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_ARM64,
                has_chpe_metadata: false,
            })
        }),
        ProcessArch::Arm64
    );
    assert_eq!(
        classify_process_arch(None, arm64_non_wow64, || {
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_AMD64,
                has_chpe_metadata: true,
            })
        }),
        ProcessArch::Arm64Ec
    );
    assert_eq!(
        classify_process_arch(None, arm64_non_wow64, || {
            Some(PeImageArchInfo {
                machine: IMAGE_FILE_MACHINE_AMD64,
                has_chpe_metadata: false,
            })
        }),
        ProcessArch::X64
    );
    assert_eq!(
        classify_process_arch(None, arm64_non_wow64, || None),
        ProcessArch::Unknown
    );
}

#[test]
fn pe_arch_parser_handles_load_config_chpe_and_malformed_inputs() {
    // 1. Valid AMD64 PE32+ without Load Config directory.
    let amd64_no_lc = build_synthetic_pe32_plus(IMAGE_FILE_MACHINE_AMD64, None);
    assert_eq!(
        parse_pe_arch_info(&mut Cursor::new(&amd64_no_lc)),
        Some(PeImageArchInfo {
            machine: IMAGE_FILE_MACHINE_AMD64,
            has_chpe_metadata: false,
        })
    );

    // 2. Valid AMD64 PE32+ with Load Config and CHPEMetadataPointer == 0.
    let amd64_chpe_zero =
        build_synthetic_pe32_plus(IMAGE_FILE_MACHINE_AMD64, Some((0x140, 0x140, 0)));
    assert_eq!(
        parse_pe_arch_info(&mut Cursor::new(&amd64_chpe_zero)),
        Some(PeImageArchInfo {
            machine: IMAGE_FILE_MACHINE_AMD64,
            has_chpe_metadata: false,
        })
    );

    // 3. Valid AMD64 PE32+ with non-zero CHPEMetadataPointer (ARM64EC), including legacy 0x40 dir size.
    let arm64ec =
        build_synthetic_pe32_plus(IMAGE_FILE_MACHINE_AMD64, Some((0x40, 0x140, 0x1_4000_9800)));
    assert_eq!(
        parse_pe_arch_info(&mut Cursor::new(&arm64ec)),
        Some(PeImageArchInfo {
            machine: IMAGE_FILE_MACHINE_AMD64,
            has_chpe_metadata: true,
        })
    );

    // 4. Valid AMD64 PE32+ with Load Config Size < 0xD0 (pre-CHPE structure).
    let amd64_small_lc =
        build_synthetic_pe32_plus(IMAGE_FILE_MACHINE_AMD64, Some((0x94, 0x94, 0xDEAD_BEEF)));
    assert_eq!(
        parse_pe_arch_info(&mut Cursor::new(&amd64_small_lc)),
        Some(PeImageArchInfo {
            machine: IMAGE_FILE_MACHINE_AMD64,
            has_chpe_metadata: false,
        })
    );

    // 5. Valid native ARM64 PE32+.
    let native_arm64 = build_synthetic_pe32_plus(IMAGE_FILE_MACHINE_ARM64, Some((0x140, 0x140, 0)));
    assert_eq!(
        parse_pe_arch_info(&mut Cursor::new(&native_arm64)),
        Some(PeImageArchInfo {
            machine: IMAGE_FILE_MACHINE_ARM64,
            has_chpe_metadata: false,
        })
    );

    // 6. Valid 32-bit PE32 image.
    let mut pe32 = build_synthetic_pe32_plus(IMAGE_FILE_MACHINE_I386, None);
    let opt = 0x80 + 24;
    pe32[opt..opt + 2].copy_from_slice(&0x010Bu16.to_le_bytes());
    assert_eq!(
        parse_pe_arch_info(&mut Cursor::new(&pe32)),
        Some(PeImageArchInfo {
            machine: IMAGE_FILE_MACHINE_I386,
            has_chpe_metadata: false,
        })
    );

    // 7. Malformed / truncated / bad-RVA inputs MUST cleanly return None.
    assert_eq!(parse_pe_arch_info(&mut Cursor::new(&[])), None);
    assert_eq!(parse_pe_arch_info(&mut Cursor::new(&[0u8; 32])), None);

    let mut bad_dos = amd64_no_lc.clone();
    bad_dos[0] = b'X';
    assert_eq!(parse_pe_arch_info(&mut Cursor::new(&bad_dos)), None);

    let mut bad_pe_sig = amd64_no_lc.clone();
    bad_pe_sig[0x80] = b'N';
    assert_eq!(parse_pe_arch_info(&mut Cursor::new(&bad_pe_sig)), None);

    let mut too_many_sections = amd64_no_lc.clone();
    too_many_sections[0x86..0x88].copy_from_slice(&((MAX_PE_SECTIONS as u16) + 1).to_le_bytes());
    assert_eq!(
        parse_pe_arch_info(&mut Cursor::new(&too_many_sections)),
        None
    );

    let mut bad_rva = arm64ec.clone();
    // Point Load Config RVA outside `.rdata` (0x2000..0x2400).
    bad_rva[opt + 0xC0..opt + 0xC4].copy_from_slice(&0x9000u32.to_le_bytes());
    assert_eq!(parse_pe_arch_info(&mut Cursor::new(&bad_rva)), None);

    // Truncated right before CHPEMetadataPointer (raw offset 0x400 + 0xC8 = 0x4C8).
    let truncated_lc = arm64ec[..0x4C8].to_vec();
    assert_eq!(parse_pe_arch_info(&mut Cursor::new(&truncated_lc)), None);
}

#[test]
fn query_process_arch_live_current_process_and_pe_cache_and_network_bypass() {
    let prober = WindowsSlowProber::new();

    // SAFETY: Opening the current process with minimal read-only query rights is safe.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, std::process::id()) };
    let handle = OwnedHandle::from_raw(raw).expect("OpenProcess on current PID must succeed");

    let exe_path = query_process_image_path(handle.as_raw());
    let arch = query_process_arch(handle.as_raw(), || {
        prober.probe_pe_arch(exe_path.as_deref())
    });

    #[cfg(target_arch = "x86_64")]
    assert_eq!(arch, ProcessArch::X64);
    #[cfg(target_arch = "x86")]
    assert_eq!(arch, ProcessArch::X86);
    #[cfg(target_arch = "aarch64")]
    assert_eq!(arch, ProcessArch::Arm64);
    #[cfg(target_arch = "arm64ec")]
    assert_eq!(arch, ProcessArch::Arm64Ec);

    // Verify local PE header parsing + case-insensitive caching on the live test executable.
    let exe_str = exe_path.expect("current process exe_path must exist");
    let info = prober
        .probe_pe_arch(Some(&exe_str))
        .expect("current executable must parse as a valid PE image");
    #[cfg(target_arch = "x86_64")]
    assert_eq!(info.machine, IMAGE_FILE_MACHINE_AMD64);
    #[cfg(target_arch = "x86")]
    assert_eq!(info.machine, IMAGE_FILE_MACHINE_I386);
    #[cfg(target_arch = "aarch64")]
    assert_eq!(info.machine, IMAGE_FILE_MACHINE_ARM64);

    assert_eq!(prober.pe_arch_cache.read().len(), 1);
    assert_eq!(
        prober.probe_pe_arch(Some(&exe_str.to_uppercase())),
        Some(info)
    );
    assert_eq!(prober.pe_arch_cache.read().len(), 1);

    // UNC paths must bypass disk reads completely and never touch the PE cache.
    assert_eq!(
        prober.probe_pe_arch(Some(r"\\fileserver\share\app.exe")),
        None
    );
    assert_eq!(prober.pe_arch_cache.read().len(), 1);
}

#[test]
fn concurrent_probe_exe_asset_serializes_shell_icon_extraction() {
    let current_exe = std::env::current_exe()
        .expect("current test executable path must resolve")
        .to_string_lossy()
        .into_owned();
    let targets = [
        r"C:\Windows\System32\cmd.exe".to_owned(),
        r"C:\Windows\System32\notepad.exe".to_owned(),
        r"C:\Windows\explorer.exe".to_owned(),
        current_exe,
    ];

    let prober = WindowsSlowProber::with_circuit_breaker(CircuitBreaker::with_config(
        Duration::from_secs(10),
        Duration::from_secs(1),
    ));
    let barrier = Barrier::new(2);

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(2);
        for worker_idx in 0..2usize {
            let prober = &prober;
            let barrier = &barrier;
            let targets = &targets;
            handles.push(scope.spawn(move || {
                // Pass 1: both threads probe the same executable simultaneously.
                // Pass 2: staggered order so both threads race on distinct executables.
                for pass in 0..2usize {
                    for step in 0..targets.len() {
                        let idx = if pass == 0 {
                            step
                        } else {
                            (step + worker_idx) % targets.len()
                        };
                        let path = &targets[idx];
                        barrier.wait();
                        let asset = prober.probe_exe_asset(path).unwrap_or_else(|err| {
                            panic!(
                                "worker {worker_idx} pass {pass} probe_exe_asset({path}) failed: {err}"
                            )
                        });
                        let icon = asset.icon.as_ref().unwrap_or_else(|| {
                            panic!(
                                "worker {worker_idx} pass {pass} expected icon for {path}, got None"
                            )
                        });
                        assert!(icon.width > 0 && icon.height > 0);
                        assert_eq!(
                            icon.rgba.len(),
                            usize::from(icon.width) * usize::from(icon.height) * 4
                        );
                        assert!(
                            icon.rgba.iter().any(|&b| b != 0),
                            "worker {worker_idx} pass {pass} expected non-empty icon pixels for {path}"
                        );
                    }
                }
            }));
        }

        for handle in handles {
            handle
                .join()
                .expect("concurrent icon probe worker panicked");
        }
    });
}

#[test]
fn extract_icon_ex_fallback_returns_rgba_for_local_exe_and_none_for_missing() {
    for path in [
        r"C:\Windows\explorer.exe",
        r"C:\Windows\System32\notepad.exe",
    ] {
        let wide = to_wide_null(path);
        for small in [true, false] {
            let (w, h, rgba) = fetch_extract_icon_ex(&wide, small).unwrap_or_else(|| {
                panic!("ExtractIconExW fallback should extract icon for {path} (small={small})")
            });
            assert!(w > 0 && h > 0);
            assert_eq!(rgba.len(), w * h * 4);
            assert!(
                rgba.iter().any(|&b| b != 0),
                "expected non-empty RGBA pixels for {path} (small={small})"
            );
        }
    }

    let missing = to_wide_null(r"C:\Windows\System32\__loom_missing_icon_target_103__.exe");
    assert!(fetch_extract_icon_ex(&missing, true).is_none());
    assert!(fetch_extract_icon_ex(&missing, false).is_none());
}

#[test]
fn kernel_process_classification_and_localization_match_windows_conventions() {
    assert_eq!(
        classify_kernel_process(0, None),
        Some(KernelProcessKind::SystemIdle)
    );
    assert_eq!(
        classify_kernel_process(4, None),
        Some(KernelProcessKind::System)
    );
    assert_eq!(
        classify_kernel_process(256, Some("Memory Compression")),
        Some(KernelProcessKind::MemoryCompression)
    );
    assert_eq!(
        classify_kernel_process(256, Some("MemCompression")),
        Some(KernelProcessKind::MemoryCompression)
    );
    assert_eq!(
        classify_kernel_process(128, Some("Registry")),
        Some(KernelProcessKind::OtherKernel)
    );
    assert_eq!(classify_kernel_process(1234, Some("notepad.exe")), None);

    // Simplified Chinese (zh-CN = 0x0804, zh-SG = 0x1004)
    assert_eq!(
        localized_kernel_process_name_for_lang(KernelProcessKind::SystemIdle, 0x0804),
        Some("系统空闲进程")
    );
    assert_eq!(
        localized_kernel_process_name_for_lang(KernelProcessKind::MemoryCompression, 0x0804),
        Some("内存压缩")
    );
    assert_eq!(
        localized_kernel_process_name_for_lang(KernelProcessKind::System, 0x0804),
        None
    );

    // Traditional Chinese (zh-TW = 0x0404, zh-HK = 0x0C04)
    assert_eq!(
        localized_kernel_process_name_for_lang(KernelProcessKind::SystemIdle, 0x0404),
        Some("系統閒置處理程序")
    );
    assert_eq!(
        localized_kernel_process_name_for_lang(KernelProcessKind::MemoryCompression, 0x0C04),
        Some("記憶體壓縮")
    );

    // English / non-Chinese (en-US = 0x0409)
    assert_eq!(
        localized_kernel_process_name_for_lang(KernelProcessKind::SystemIdle, 0x0409),
        Some("System Idle Process")
    );
    assert_eq!(
        localized_kernel_process_name_for_lang(KernelProcessKind::MemoryCompression, 0x0409),
        Some("Memory Compression")
    );
}

#[test]
fn slow_prober_supplies_generic_icon_and_localized_asset_for_kernel_processes() {
    let prober = WindowsSlowProber::new();

    let idle_meta = prober
        .probe_process(ProcessKey::new(0, 0))
        .expect("PID 0 System Idle Process should resolve synthetic kernel metadata");
    assert_eq!(idle_meta.user_name.as_deref(), Some("SYSTEM"));
    assert!(idle_meta.exe_path.is_none());
    let idle_asset = idle_meta
        .asset
        .as_ref()
        .expect("PID 0 should carry a synthetic ExeStaticAsset");
    assert!(
        idle_asset
            .file_description
            .as_deref()
            .is_some_and(|d| !d.is_empty()),
        "PID 0 should expose a localized display name"
    );
    let idle_icon = idle_asset
        .icon
        .as_ref()
        .expect("PID 0 should carry the cached Windows generic .exe icon");
    assert!(idle_icon.width > 0 && idle_icon.height > 0);
    assert!(idle_icon.rgba.iter().any(|&b| b != 0));

    let mut sampler = crate::WindowsFastSampler::new();
    let mut scratch = loom_pal_api::ProcessSampleScratch::<()>::default();
    loom_pal_api::FastSystemSampler::sample_processes(&mut sampler, &mut scratch)
        .expect("sample_processes should enumerate PID 4 System");
    let sys_key = scratch
        .samples
        .iter()
        .find(|s| s.key.pid == 4)
        .map(|s| s.key)
        .unwrap_or_else(|| ProcessKey::new(4, 0));

    let sys_meta = prober
        .probe_process(sys_key)
        .expect("PID 4 System should resolve synthetic kernel metadata");
    assert!(sys_meta.exe_path.is_none());
    let sys_asset = sys_meta
        .asset
        .as_ref()
        .expect("PID 4 System should carry a synthetic ExeStaticAsset");
    assert!(sys_asset.file_description.is_none());
    assert!(sys_asset.icon.is_some());
}

#[test]
fn private_extract_icons_extracts_local_exe_at_target_dim_and_none_for_missing() {
    use super::icon::{fetch_private_extract_icon, is_pe_icon_container};

    assert!(is_pe_icon_container(r"C:\Windows\explorer.exe"));
    assert!(is_pe_icon_container(r"C:\Windows\System32\shell32.DLL"));
    assert!(!is_pe_icon_container(r"C:\Users\Test\Desktop\App.lnk"));
    assert!(!is_pe_icon_container(".exe"));

    let dim = target_icon_dim();
    for path in [
        r"C:\Windows\explorer.exe",
        r"C:\Windows\System32\notepad.exe",
    ] {
        let wide = to_wide_null(path);
        let (w, h, rgba) = fetch_private_extract_icon(&wide, dim).unwrap_or_else(|| {
            panic!("PrivateExtractIconsW should extract icon for {path} at dim={dim}")
        });
        assert_eq!(w, usize::from(dim));
        assert_eq!(h, usize::from(dim));
        assert_eq!(rgba.len(), w * h * 4);
        assert!(
            rgba.iter().any(|&b| b != 0),
            "expected non-empty RGBA pixels for {path}"
        );
    }

    let missing = to_wide_null(r"C:\Windows\System32\__loom_missing_private_icon__.exe");
    assert!(fetch_private_extract_icon(&missing, dim).is_none());
}

#[test]
fn asset_disk_cache_round_trips_validates_stamp_dpi_corruption_and_lru() {
    use super::asset_cache::{AssetDiskCache, FileStamp, MAX_DISK_CACHE_ENTRIES};
    use loom_types::{ExeIconRgba, ExeStaticAsset};

    let tmp_dir =
        std::env::temp_dir().join(format!("loom-asset-cache-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let cache_path = tmp_dir.join("exe_assets_v1.bin");

    let icon_dim = 20u16;
    let mk_asset = |path: &str, seed: u8| ExeStaticAsset {
        normalized_path: std::sync::Arc::from(path),
        publisher: Some(std::sync::Arc::from("Loom Test Publisher")),
        file_description: Some(std::sync::Arc::from("Loom Test App")),
        icon: Some(ExeIconRgba {
            width: icon_dim,
            height: icon_dim,
            rgba: std::sync::Arc::from(vec![
                seed;
                usize::from(icon_dim) * usize::from(icon_dim) * 4
            ]),
        }),
        is_network_path: false,
        signature_status: SignatureStatus::Verified,
        signer_name: Some(std::sync::Arc::from("Loom Test Signer")),
    };

    let stamp_a = FileStamp {
        file_size: 42_000,
        mtime_secs: 1_700_000_000,
        mtime_nanos: 123_456_789,
    };
    let stamp_a_changed = FileStamp {
        file_size: 42_001,
        ..stamp_a
    };

    // 1. Insert and persist on drop.
    {
        let cache = AssetDiskCache::open_at(Some(cache_path.clone()), icon_dim);
        cache.insert(
            r"C:\Apps\Demo.exe",
            stamp_a,
            &mk_asset(r"C:\Apps\Demo.exe", 0xAB),
        );
        assert_eq!(cache.len(), 1);
    }
    assert!(
        cache_path.exists(),
        "cache file should be persisted on drop"
    );

    // 2. Reopen at matching DPI: case-insensitive hit for matching stamp, miss for changed stamp.
    {
        let reopened = AssetDiskCache::open_at(Some(cache_path.clone()), icon_dim);
        let hit = reopened
            .lookup(r"c:/apps/demo.exe", stamp_a)
            .expect("persisted asset should hit after reopen");
        assert_eq!(hit.publisher.as_deref(), Some("Loom Test Publisher"));
        assert_eq!(hit.file_description.as_deref(), Some("Loom Test App"));
        assert_eq!(hit.icon.as_ref().map(|i| i.width), Some(icon_dim));
        assert_eq!(hit.signature_status, SignatureStatus::Verified);
        assert_eq!(hit.signer_name.as_deref(), Some("Loom Test Signer"));
        assert_eq!(
            reopened.lookup_signature(r"C:\Apps\Demo.exe", stamp_a),
            Some((
                SignatureStatus::Verified,
                Some(std::sync::Arc::from("Loom Test Signer"))
            ))
        );
        assert!(
            reopened
                .lookup(r"C:\Apps\Demo.exe", stamp_a_changed)
                .is_none()
        );
    }

    // 3. Reopen at a different DPI: stale-DPI cache is cleanly discarded.
    {
        let wrong_dpi = AssetDiskCache::open_at(Some(cache_path.clone()), 24);
        assert_eq!(wrong_dpi.len(), 0);
    }

    // 4. Corrupted cache file recovers cleanly without panicking.
    std::fs::write(&cache_path, b"not-valid-zlib-data").expect("write corrupted cache");
    {
        let recovered = AssetDiskCache::open_at(Some(cache_path.clone()), icon_dim);
        assert_eq!(recovered.len(), 0);
    }

    // 5. LRU cap enforcement.
    {
        let bounded = AssetDiskCache::open_at(None, icon_dim);
        for i in 0..(MAX_DISK_CACHE_ENTRIES + 10) {
            let p = format!(r"C:\Apps\App{i}.exe");
            bounded.insert(&p, stamp_a, &mk_asset(&p, (i % 251) as u8 + 1));
        }
        assert_eq!(bounded.len(), MAX_DISK_CACHE_ENTRIES);
        // Oldest entries were evicted; newest entries remain.
        assert!(bounded.lookup(r"C:\Apps\App0.exe", stamp_a).is_none());
        let newest = format!(r"C:\Apps\App{}.exe", MAX_DISK_CACHE_ENTRIES + 9);
        assert!(bounded.lookup(&newest, stamp_a).is_some());
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn ps_protection_byte_decodes_ppl_and_pp_signers() {
    use loom_types::{ProcessProtectionLevel, ProcessProtectionSigner};

    assert_eq!(
        ProcessProtectionLevel::from_ps_protection_byte(0x00),
        ProcessProtectionLevel::None
    );
    // Antimalware PPL: type=1 (bits 0..3), signer=3 (bits 4..8) => 0x31
    assert_eq!(
        ProcessProtectionLevel::from_ps_protection_byte(0x31),
        ProcessProtectionLevel::ProtectedLight(ProcessProtectionSigner::Antimalware)
    );
    // WinTcb PPL: type=1, signer=6 => 0x61
    assert_eq!(
        ProcessProtectionLevel::from_ps_protection_byte(0x61),
        ProcessProtectionLevel::ProtectedLight(ProcessProtectionSigner::WinTcb)
    );
    // Full Protected Windows: type=2, signer=5 => 0x52
    assert_eq!(
        ProcessProtectionLevel::from_ps_protection_byte(0x52),
        ProcessProtectionLevel::Protected(ProcessProtectionSigner::Windows)
    );
}

#[test]
fn integrity_rid_mapping_covers_all_mandatory_levels() {
    use super::process_meta::map_integrity_rid;
    use loom_types::IntegrityLevel;

    assert_eq!(map_integrity_rid(0x0000), IntegrityLevel::Untrusted);
    assert_eq!(map_integrity_rid(0x1000), IntegrityLevel::Low);
    assert_eq!(map_integrity_rid(0x2000), IntegrityLevel::Medium);
    assert_eq!(map_integrity_rid(0x2100), IntegrityLevel::MediumPlus);
    assert_eq!(map_integrity_rid(0x3000), IntegrityLevel::High);
    assert_eq!(map_integrity_rid(0x4000), IntegrityLevel::System);
    assert_eq!(map_integrity_rid(0x5000), IntegrityLevel::Protected);
}

#[test]
fn wintrust_status_mapping_and_catalog_tag_formatting() {
    use super::signature::{format_catalog_member_tag, map_wintrust_status};
    use windows_sys::Win32::Foundation::{
        CERT_E_EXPIRED, CERT_E_REVOKED, TRUST_E_BAD_DIGEST, TRUST_E_EXPLICIT_DISTRUST,
        TRUST_E_NOSIGNATURE, TRUST_E_PROVIDER_UNKNOWN, TRUST_E_SUBJECT_FORM_UNKNOWN,
        TRUST_E_SUBJECT_NOT_TRUSTED,
    };

    assert_eq!(map_wintrust_status(0), SignatureStatus::Verified);
    assert_eq!(
        map_wintrust_status(TRUST_E_NOSIGNATURE),
        SignatureStatus::Unsigned
    );
    assert_eq!(
        map_wintrust_status(TRUST_E_SUBJECT_FORM_UNKNOWN),
        SignatureStatus::Unsigned
    );
    assert_eq!(
        map_wintrust_status(TRUST_E_PROVIDER_UNKNOWN),
        SignatureStatus::Unsigned
    );
    assert_eq!(
        map_wintrust_status(TRUST_E_EXPLICIT_DISTRUST),
        SignatureStatus::Distrusted
    );
    assert_eq!(
        map_wintrust_status(CERT_E_REVOKED),
        SignatureStatus::Distrusted
    );
    assert_eq!(
        map_wintrust_status(TRUST_E_SUBJECT_NOT_TRUSTED),
        SignatureStatus::Distrusted
    );
    assert_eq!(
        map_wintrust_status(TRUST_E_BAD_DIGEST),
        SignatureStatus::Invalid
    );
    assert_eq!(
        map_wintrust_status(CERT_E_EXPIRED),
        SignatureStatus::Invalid
    );
    assert_eq!(
        format_catalog_member_tag(&[0x0A, 0xBC, 0x00, 0xFF]),
        "0ABC00FF"
    );
}

#[test]
fn thread_cpu_permille_computes_delta_and_clamps() {
    use super::inspector::compute_thread_cpu_permille;

    // First sample (no previous CPU) -> 0
    assert_eq!(compute_thread_cpu_permille(None, 5_000, 10_000, 4), 0);
    // 1 core fully saturated on 4-core machine -> 250 permille (25.0%)
    assert_eq!(
        compute_thread_cpu_permille(Some(1_000), 11_000, 10_000, 4),
        250
    );
    // Zero wall delta -> 0
    assert_eq!(compute_thread_cpu_permille(Some(0), 5_000, 0, 4), 0);
    // Overshoot clamped to 1000
    assert_eq!(
        compute_thread_cpu_permille(Some(0), 50_000, 10_000, 1),
        1_000
    );
}

#[test]
fn compute_file_sha256_rejects_unc_and_hashes_local_file() {
    let prober = WindowsSlowProber::with_asset_cache_path(CircuitBreaker::default(), None);

    assert!(matches!(
        prober.compute_file_sha256(r"\\server\share\app.exe"),
        Err(PalError::Unsupported(_))
    ));
    assert!(matches!(
        prober.compute_file_sha256("   "),
        Err(PalError::InvalidArgument(_))
    ));

    let tmp_file =
        std::env::temp_dir().join(format!("loom-sha256-test-{}.bin", std::process::id()));
    std::fs::write(&tmp_file, b"abc").expect("write temp file");
    let digest = prober
        .compute_file_sha256(tmp_file.to_str().expect("utf8 path"))
        .expect("compute local sha256");
    let _ = std::fs::remove_file(&tmp_file);
    assert_eq!(
        digest,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn self_process_inspector_queries_and_no_handle_path_succeed() {
    use crate::handle::filetime_to_u64;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `GetCurrentProcess` returns the current process pseudo-handle.
    assert_ne!(
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut create,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        },
        0
    );
    let self_key = ProcessKey::new(std::process::id(), filetime_to_u64(create));

    let prober = WindowsSlowProber::with_asset_cache_path(CircuitBreaker::default(), None);

    // No-handle SystemProcessIdInformation path recovery works on current process.
    let no_handle_path = query_process_image_path_no_handle(self_key.pid, &prober.nt_drive_map)
        .expect("SystemProcessIdInformation should resolve current process path");
    assert!(
        no_handle_path.to_ascii_lowercase().ends_with(".exe"),
        "unexpected resolved path: {no_handle_path}"
    );

    // Process security probe returns valid integrity + priorities.
    let sec = prober
        .probe_process_security(self_key)
        .expect("probe_process_security on self");
    assert_ne!(sec.integrity_level, loom_types::IntegrityLevel::Unknown);
    assert!(sec.is_elevated.is_some());

    // Thread listing finds at least the current thread.
    let threads = prober
        .list_process_threads(self_key)
        .expect("list_process_threads on self");
    assert!(!threads.is_empty());

    // PEB-free NtQueryVirtualMemory module walk finds ntdll.dll and kernel32.dll.
    let modules = prober
        .list_process_modules(self_key)
        .expect("list_process_modules on self");
    assert!(
        modules
            .iter()
            .any(|m| m.name.eq_ignore_ascii_case("ntdll.dll")),
        "expected ntdll.dll in virtual-memory module walk"
    );
}

#[test]
fn offline_authenticode_verifies_inbox_windows_binary() {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let kernel32 = format!(r"{windir}\System32\kernel32.dll");
    let (status, signer) = verify_file_signature_offline(&kernel32);
    assert_eq!(
        status,
        SignatureStatus::Verified,
        "expected kernel32.dll to verify offline via embedded or catalog signature"
    );
    assert!(
        signer.as_deref().is_some_and(|s| !s.is_empty()),
        "expected non-empty signer CN for kernel32.dll"
    );
}
