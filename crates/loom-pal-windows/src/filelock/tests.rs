use std::fs::{self, OpenOptions};
use std::io::Write;
use std::mem::{offset_of, size_of};
use std::ptr;
use std::sync::Arc;

use loom_pal_api::PalError;
use loom_types::{FileLockHolder, ProcessKey};
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use crate::handle::filetime_to_u64;

use super::handle_scan::{
    ALWAYS_SKIP_ACCESS_MASKS, AccessMaskClass, HANG_PRONE_ACCESS_MASKS,
    SystemHandleInformationExHeader, SystemHandleTableEntryInfoEx, classify_access_mask,
    group_file_handle_candidates, is_blocking_pipe_access_mask, is_force_close_pid_allowed,
    parse_extended_handle_snapshot, scan_file_locks_via_handles,
};
use super::restart_manager::{RmProcessInfo, RmUniqueProcess};
use super::{
    find_file_locks, force_close_handle, is_windows_explorer_lock_holder, list_process_open_files,
    merge_lock_holders, normalize_final_path, path_matches_target,
};

fn current_process_key() -> ProcessKey {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle and out-params are stack-allocated.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut create,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    assert_ne!(ok, 0, "GetProcessTimes on current process must succeed");
    ProcessKey::new(std::process::id(), filetime_to_u64(create))
}

#[test]
fn abi_rm_process_info_and_extended_handle_layouts_match_windows_sdk() {
    assert_eq!(size_of::<RmUniqueProcess>(), 12);
    assert_eq!(size_of::<RmProcessInfo>(), 668);
    assert_eq!(offset_of!(RmProcessInfo, process), 0);
    assert_eq!(offset_of!(RmProcessInfo, str_app_name), 12);
    assert_eq!(offset_of!(RmProcessInfo, str_service_short_name), 524);
    assert_eq!(offset_of!(RmProcessInfo, application_type), 652);
    assert_eq!(offset_of!(RmProcessInfo, app_status), 656);
    assert_eq!(offset_of!(RmProcessInfo, ts_session_id), 660);
    assert_eq!(offset_of!(RmProcessInfo, b_restartable), 664);

    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(size_of::<SystemHandleInformationExHeader>(), 16);
        assert_eq!(size_of::<SystemHandleTableEntryInfoEx>(), 40);
        assert_eq!(
            offset_of!(SystemHandleTableEntryInfoEx, unique_process_id),
            8
        );
        assert_eq!(offset_of!(SystemHandleTableEntryInfoEx, handle_value), 16);
        assert_eq!(offset_of!(SystemHandleTableEntryInfoEx, granted_access), 24);
        assert_eq!(
            offset_of!(SystemHandleTableEntryInfoEx, object_type_index),
            30
        );
    }
}

#[test]
fn blocking_pipe_access_mask_tables_classify_known_masks() {
    for &mask in ALWAYS_SKIP_ACCESS_MASKS {
        assert_eq!(classify_access_mask(mask), AccessMaskClass::Skip);
        assert!(is_blocking_pipe_access_mask(mask));
    }
    for &mask in HANG_PRONE_ACCESS_MASKS {
        assert_eq!(classify_access_mask(mask), AccessMaskClass::HangProne);
        assert!(is_blocking_pipe_access_mask(mask));
    }

    // Specific System Informer hang-prone masks must all be covered.
    for mask in [
        0x0010_0000,
        0x0012_019F,
        0x001A_019F,
        0x0012_0189,
        0x0016_019F,
    ] {
        assert!(
            is_blocking_pipe_access_mask(mask),
            "mask 0x{mask:08X} must be flagged as blocking/hang-prone"
        );
    }

    // Standard read-only / attribute-only masks remain in the normal lane.
    assert_eq!(classify_access_mask(0x0012_0089), AccessMaskClass::Normal);
    assert!(!is_blocking_pipe_access_mask(0x0012_0089));
    assert_eq!(classify_access_mask(0x0000_0080), AccessMaskClass::Normal);
    assert!(!is_blocking_pipe_access_mask(0x0000_0080));
}

