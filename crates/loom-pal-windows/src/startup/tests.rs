use std::sync::Arc;

use loom_pal_api::{PalError, StartupManager};
use loom_types::{StartupEntry, StartupImpact};
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_BINARY, REG_DWORD, REG_SZ};

use super::folder::{validate_startup_folder_filename, verify_startup_folder_file_exists};
use super::registry::{
    APPROVED_FOLDER_SUBKEY, APPROVED_RUN_SUBKEY, decode_startup_approved_bytes,
    encode_startup_approved_bytes, encode_startup_approved_bytes_for_existing,
    extract_executable_path_with_env, pick_win32_run_display_name, read_approved_map,
    validate_registry_value_name, validate_uwp_segment, verify_startup_approved_readback,
    verify_uwp_state_readback,
};
use super::uwp::{ParsedStartupTask, parse_appx_manifest, score_uwp_logo_qualifiers};
use super::{
    FileStartupMeta, StartupIdTarget, StartupSource, WindowsStartupManager, merge_source_results,
    parse_startup_id,
};

#[test]
fn startup_approved_binary_decode_and_encode_round_trip() {
    assert_eq!(decode_startup_approved_bytes(&[]), None);
    assert_eq!(
        decode_startup_approved_bytes(&[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        Some(true)
    );
    assert_eq!(
        decode_startup_approved_bytes(&[0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        Some(true)
    );
    assert_eq!(
        decode_startup_approved_bytes(&[0x03, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]),
        Some(false)
    );
    assert_eq!(
        decode_startup_approved_bytes(&[0x07, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]),
        Some(false)
    );

    let enabled_bytes = encode_startup_approved_bytes(true, 0x1122_3344_5566_7788);
    assert_eq!(enabled_bytes[0], 0x02);
    assert_eq!(&enabled_bytes[4..12], &[0u8; 8]);
    assert_eq!(decode_startup_approved_bytes(&enabled_bytes), Some(true));

    let ft = 133_700_000_000_000_000u64;
    let disabled_bytes = encode_startup_approved_bytes(false, ft);
    assert_eq!(disabled_bytes[0], 0x03);
    assert_eq!(
        u64::from_le_bytes(disabled_bytes[4..12].try_into().unwrap()),
        ft
    );
    assert_eq!(decode_startup_approved_bytes(&disabled_bytes), Some(false));
}

#[test]
fn extract_executable_path_handles_quotes_spaces_and_env_vars() {
    let env = |var: &str| match var {
        "ProgramFiles" => Some(r"C:\Program Files".to_owned()),
        "LOCALAPPDATA" => Some(r"C:\Users\Alice\AppData\Local".to_owned()),
        _ => None,
    };

    assert_eq!(
        extract_executable_path_with_env(
            r#""C:\Program Files\My App\launcher.exe" --silent -bg"#,
            env
        )
        .as_deref(),
        Some(r"C:\Program Files\My App\launcher.exe")
    );
    assert_eq!(
        extract_executable_path_with_env(r"C:\Program Files\Vendor Suite\agent.exe /autorun", env)
            .as_deref(),
        Some(r"C:\Program Files\Vendor Suite\agent.exe")
    );
    assert_eq!(
        extract_executable_path_with_env(r#""%ProgramFiles%\Foo\bar.exe" -m"#, env).as_deref(),
        Some(r"C:\Program Files\Foo\bar.exe")
    );
    assert_eq!(
        extract_executable_path_with_env(r"%LOCALAPPDATA%\Loom\loom.exe --tray", env).as_deref(),
        Some(r"C:\Users\Alice\AppData\Local\Loom\loom.exe")
    );
    assert_eq!(
        extract_executable_path_with_env("notepad.exe notes.txt", env).as_deref(),
        Some("notepad.exe")
    );
    assert_eq!(extract_executable_path_with_env("   ", env), None);
}

#[test]
fn parse_startup_id_validates_all_sources_and_rejects_malformed() {
    assert_eq!(
        parse_startup_id("hkcu-run:OneDrive"),
        Some(StartupIdTarget::HkcuRun("OneDrive"))
    );
    assert_eq!(
        parse_startup_id("hklm-run:SecurityHealth"),
        Some(StartupIdTarget::HklmRun("SecurityHealth"))
    );
    assert_eq!(
        parse_startup_id("hklm-run32:LegacyTool"),
        Some(StartupIdTarget::HklmRun32("LegacyTool"))
    );
    assert_eq!(
        parse_startup_id("user-folder:MyApp.lnk"),
        Some(StartupIdTarget::UserFolder("MyApp.lnk"))
    );
    assert_eq!(
        parse_startup_id("common-folder:Shared.lnk"),
        Some(StartupIdTarget::CommonFolder("Shared.lnk"))
    );
    assert_eq!(
        parse_startup_id("uwp:Microsoft.Todos_8wekyb3d8bbwe|TodoStartupTask"),
        Some(StartupIdTarget::Uwp {
            package: "Microsoft.Todos_8wekyb3d8bbwe",
            task: "TodoStartupTask",
        })
    );

    assert_eq!(parse_startup_id(""), None);
    assert_eq!(parse_startup_id("hkcu-run:"), None);
    assert_eq!(parse_startup_id("unknown:foo"), None);
    assert_eq!(parse_startup_id("uwp:missing_pipe"), None);
    assert_eq!(parse_startup_id("uwp:|task"), None);
    assert_eq!(parse_startup_id("uwp:pkg|"), None);
}

#[test]
fn parse_appx_manifest_extracts_properties_visual_elements_and_startup_tasks() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
         xmlns:desktop="http://schemas.microsoft.com/appx/manifest/desktop/windows10">
  <!-- <desktop:StartupTask TaskId="IgnoredComment" DisplayName="Nope" /> -->
  <Properties>
    <DisplayName>Watt Toolkit &amp; Tools</DisplayName>
    <PublisherDisplayName>软妹币玩家</PublisherDisplayName>
    <Logo>images\StoreLogo.png</Logo>
  </Properties>
  <Applications>
    <Application Id="App" Executable="bin\Steam++.exe">
      <uap:VisualElements DisplayName="ms-resource:AppName" Square44x44Logo="images\Square44x44Logo.png" />
      <Extensions>
        <desktop:Extension Category="windows.startupTask" Executable="bin\BootHelper.exe">
          <desktop:StartupTask TaskId="BootAutoStartTask" Enabled="true" DisplayName="Steam++ System Boot Run" />
        </desktop:Extension>
      </Extensions>
    </Application>
  </Applications>
</Package>"#;

    let parsed = parse_appx_manifest(xml);
    assert_eq!(
        parsed.package_display_name.as_deref(),
        Some("Watt Toolkit & Tools")
    );
    assert_eq!(parsed.publisher_display_name.as_deref(), Some("软妹币玩家"));
    assert_eq!(parsed.store_logo.as_deref(), Some(r"images\StoreLogo.png"));
    assert_eq!(
        parsed.app_display_name.as_deref(),
        Some("ms-resource:AppName")
    );
    assert_eq!(
        parsed.square44_logo.as_deref(),
        Some(r"images\Square44x44Logo.png")
    );
    assert_eq!(
        parsed.default_executable.as_deref(),
        Some(r"bin\Steam++.exe")
    );
    assert_eq!(
        parsed.startup_tasks,
        vec![ParsedStartupTask {
            task_id: "BootAutoStartTask".to_owned(),
            display_name: Some("Steam++ System Boot Run".to_owned()),
            executable: Some(r"bin\BootHelper.exe".to_owned()),
        }]
    );
}

#[test]
fn win32_run_display_name_prefers_file_description_then_product_then_filename() {
    let with_desc = FileStartupMeta {
        publisher: Some(Arc::from("Google LLC")),
        file_description: Some(Arc::from("Google Chrome")),
        product_name: Some(Arc::from("Google Chrome")),
        icon: None,
    };
    assert_eq!(
        pick_win32_run_display_name(
            "GoogleChromeAutoLaunch_332B101ED56858E",
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            Some(&with_desc),
        ),
        "Google Chrome"
    );

    let only_product = FileStartupMeta {
        publisher: Some(Arc::from("Skutta Software GmbH")),
        file_description: None,
        product_name: Some(Arc::from("Wallpaper Engine")),
        icon: None,
    };
    assert_eq!(
        pick_win32_run_display_name(
            "WallpaperEngine",
            Some(r"F:\SteamLibrary\wallpaper32.exe"),
            Some(&only_product),
        ),
        "Wallpaper Engine"
    );

    let empty_meta = FileStartupMeta::default();
    assert_eq!(
        pick_win32_run_display_name("RawKeyName", Some(r"C:\Apps\widget.exe"), Some(&empty_meta),),
        "widget.exe"
    );

    assert_eq!(
        pick_win32_run_display_name("OrphanKey", None, None),
        "OrphanKey"
    );
}

#[test]
fn uwp_logo_qualifier_scoring_prefers_exact_unplated_icons_over_contrast_and_upscale() {
    let exact_16 = score_uwp_logo_qualifiers("targetsize-16_altform-unplated", 16);
    let larger_24 = score_uwp_logo_qualifiers("targetsize-24_altform-unplated", 16);
    let scale_100 = score_uwp_logo_qualifiers("scale-100", 16);
    let exact = score_uwp_logo_qualifiers("", 16);
    let contrast = score_uwp_logo_qualifiers("targetsize-16_contrast-black", 16);
    assert!(exact_16 > larger_24);
    assert!(larger_24 > scale_100);
    assert!(scale_100 > exact);
    assert!(exact > contrast);

    // At 150% DPI (target_dim = 24), exact 24 beats 16 (which would require upscaling).
    let hidpi_24 = score_uwp_logo_qualifiers("targetsize-24_altform-unplated", 24);
    let hidpi_16 = score_uwp_logo_qualifiers("targetsize-16_altform-unplated", 24);
    assert!(hidpi_24 > hidpi_16);
}

#[test]
fn startup_approved_preserves_23_and_67_flag_families_and_verifies_readback() {
    let ft = 133_700_000_000_000_000u64;

    // Default / 2-3 family when no prior value or 0x02/0x03 exists.
    let new_enabled = encode_startup_approved_bytes_for_existing(true, ft, None);
    assert_eq!(new_enabled[0], 0x02);
    assert_eq!(&new_enabled[4..12], &[0u8; 8]);
    assert!(verify_startup_approved_readback(REG_BINARY, &new_enabled, 0x02, true).is_ok());

    let new_disabled = encode_startup_approved_bytes_for_existing(false, ft, Some(&new_enabled));
    assert_eq!(new_disabled[0], 0x03);
    assert_eq!(
        u64::from_le_bytes(new_disabled[4..12].try_into().unwrap()),
        ft
    );
    assert!(verify_startup_approved_readback(REG_BINARY, &new_disabled, 0x03, false).is_ok());

    // 6-7 family is preserved across disable -> enable -> disable transitions.
    let existing_6 = [0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let disabled_7 = encode_startup_approved_bytes_for_existing(false, ft, Some(&existing_6));
    assert_eq!(disabled_7[0], 0x07);
    assert_eq!(
        u64::from_le_bytes(disabled_7[4..12].try_into().unwrap()),
        ft
    );
    assert_eq!(decode_startup_approved_bytes(&disabled_7), Some(false));
    assert!(verify_startup_approved_readback(REG_BINARY, &disabled_7, 0x07, false).is_ok());

    let reenabled_6 = encode_startup_approved_bytes_for_existing(true, ft, Some(&disabled_7));
    assert_eq!(reenabled_6[0], 0x06);
    assert_eq!(&reenabled_6[4..12], &[0u8; 8]);
    assert_eq!(decode_startup_approved_bytes(&reenabled_6), Some(true));
    assert!(verify_startup_approved_readback(REG_BINARY, &reenabled_6, 0x06, true).is_ok());

    // Readback accepts >12-byte payloads with matching flag and state.
    let mut extended = [0u8; 16];
    extended[0] = 0x06;
    assert!(verify_startup_approved_readback(REG_BINARY, &extended, 0x06, true).is_ok());

    // Readback rejects wrong registry type, short payloads, wrong flag, or mismatched state.
    assert!(matches!(
        verify_startup_approved_readback(REG_DWORD, &new_enabled, 0x02, true),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_startup_approved_readback(REG_SZ, &new_enabled, 0x02, true),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_startup_approved_readback(REG_BINARY, &new_enabled[..11], 0x02, true),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_startup_approved_readback(REG_BINARY, &[], 0x02, true),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_startup_approved_readback(REG_BINARY, &new_enabled, 0x06, true),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_startup_approved_readback(REG_BINARY, &new_enabled, 0x02, false),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_startup_approved_readback(REG_BINARY, &disabled_7, 0x03, false),
        Err(PalError::OsError { .. })
    ));

    // UWP State DWORD readback helper.
    assert!(verify_uwp_state_readback(REG_DWORD, 4, 2, 2).is_ok());
    assert!(verify_uwp_state_readback(REG_DWORD, 4, 1, 1).is_ok());
    assert!(matches!(
        verify_uwp_state_readback(REG_DWORD, 4, 1, 2),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_uwp_state_readback(REG_BINARY, 4, 2, 2),
        Err(PalError::OsError { .. })
    ));
    assert!(matches!(
        verify_uwp_state_readback(REG_DWORD, 2, 2, 2),
        Err(PalError::OsError { .. })
    ));
}

#[test]
fn startup_target_name_validators_reject_traversal_separators_and_nul() {
    // Registry Run value names.
    assert!(validate_registry_value_name("OneDrive").is_ok());
    assert!(validate_registry_value_name("My App (x64)").is_ok());
    assert!(matches!(
        validate_registry_value_name(""),
        Err(PalError::InvalidArgument(_))
    ));
    assert!(matches!(
        validate_registry_value_name("bad\0name"),
        Err(PalError::InvalidArgument(_))
    ));

    // Startup folder single filenames.
    assert!(validate_startup_folder_filename("MyApp.lnk").is_ok());
    assert!(validate_startup_folder_filename("agent.v2.exe").is_ok());
    for bad in [
        "",
        ".",
        "..",
        "../evil",
        r"..\evil",
        r"a\b",
        "a/b",
        "C:foo",
        "foo:bar",
        "bad\0file.lnk",
    ] {
        assert!(
            matches!(
                validate_startup_folder_filename(bad),
                Err(PalError::InvalidArgument(_))
            ),
            "expected startup folder filename {bad:?} to be rejected"
        );
    }

    // UWP package and task segments.
    assert!(validate_uwp_segment("Microsoft.Todos_8wekyb3d8bbwe", "package").is_ok());
    assert!(validate_uwp_segment("TodoStartupTask", "task").is_ok());
    for bad in [
        "",
        "..",
        "../escape",
        r"a\b",
        "a/b",
        "pkg..name",
        "bad\0seg",
    ] {
        assert!(
            matches!(
                validate_uwp_segment(bad, "package"),
                Err(PalError::InvalidArgument(_))
            ),
            "expected UWP segment {bad:?} to be rejected"
        );
    }
}

fn mock_entry(id: &str, name: &str) -> StartupEntry {
    StartupEntry {
        id: Arc::from(id),
        name: Arc::from(name),
        publisher: None,
        command: None,
        file_path: None,
        icon: None,
        enabled: true,
        impact: StartupImpact::NotMeasured,
    }
}

#[test]
fn per_source_failure_isolation_retains_last_known_good_and_clears_normal_empty() {
    let mut cache: [Vec<StartupEntry>; StartupSource::COUNT] = Default::default();

    // Tick 1: all 6 sources succeed.
    let merged_1 = merge_source_results(
        &mut cache,
        [
            (
                StartupSource::HkcuRun,
                Ok(vec![mock_entry("hkcu-run:OneDrive", "OneDrive")]),
            ),
            (
                StartupSource::HklmRun,
                Ok(vec![mock_entry("hklm-run:Audio", "Audio Helper")]),
            ),
            (StartupSource::HklmRun32, Ok(Vec::new())),
            (
                StartupSource::UserFolder,
                Ok(vec![mock_entry("user-folder:Tool.lnk", "Tool")]),
            ),
            (StartupSource::CommonFolder, Ok(Vec::new())),
            (
                StartupSource::Uwp,
                Ok(vec![mock_entry("uwp:Pkg|Task", "Zeta App")]),
            ),
        ],
    )
    .expect("initial healthy tick must succeed");
    let ids_1: Vec<&str> = merged_1.iter().map(|e| e.id.as_ref()).collect();
    assert_eq!(
        ids_1,
        vec![
            "hklm-run:Audio",
            "hkcu-run:OneDrive",
            "user-folder:Tool.lnk",
            "uwp:Pkg|Task",
        ]
    );

    // Tick 2: HklmRun fails while UserFolder becomes normally empty and HkcuRun updates.
    // Failing source retains prior rows; normally empty source clears prior rows.
    let merged_2 = merge_source_results(
        &mut cache,
        [
            (
                StartupSource::HkcuRun,
                Ok(vec![mock_entry("hkcu-run:Discord", "Discord")]),
            ),
            (StartupSource::HklmRun, Err(PalError::ElevationRequired)),
            (StartupSource::HklmRun32, Ok(Vec::new())),
            (StartupSource::UserFolder, Ok(Vec::new())),
            (StartupSource::CommonFolder, Ok(Vec::new())),
            (
                StartupSource::Uwp,
                Ok(vec![mock_entry("uwp:Pkg|Task", "Zeta App")]),
            ),
        ],
    )
    .expect("single failing source must be isolated");
    let ids_2: Vec<&str> = merged_2.iter().map(|e| e.id.as_ref()).collect();
    assert_eq!(
        ids_2,
        vec!["hklm-run:Audio", "hkcu-run:Discord", "uwp:Pkg|Task"]
    );

    // Tick 3: all 6 sources fail -> returns first error without wiping cached rows.
    let err = merge_source_results(
        &mut cache,
        [
            (StartupSource::HkcuRun, Err(PalError::ElevationRequired)),
            (
                StartupSource::HklmRun,
                Err(PalError::OsError {
                    code: 19,
                    message: "second".to_owned(),
                }),
            ),
            (
                StartupSource::HklmRun32,
                Err(PalError::OsError {
                    code: 20,
                    message: "third".to_owned(),
                }),
            ),
            (
                StartupSource::UserFolder,
                Err(PalError::OsError {
                    code: 21,
                    message: "fourth".to_owned(),
                }),
            ),
            (
                StartupSource::CommonFolder,
                Err(PalError::OsError {
                    code: 22,
                    message: "fifth".to_owned(),
                }),
            ),
            (
                StartupSource::Uwp,
                Err(PalError::OsError {
                    code: 23,
                    message: "sixth".to_owned(),
                }),
            ),
        ],
    )
    .expect_err("all sources failing must return first error");
    assert!(matches!(err, PalError::ElevationRequired));
    assert_eq!(cache[StartupSource::HklmRun.index()].len(), 1);
}

#[test]
fn pre_write_verification_rejects_missing_targets_and_writes_no_orphan_entries() {
    // 1. Real filesystem Startup folder target check using an isolated temporary directory.
    let temp_dir =
        std::env::temp_dir().join(format!("loom-issue95-startup-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(temp_dir.join("nested_dir")).expect("create temp test dir");
    std::fs::write(temp_dir.join("real_shortcut.lnk"), b"stub").expect("create test file");

    assert!(verify_startup_folder_file_exists(&temp_dir, "real_shortcut.lnk").is_ok());
    assert!(matches!(
        verify_startup_folder_file_exists(&temp_dir, "missing.lnk"),
        Err(PalError::OsError { code, .. }) if code == ERROR_FILE_NOT_FOUND as i32
    ));
    assert!(matches!(
        verify_startup_folder_file_exists(&temp_dir, "nested_dir"),
        Err(PalError::OsError { code, .. }) if code == ERROR_FILE_NOT_FOUND as i32
    ));
    assert!(matches!(
        verify_startup_folder_file_exists(&temp_dir, "../escape.lnk"),
        Err(PalError::InvalidArgument(_))
    ));
    let _ = std::fs::remove_dir_all(&temp_dir);

    // 2. End-to-end set_startup_enabled checks against real WindowsStartupManager.
    let mgr = WindowsStartupManager::new();

    // Missing HKCU Run target must return ERROR_FILE_NOT_FOUND and leave StartupApproved untouched.
    let missing_run = "__loom_issue95_nonexistent_run_target__";
    let run_err = mgr
        .set_startup_enabled(&format!("hkcu-run:{missing_run}"), false)
        .expect_err("missing HKCU Run target must be rejected");
    assert!(matches!(
        run_err,
        PalError::OsError { code, .. } if code == ERROR_FILE_NOT_FOUND as i32
    ));
    let approved_run = read_approved_map(HKEY_CURRENT_USER, APPROVED_RUN_SUBKEY, 0)
        .expect("read HKCU StartupApproved\\Run");
    assert!(
        !approved_run.contains_key(&missing_run.to_ascii_lowercase()),
        "missing HKCU Run target must not create an orphan StartupApproved entry"
    );

    // Missing user Startup folder target must return ERROR_FILE_NOT_FOUND and leave StartupApproved untouched.
    let missing_file = "__loom_issue95_nonexistent_folder_target__.lnk";
    let folder_err = mgr
        .set_startup_enabled(&format!("user-folder:{missing_file}"), false)
        .expect_err("missing Startup folder target must be rejected");
    assert!(matches!(
        folder_err,
        PalError::OsError { code, .. } if code == ERROR_FILE_NOT_FOUND as i32
    ));
    let approved_folder = read_approved_map(HKEY_CURRENT_USER, APPROVED_FOLDER_SUBKEY, 0)
        .expect("read HKCU StartupApproved\\StartupFolder");
    assert!(
        !approved_folder.contains_key(&missing_file.to_ascii_lowercase()),
        "missing Startup folder target must not create an orphan StartupApproved entry"
    );

    // Missing UWP StartupTask target must return ERROR_FILE_NOT_FOUND.
    let uwp_err = mgr
        .set_startup_enabled(
            "uwp:__Loom.Issue95.NonExistent_0000000000000|__NonExistentTask__",
            false,
        )
        .expect_err("missing UWP startup task must be rejected");
    assert!(matches!(
        uwp_err,
        PalError::OsError { code, .. } if code == ERROR_FILE_NOT_FOUND as i32
    ));

    // Traversal / NUL inputs must fail fast with PalError::InvalidArgument.
    for invalid_id in [
        "hkcu-run:bad\0val",
        "user-folder:../evil.lnk",
        r"common-folder:sub\item.lnk",
        "user-folder:C:evil.lnk",
        "uwp:../escape|Task",
        r"uwp:Pkg|bad\task",
    ] {
        assert!(
            matches!(
                mgr.set_startup_enabled(invalid_id, false),
                Err(PalError::InvalidArgument(_))
            ),
            "expected invalid startup id {invalid_id:?} to return InvalidArgument"
        );
    }
}