#[test]
fn group_candidates_and_snapshot_parser_filter_and_split_lanes() {
    let entries = [
        SystemHandleTableEntryInfoEx {
            object: ptr::null_mut(),
            unique_process_id: 0,
            handle_value: 0x10,
            granted_access: 0x0012_0089,
            creator_back_trace_index: 0,
            object_type_index: 37,
            handle_attributes: 0,
            reserved: 0,
        },
        SystemHandleTableEntryInfoEx {
            object: ptr::null_mut(),
            unique_process_id: 4,
            handle_value: 0x14,
            granted_access: 0x0012_0089,
            creator_back_trace_index: 0,
            object_type_index: 37,
            handle_attributes: 0,
            reserved: 0,
        },
        SystemHandleTableEntryInfoEx {
            object: ptr::null_mut(),
            unique_process_id: 500,
            handle_value: 0x20,
            granted_access: 0x0010_0000, // always skip
            creator_back_trace_index: 0,
            object_type_index: 37,
            handle_attributes: 0,
            reserved: 0,
        },
        SystemHandleTableEntryInfoEx {
            object: ptr::null_mut(),
            unique_process_id: 500,
            handle_value: 0x24,
            granted_access: 0x0012_0089, // normal
            creator_back_trace_index: 0,
            object_type_index: 37,
            handle_attributes: 0,
            reserved: 0,
        },
        SystemHandleTableEntryInfoEx {
            object: ptr::null_mut(),
            unique_process_id: 500,
            handle_value: 0x28,
            granted_access: 0x0012_019F, // deferred hang-prone
            creator_back_trace_index: 0,
            object_type_index: 37,
            handle_attributes: 0,
            reserved: 0,
        },
        SystemHandleTableEntryInfoEx {
            object: ptr::null_mut(),
            unique_process_id: 500,
            handle_value: 0x2C,
            granted_access: 0x0012_0089,
            creator_back_trace_index: 0,
            object_type_index: 99, // wrong object type
            handle_attributes: 0,
            reserved: 0,
        },
    ];

    let grouped = group_file_handle_candidates(&entries, 37, None, None);
    assert_eq!(grouped.len(), 1);
    let pid500 = grouped.get(&500).expect("pid 500 candidates");
    assert_eq!(pid500.normal, vec![0x24]);
    assert_eq!(pid500.hang_prone, vec![0x28]);

    // Synthetic buffer serialization + truncation clamp check.
    let header = SystemHandleInformationExHeader {
        number_of_handles: 999, // intentionally overstated to test bounds clamping
        reserved: 0,
    };
    let mut raw = vec![
        0u8;
        size_of::<SystemHandleInformationExHeader>()
            + 2 * size_of::<SystemHandleTableEntryInfoEx>()
    ];
    // SAFETY: `raw` is sized to hold the header plus two entries.
    unsafe {
        ptr::write_unaligned(
            raw.as_mut_ptr().cast::<SystemHandleInformationExHeader>(),
            header,
        );
        let base = raw
            .as_mut_ptr()
            .add(size_of::<SystemHandleInformationExHeader>())
            .cast::<SystemHandleTableEntryInfoEx>();
        ptr::write_unaligned(base, entries[3]);
        ptr::write_unaligned(base.add(1), entries[4]);
    }
    let parsed = parse_extended_handle_snapshot(&raw);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].handle_value, 0x24);
    assert_eq!(parsed[1].handle_value, 0x28);
    assert!(parse_extended_handle_snapshot(&raw[..4]).is_empty());
}

#[test]
fn force_close_handle_refuses_protected_pids_and_bad_handles() {
    let my_pid = std::process::id();
    assert!(!is_force_close_pid_allowed(0, my_pid));
    assert!(!is_force_close_pid_allowed(4, my_pid));
    assert!(!is_force_close_pid_allowed(my_pid, my_pid));
    assert!(is_force_close_pid_allowed(my_pid.wrapping_add(4), my_pid));

    assert!(matches!(
        force_close_handle(0, 0x10),
        Err(PalError::InvalidArgument(_))
    ));
    assert!(matches!(
        force_close_handle(4, 0x10),
        Err(PalError::InvalidArgument(_))
    ));
    assert!(matches!(
        force_close_handle(my_pid, 0x10),
        Err(PalError::InvalidArgument(_))
    ));
    assert!(matches!(
        force_close_handle(my_pid.wrapping_add(4), 0),
        Err(PalError::InvalidArgument(_))
    ));
    assert!(matches!(
        force_close_handle(my_pid.wrapping_add(4), 0x11),
        Err(PalError::InvalidArgument(_))
    ));
}

#[test]
fn path_normalization_matching_and_holder_merge_rules() {
    assert_eq!(
        normalize_final_path(r"\\?\C:\Temp\foo.txt"),
        r"C:\Temp\foo.txt"
    );
    assert_eq!(normalize_final_path(r"\\?\C:\Temp\"), r"C:\Temp");
    assert_eq!(normalize_final_path(r"\\?\C:\"), r"C:\");
    assert_eq!(
        normalize_final_path(r"\\?\UNC\server\share\dir\"),
        r"\\server\share\dir"
    );

    assert!(path_matches_target(
        r"C:\Temp\Foo.txt",
        r"c:\temp\foo.txt",
        false
    ));
    assert!(!path_matches_target(
        r"C:\Temp\Foo.txt.bak",
        r"C:\Temp\Foo.txt",
        false
    ));
    assert!(path_matches_target(r"C:\Temp\Dir", r"C:\Temp\Dir", true));
    assert!(path_matches_target(
        r"C:\Temp\Dir\sub\a.dat",
        r"C:\Temp\Dir",
        true
    ));
    assert!(!path_matches_target(
        r"C:\Temp\DirOther\a.dat",
        r"C:\Temp\Dir",
        true
    ));

    let mut primary = vec![FileLockHolder {
        pid: 100,
        app_name: Arc::from("RichApp"),
        service_name: Some(Arc::from("svc")),
        app_type: Arc::from("Service"),
        restartable: true,
        is_desktop_shell: false,
        handle_value: None,
        can_force_close: false,
    }];
    merge_lock_holders(
        &mut primary,
        vec![
            FileLockHolder {
                pid: 100,
                app_name: Arc::from("raw.exe"),
                service_name: None,
                app_type: Arc::from("Process"),
                restartable: false,
                is_desktop_shell: false,
                handle_value: Some(0x140),
                can_force_close: true,
            },
            FileLockHolder {
                pid: 200,
                app_name: Arc::from("cmd.exe"),
                service_name: None,
                app_type: Arc::from("Process"),
                restartable: false,
                is_desktop_shell: false,
                handle_value: Some(0x280),
                can_force_close: true,
            },
        ],
    );
    assert_eq!(primary.len(), 2);
    assert_eq!(primary[0].app_name.as_ref(), "RichApp");
    assert_eq!(primary[0].handle_value, Some(0x140));
    assert!(primary[0].can_force_close);
    assert_eq!(primary[1].pid, 200);
    assert_eq!(primary[1].handle_value, Some(0x280));

    assert!(is_windows_explorer_lock_holder("Explorer", "File Explorer"));
    assert!(is_windows_explorer_lock_holder("Process", "explorer.exe"));
    assert!(is_windows_explorer_lock_holder(
        "MainWindow",
        "Windows Explorer"
    ));
    assert!(!is_windows_explorer_lock_holder(
        "MainWindow",
        "notepad.exe"
    ));
}

#[test]
fn find_file_locks_and_list_open_files_detect_live_handles() {
    let dir = std::env::temp_dir().join(format!("loom-filelock-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");

    // Empty directory returns empty result without error.
    let empty = find_file_locks(&dir).expect("empty dir scan");
    assert!(empty.is_empty());

    // Missing path returns InvalidArgument.
    let missing = dir.join("does_not_exist.bin");
    assert!(matches!(
        find_file_locks(&missing),
        Err(PalError::InvalidArgument(_))
    ));

    // Kernel PIDs return empty list without error.
    assert!(
        list_process_open_files(ProcessKey::new(0, 0))
            .expect("pid 0 open files")
            .is_empty()
    );
    assert!(
        list_process_open_files(ProcessKey::new(4, 0))
            .expect("pid 4 open files")
            .is_empty()
    );

    // Open a file handle in the current process and verify Restart Manager,
    // SystemExtendedHandleInformation, and list_process_open_files detect it cleanly.
    let file_path = dir.join("locked.dat");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&file_path)
        .expect("open temp file");
    file.write_all(b"loom lock test").expect("write temp file");
    file.flush().expect("flush temp file");

    let holders = find_file_locks(&file_path).expect("find_file_locks on open file");
    for holder in &holders {
        assert!(holder.pid > 0);
        assert!(!holder.app_type.is_empty());
    }

    let handle_holders =
        scan_file_locks_via_handles(&file_path, false).expect("handle scan on open file");
    let my_pid = std::process::id();
    let self_holder = handle_holders.iter().find(|h| h.pid == my_pid).expect(
        "SystemExtendedHandleInformation scanner must detect current process holding open file",
    );
    assert!(
        self_holder.handle_value.is_some(),
        "handle scan must populate handle_value"
    );
    assert!(
        !self_holder.can_force_close,
        "Loom must never mark its own handles as force-closable"
    );

    let dir_handle_holders =
        scan_file_locks_via_handles(&dir, true).expect("handle scan on dir with open child");
    assert!(
        dir_handle_holders.iter().any(|h| h.pid == my_pid),
        "SystemExtendedHandleInformation directory scan must detect process holding child file"
    );

    // Process Inspector open-files query on current process finds the open file.
    let open_files =
        list_process_open_files(current_process_key()).expect("list_process_open_files on self");
    let found_open = open_files
        .iter()
        .find(|h| h.app_name.to_ascii_lowercase().ends_with("locked.dat"));
    let open_entry = found_open.expect("list_process_open_files must include open temp file");
    assert_eq!(open_entry.pid, my_pid);
    assert_eq!(open_entry.app_type.as_ref(), "File");
    assert!(open_entry.handle_value.is_some());
    assert!(!open_entry.can_force_close);

    // Directory scan covering the open file also succeeds cleanly.
    let dir_holders = find_file_locks(&dir).expect("find_file_locks on dir");
    assert!(dir_holders.len() >= holders.len());

    drop(file);
    let _ = fs::remove_dir_all(&dir);
}
