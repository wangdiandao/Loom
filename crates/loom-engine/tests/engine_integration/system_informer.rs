//! Deterministic integration tests for System Informer adoption features in `loom-engine`:
//! lifecycle highlighting, process policy rules, Process Inspector lease gating,
//! slow-lane command routing, interrupt/DPC performance history, and capability flags.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use loom_config::AppSettings;
use loom_engine::{
    CommandKind, CommandSuccess, EngineCommand, EngineConfig, EngineCoordinator, PickedWindow,
};
use loom_pal_api::PalError;
use loom_types::{
    CapabilityFlags, FileLockHolder, HistoryRing, InspectorSectionState, IntegrityLevel,
    IoPriority, MemoryPurgeKind, MonitorDomain, PagePriority, ProcessCategory,
    ProcessLifecycleState, ProcessModuleInfo, ProcessPriority, ProcessProtectionLevel,
    ProcessProtectionSigner, ProcessRowKind, ProcessRule, ProcessSecurityInfo, ProcessSocketRecord,
    ProcessThreadInfo, RefreshSpeed, SignatureStatus, SocketProtocol, ThreadState,
    WindowPickResult,
};

use super::mock_backend::{MockBackend, MockProcSpec, MockState, wait_until};

#[test]
fn lifecycle_highlighting_e2e_tick0_exclusion_ghost_rejection_and_toggle_off() {
    let mut alpha = MockProcSpec::new(100, 10, 0, "alpha.exe");
    alpha.category = ProcessCategory::App;
    alpha.exe_path = Some(r"C:\Apps\alpha.exe".to_owned());

    let mut beta = MockProcSpec::new(200, 20, 0, "beta.exe");
    beta.category = ProcessCategory::Background;
    beta.exe_path = Some(r"C:\Apps\beta.exe".to_owned());

    let alpha_key = alpha.key;
    let beta_key = beta.key;

    let state = MockState::new(vec![alpha.clone(), beta.clone()]);
    state.cold_protection_by_key.lock().insert(
        alpha_key,
        ProcessProtectionLevel::ProtectedLight(ProcessProtectionSigner::Antimalware),
    );
    state.cold_signature_by_key.lock().insert(
        alpha_key,
        (
            SignatureStatus::Verified,
            Some("Contoso Security".to_owned()),
        ),
    );

    let backend = MockBackend::from_state(Arc::clone(&state));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::Paused,
        highlight_process_lifecycle: true,
        ..AppSettings::default()
    };
    let config = EngineConfig {
        cold_meta_coalesce_window: Duration::ZERO,
        lifecycle_highlight_duration: Duration::from_secs(2),
        ..EngineConfig::default()
    };
    let engine = EngineCoordinator::with_config(backend, settings, config).unwrap();
    let _details_lease = engine.acquire_lease(MonitorDomain::Details);

    // Wait for Tick 0 + cold metadata probe.
    assert!(wait_until(Duration::from_secs(2), || {
        let snap = engine.snapshot();
        snap.processes.rows.iter().any(|r| {
            r.kind == ProcessRowKind::Process
                && r.key == alpha_key
                && r.signature_status == SignatureStatus::Verified
        })
    }));

    // Tick 0 processes are Normal (never New).
    let snap0 = engine.snapshot();
    for row in snap0
        .processes
        .rows
        .iter()
        .filter(|r| r.kind == ProcessRowKind::Process)
    {
        assert_eq!(row.lifecycle, ProcessLifecycleState::Normal);
    }
    let alpha_row = snap0
        .processes
        .rows
        .iter()
        .find(|r| r.kind == ProcessRowKind::Process && r.key == alpha_key)
        .unwrap();
    assert_eq!(
        alpha_row.protection,
        ProcessProtectionLevel::ProtectedLight(ProcessProtectionSigner::Antimalware)
    );
    assert_eq!(alpha_row.signer_name.as_deref(), Some("Contoso Security"));

    // Tick 1: beta exits, gamma spawns.
    let mut gamma = MockProcSpec::new(300, 30, 0, "gamma.exe");
    gamma.category = ProcessCategory::Background;
    gamma.exe_path = Some(r"C:\Apps\gamma.exe".to_owned());
    let gamma_key = gamma.key;
    *state.dynamic_procs_override.lock() = Some(vec![alpha.clone(), gamma.clone()]);
    engine
        .send_command_with_reply(EngineCommand::ForceRefresh)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    let snap1 = engine.snapshot();
    let p_gamma = snap1
        .processes
        .rows
        .iter()
        .find(|r| r.kind == ProcessRowKind::Process && r.key == gamma_key)
        .expect("gamma present");
    assert_eq!(p_gamma.lifecycle, ProcessLifecycleState::New);
    let p_beta = snap1
        .processes
        .rows
        .iter()
        .find(|r| r.kind == ProcessRowKind::Process && r.key == beta_key)
        .expect("beta retained as Terminated ghost");
    assert_eq!(p_beta.lifecycle, ProcessLifecycleState::Terminated);
    let d_beta = snap1
        .details
        .rows
        .iter()
        .find(|r| r.key == beta_key)
        .expect("beta ghost in Details");
    assert_eq!(d_beta.lifecycle, ProcessLifecycleState::Terminated);

    // Ghost rows must be rejected as targets of control commands without touching the backend.
    let ev = engine
        .send_command_with_reply(EngineCommand::TerminateProcess(beta_key))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(matches!(ev.error(), Some(PalError::ProcessNotFound(k)) if *k == beta_key));

    let ev_io = engine
        .send_command_with_reply(EngineCommand::SetIoPriority {
            key: beta_key,
            priority: IoPriority::Low,
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(matches!(ev_io.error(), Some(PalError::ProcessNotFound(k)) if *k == beta_key));
    assert_eq!(state.set_io_priority_calls.load(Ordering::Acquire), 0);

    // Toggling highlight_process_lifecycle off clears ghosts and turns New -> Normal immediately.
    engine
        .send_command_with_reply(EngineCommand::SetHighlightProcessLifecycle(false))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let snap_off = engine.snapshot();
    assert!(
        snap_off
            .processes
            .rows
            .iter()
            .filter(|r| r.kind == ProcessRowKind::Process)
            .all(|r| r.key != beta_key && r.lifecycle == ProcessLifecycleState::Normal)
    );
    assert!(
        snap_off
            .details
            .rows
            .iter()
            .all(|r| r.key != beta_key && r.lifecycle == ProcessLifecycleState::Normal)
    );

    // Re-enable, advance timestamp by +2.5 s (well past 2 s highlight window) -> no spurious highlights.
    engine
        .send_command_with_reply(EngineCommand::SetHighlightProcessLifecycle(true))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    // Spawn delta while enabled, then jump timestamp > 2s (but < 5s gap threshold) to expire cleanly.
    let mut delta = MockProcSpec::new(400, 40, 0, "delta.exe");
    delta.exe_path = Some(r"C:\Apps\delta.exe".to_owned());
    let delta_key = delta.key;
    *state.dynamic_procs_override.lock() = Some(vec![alpha.clone(), gamma.clone(), delta.clone()]);
    engine
        .send_command_with_reply(EngineCommand::ForceRefresh)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let snap_delta_new = engine.snapshot();
    assert_eq!(
        snap_delta_new
            .processes
            .rows
            .iter()
            .find(|r| r.kind == ProcessRowKind::Process && r.key == delta_key)
            .unwrap()
            .lifecycle,
        ProcessLifecycleState::New
    );

    // Advance mock timestamp by 2.5 seconds (within 5s gap threshold, past 2s highlight duration).
    *state.extra_ts_jump_100ns.lock() += 25_000_000;
    engine
        .send_command_with_reply(EngineCommand::ForceRefresh)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let snap_expired = engine.snapshot();
    assert_eq!(
        snap_expired
            .processes
            .rows
            .iter()
            .find(|r| r.kind == ProcessRowKind::Process && r.key == delta_key)
            .unwrap()
            .lifecycle,
        ProcessLifecycleState::Normal
    );

    engine.shutdown();
}

#[test]
fn process_policy_rules_apply_once_on_slow_lane_exclude_preexisting_and_count_diagnostics() {
    let mut worker = MockProcSpec::new(100, 10, 0, "ffmpeg.exe");
    worker.exe_path = Some(r"C:\Tools\FFMPEG.EXE".to_owned());
    let worker_key = worker.key;

    let mut other = MockProcSpec::new(101, 11, 0, "notepad.exe");
    other.exe_path = Some(r"C:\Windows\notepad.exe".to_owned());
    let other_key = other.key;

    let state = MockState::new(vec![worker.clone(), other.clone()]);
    // Inject Unsupported on io_priority and ElevationRequired on page_priority to verify silent ignore + counting.
    state.io_priority_unsupported.store(true, Ordering::Release);
    state
        .page_priority_elevation_required
        .store(true, Ordering::Release);

    let startup_rule = ProcessRule {
        exe_name_or_path: "ffmpeg.exe".to_owned(),
        priority: Some(ProcessPriority::BelowNormal),
        io_priority: Some(IoPriority::Low),
        page_priority: Some(PagePriority::VeryLow),
        efficiency_mode: Some(true),
        affinity_mask: Some(0b0011),
        note: Some("throttle transcodes".to_owned()),
        enabled: true,
    };

    let backend = MockBackend::from_state(Arc::clone(&state));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::Paused,
        process_rules: vec![startup_rule],
        ..AppSettings::default()
    };
    let config = EngineConfig {
        cold_meta_coalesce_window: Duration::ZERO,
        ..EngineConfig::default()
    };
    let engine = EngineCoordinator::with_config(backend, settings, config).unwrap();

    // Wait for slow-lane rule enforcement to apply all actions once.
    assert!(wait_until(Duration::from_secs(2), || {
        let diag = engine.rule_diagnostics();
        diag.rules_matched == 1
            && diag.actions_applied == 3
            && diag.unsupported_errors == 1
            && diag.elevation_errors == 1
    }));

    assert_eq!(
        state.priorities.lock().get(&worker_key).copied(),
        Some(ProcessPriority::BelowNormal)
    );
    assert_eq!(
        state.efficiency_modes.lock().get(&worker_key).copied(),
        Some(true)
    );
    assert_eq!(
        state
            .affinities
            .lock()
            .get(&worker_key)
            .and_then(|m| m.groups.first().copied()),
        Some(0b0011)
    );

    // Additional refreshes must NOT re-apply the rule to the same ProcessKey.
    engine
        .send_command_with_reply(EngineCommand::ForceRefresh)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(state.set_priority_calls.load(Ordering::Acquire), 1);
    assert_eq!(engine.rule_diagnostics().rules_matched, 1);

    // Adding a new rule for already-running notepad.exe must NOT retroactively apply to it.
    let notepad_rule = ProcessRule {
        exe_name_or_path: r"c:/windows/notepad.exe".to_owned(),
        priority: Some(ProcessPriority::High),
        ..ProcessRule::default()
    };
    engine
        .send_command_with_reply(EngineCommand::SetProcessRules(vec![notepad_rule.clone()]))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    engine
        .send_command_with_reply(EngineCommand::ForceRefresh)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    assert!(state.priorities.lock().get(&other_key).is_none());

    // Spawning a NEW notepad.exe instance DOES match the newly added rule once.
    let mut new_notepad = MockProcSpec::new(202, 50, 0, "notepad.exe");
    new_notepad.exe_path = Some(r"C:\Windows\Notepad.exe".to_owned());
    let new_notepad_key = new_notepad.key;
    *state.dynamic_procs_override.lock() = vec![worker, other, new_notepad].into();
    engine
        .send_command_with_reply(EngineCommand::ForceRefresh)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        state.priorities.lock().get(&new_notepad_key).copied() == Some(ProcessPriority::High)
    }));
    assert!(state.priorities.lock().get(&other_key).is_none());

    // Explicit ReapplyProcessRules DOES apply to the pre-existing notepad.exe instance.
    engine
        .send_command_with_reply(EngineCommand::ReapplyProcessRules)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        state.priorities.lock().get(&other_key).copied() == Some(ProcessPriority::High)
    }));

    engine.shutdown();
}

#[test]
fn process_inspector_is_strictly_lease_gated_refreshes_dynamic_and_releases_on_drop() {
    let mut proc = MockProcSpec::new(500, 50, 0, "app.exe");
    proc.exe_path = Some(r"C:\Apps\app.exe".to_owned());
    let target_key = proc.key;

    let state = MockState::new(vec![proc]);
    *state.inspector_security_data.lock() = ProcessSecurityInfo {
        integrity_level: IntegrityLevel::High,
        protection: ProcessProtectionLevel::None,
        is_app_container: false,
        package_family_name: None,
        is_elevated: Some(true),
        io_priority: Some(IoPriority::Normal),
        page_priority: Some(PagePriority::Normal),
        signature_status: SignatureStatus::Verified,
        signer_name: Some(Arc::from("App Signer")),
    };
    state.inspector_threads_data.lock().push(ProcessThreadInfo {
        tid: 7001,
        state: ThreadState::Running,
        priority: 8,
        base_priority: 8,
        ..ProcessThreadInfo::default()
    });
    state.network_connections.lock().push(ProcessSocketRecord {
        pid: 500,
        protocol: SocketProtocol::Tcp,
        local_addr: Arc::from("127.0.0.1"),
        local_port: 8080,
        remote_addr: Some(Arc::from("10.0.0.5")),
        remote_port: Some(443),
        state: Arc::from("ESTABLISHED"),
    });
    state.network_connections.lock().push(ProcessSocketRecord {
        pid: 999,
        protocol: SocketProtocol::Tcp,
        local_addr: Arc::from("127.0.0.1"),
        local_port: 9000,
        remote_addr: None,
        remote_port: None,
        state: Arc::from("LISTEN"),
    });
    state.inspector_modules_data.lock().push(ProcessModuleInfo {
        name: Arc::from("ntdll.dll"),
        path: Arc::from(r"C:\Windows\System32\ntdll.dll"),
        base_address: 0x7ff8_0000_0000,
        size_bytes: 2 * 1024 * 1024,
        description: Some(Arc::from("NT Layer DLL")),
        publisher: Some(Arc::from("Microsoft")),
    });
    state.inspector_open_files_data.lock().push(FileLockHolder {
        pid: 500,
        app_name: Arc::from("app.exe"),
        service_name: None,
        app_type: Arc::from("File"),
        restartable: false,
        is_desktop_shell: false,
        handle_value: Some(0x1a4),
        can_force_close: true,
    });

    let backend = MockBackend::from_state(Arc::clone(&state));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::Paused,
        ..AppSettings::default()
    };
    let config = EngineConfig {
        inspector_poll_interval: Duration::from_millis(40),
        ..EngineConfig::default()
    };
    let engine = EngineCoordinator::with_config(backend, settings, config).unwrap();

    // Setting an inspected process WITHOUT holding ProcessInspector lease must make ZERO backend calls.
    engine
        .send_command_with_reply(EngineCommand::SetInspectedProcess(Some(target_key)))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(state.inspector_security_calls.load(Ordering::Acquire), 0);
    assert_eq!(state.inspector_threads_calls.load(Ordering::Acquire), 0);
    assert_eq!(state.inspector_modules_calls.load(Ordering::Acquire), 0);
    assert_eq!(state.inspector_open_files_calls.load(Ordering::Acquire), 0);
    assert_eq!(state.list_net_conn_calls.load(Ordering::Acquire), 0);
    assert_eq!(engine.snapshot().revisions.process_inspector, 0);

    // Acquiring the lease starts dynamic (~40 ms) polling + one-shot heavy load.
    let lease = engine.acquire_lease(MonitorDomain::ProcessInspector);
    assert!(wait_until(Duration::from_secs(2), || {
        let snap = engine.snapshot();
        snap.process_inspector.security_state == InspectorSectionState::Loaded
            && snap.process_inspector.threads_state == InspectorSectionState::Loaded
            && snap.process_inspector.connections_state == InspectorSectionState::Loaded
            && snap.process_inspector.modules_state == InspectorSectionState::Loaded
            && snap.process_inspector.open_files_state == InspectorSectionState::Loaded
    }));

    let snap = engine.snapshot();
    assert_eq!(snap.process_inspector.target, Some(target_key));
    assert!(!snap.process_inspector.target_exited);
    assert_eq!(
        snap.process_inspector.data.security.integrity_level,
        IntegrityLevel::High
    );
    assert_eq!(snap.process_inspector.data.threads.len(), 1);
    assert_eq!(
        snap.process_inspector.data.connections.len(),
        1,
        "connections filtered to inspected pid"
    );
    assert_eq!(snap.process_inspector.data.modules.len(), 1);
    assert_eq!(snap.process_inspector.data.open_files.len(), 1);

    // Wait for at least one subsequent dynamic tick and verify modules/open_files were fetched ONLY once.
    assert!(wait_until(Duration::from_secs(2), || {
        state.inspector_threads_calls.load(Ordering::Acquire) >= 2
    }));
    assert_eq!(state.inspector_security_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.inspector_modules_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.inspector_open_files_calls.load(Ordering::Acquire), 1);

    // Explicit RefreshProcessInspector { include_modules_and_files: true } re-fetches heavy sections.
    engine
        .send_command_with_reply(EngineCommand::RefreshProcessInspector {
            include_modules_and_files: true,
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        state.inspector_modules_calls.load(Ordering::Acquire) >= 2
            && state.inspector_open_files_calls.load(Ordering::Acquire) >= 2
            && state.inspector_security_calls.load(Ordering::Acquire) >= 2
    }));

    // Dropping the lease releases everything and stops all backend polling immediately.
    drop(lease);
    assert!(wait_until(Duration::from_secs(2), || {
        let s = engine.snapshot();
        s.process_inspector.target.is_none()
            && s.process_inspector.data.threads.is_empty()
            && s.process_inspector.data.modules.is_empty()
            && s.process_inspector.data.open_files.is_empty()
            && s.process_inspector.data.connections.is_empty()
    }));

    let threads_after_drop = state.inspector_threads_calls.load(Ordering::Acquire);
    let net_after_drop = state.list_net_conn_calls.load(Ordering::Acquire);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        state.inspector_threads_calls.load(Ordering::Acquire),
        threads_after_drop
    );
    assert_eq!(
        state.list_net_conn_calls.load(Ordering::Acquire),
        net_after_drop
    );

    engine.shutdown();
}

#[test]
fn new_pal_commands_route_to_slow_lane_resolve_picked_pid_and_surface_capabilities() {
    let mut app = MockProcSpec::new(777, 7770, 0, "editor.exe");
    app.exe_path = Some(r"C:\Tools\editor.exe".to_owned());
    app.command_line = Some(r#""C:\Tools\editor.exe" --project demo"#.to_owned());
    let app_key = app.key;

    let state = MockState::new(vec![app]);
    *state.window_pick_result.lock() = Some(WindowPickResult {
        pid: 777,
        hwnd: 0x0012_3456,
        title: Arc::from("Demo Editor"),
        class_name: Arc::from("EditorMainWnd"),
    });
    state.sha256_results.lock().insert(
        r"C:\Tools\editor.exe".to_owned(),
        "deadbeef01234567".to_owned(),
    );
    state.network_connections.lock().push(ProcessSocketRecord {
        pid: 777,
        protocol: SocketProtocol::Tcp,
        local_addr: Arc::from("192.168.1.10"),
        local_port: 50000,
        remote_addr: Some(Arc::from("93.184.216.34")),
        remote_port: Some(443),
        state: Arc::from("ESTABLISHED"),
    });

    let backend = MockBackend::from_state(Arc::clone(&state));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::Paused,
        ..AppSettings::default()
    };
    let config = EngineConfig {
        cold_meta_coalesce_window: Duration::ZERO,
        ..EngineConfig::default()
    };
    let engine = EngineCoordinator::with_config(backend, settings, config).unwrap();
    let _details_lease = engine.acquire_lease(MonitorDomain::Details);

    // Capabilities are surfaced on both EngineCoordinator and AppSnapshot.
    let caps = engine.capabilities();
    assert!(caps.contains(CapabilityFlags::WINDOW_PICKER));
    assert!(caps.contains(CapabilityFlags::IO_PAGE_PRIORITY));
    assert!(caps.contains(CapabilityFlags::FORCE_CLOSE_HANDLE));
    assert!(caps.contains(CapabilityFlags::TCP_DISCONNECT));
    assert!(caps.contains(CapabilityFlags::PROCESS_INSPECTOR));
    assert!(caps.contains(CapabilityFlags::MEMORY_PURGE));
    assert!(caps.contains(CapabilityFlags::TRAY_MINI_GRAPH));
    assert!(caps.contains(CapabilityFlags::SIGNATURE_VERIFY));
    assert_eq!(engine.snapshot().capabilities, caps);

    // Wait for Tick 0 + cold meta probe so exe_path/command_line are cached.
    assert!(wait_until(Duration::from_secs(2), || {
        engine
            .snapshot()
            .details
            .rows
            .iter()
            .any(|r| r.key == app_key && r.exe_path.is_some())
    }));

    // SetIoPriority + SetPagePriority -> slow lane + immediately reflected in Details projection.
    let ev_io = engine
        .send_command_with_reply(EngineCommand::SetIoPriority {
            key: app_key,
            priority: IoPriority::VeryLow,
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(ev_io.is_ok());

    let ev_page = engine
        .send_command_with_reply(EngineCommand::SetPagePriority {
            key: app_key,
            priority: PagePriority::Low,
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(ev_page.is_ok());

    assert!(wait_until(Duration::from_secs(2), || {
        engine.snapshot().details.rows.iter().any(|r| {
            r.key == app_key
                && r.io_priority == Some(IoPriority::VeryLow)
                && r.page_priority == Some(PagePriority::Low)
        })
    }));

    // CloseProcessWindow
    let ev_close = engine
        .send_command_with_reply(EngineCommand::CloseProcessWindow(app_key))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(ev_close.is_ok());
    assert_eq!(state.closed_windows.lock().as_slice(), &[app_key]);

    // RestartProcess fills exe_path + command_line from cold meta.
    let ev_restart = engine
        .send_command_with_reply(EngineCommand::RestartProcess(app_key))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(ev_restart.is_ok());
    assert_eq!(
        state.restarted_processes.lock().as_slice(),
        &[(
            app_key,
            r"C:\Tools\editor.exe".to_owned(),
            r#""C:\Tools\editor.exe" --project demo"#.to_owned()
        )]
    );

    // ForceCloseHandle, CloseTcpConnection, SuspendThread, ResumeThread, PurgeMemoryList
    assert!(
        engine
            .send_command_with_reply(EngineCommand::ForceCloseHandle {
                pid: 777,
                handle_value: 0x42
            })
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_ok()
    );
    assert_eq!(state.force_closed_handles.lock().as_slice(), &[(777, 0x42)]);

    assert!(
        engine
            .send_command_with_reply(EngineCommand::CloseTcpConnection {
                local_addr: "192.168.1.10".to_owned(),
                local_port: 50000,
                remote_addr: "93.184.216.34".to_owned(),
                remote_port: 443,
            })
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_ok()
    );
    assert_eq!(state.closed_tcp_connections.lock().len(), 1);

    assert!(
        engine
            .send_command_with_reply(EngineCommand::SuspendThread(9001))
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_ok()
    );
    assert!(
        engine
            .send_command_with_reply(EngineCommand::ResumeThread(9001))
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_ok()
    );
    assert_eq!(state.suspended_threads.lock().as_slice(), &[9001]);
    assert_eq!(state.resumed_threads.lock().as_slice(), &[9001]);

    assert!(
        engine
            .send_command_with_reply(EngineCommand::PurgeMemoryList(MemoryPurgeKind::StandbyList))
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_ok()
    );
    assert_eq!(
        state.purged_memory_lists.lock().as_slice(),
        &[MemoryPurgeKind::StandbyList]
    );

    // PickWindowAtCursor resolves pid -> ProcessKey.
    let ev_pick = engine
        .send_command_with_reply(EngineCommand::PickWindowAtCursor)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert_eq!(ev_pick.kind, CommandKind::PickWindowAtCursor);
    assert_eq!(ev_pick.target, Some(app_key));
    assert_eq!(
        ev_pick.outcome.as_ok(),
        Some(&CommandSuccess::WindowPicked(Some(PickedWindow {
            window: WindowPickResult {
                pid: 777,
                hwnd: 0x0012_3456,
                title: Arc::from("Demo Editor"),
                class_name: Arc::from("EditorMainWnd"),
            },
            process_key: Some(app_key),
        })))
    );

    // ComputeFileSha256 keyed by request_id.
    let ev_hash = engine
        .send_command_with_reply(EngineCommand::ComputeFileSha256 {
            request_id: 42,
            path: PathBuf::from(r"C:\Tools\editor.exe"),
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        ev_hash.outcome.as_ok(),
        Some(&CommandSuccess::FileSha256 {
            request_id: 42,
            path: PathBuf::from(r"C:\Tools\editor.exe"),
            sha256: "deadbeef01234567".to_owned(),
        })
    );

    // ListNetworkConnections
    let ev_net = engine
        .send_command_with_reply(EngineCommand::ListNetworkConnections {
            pid_filter: Some(777),
        })
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    match ev_net.outcome.as_ok() {
        Some(CommandSuccess::NetworkConnections(conns)) => {
            assert_eq!(conns.len(), 1);
            assert_eq!(conns[0].pid, 777);
        }
        other => panic!("unexpected network connections outcome: {other:?}"),
    }

    // Verify EVERY single one of these commands executed on a `loom-slow-*` worker thread,
    // never on `loom-fast-sampler`.
    let recorded = state.slow_command_thread_names.lock().clone();
    assert!(!recorded.is_empty());
    for (op, thread_name) in &recorded {
        assert!(
            thread_name.starts_with("loom-slow-"),
            "operation `{op}` ran on `{thread_name}` instead of a slow-lane worker"
        );
    }

    engine.shutdown();
}

#[test]
fn performance_slice_records_interrupt_and_dpc_history_with_gap_sentinels() {
    let state = MockState::new(vec![MockProcSpec::new(10, 1, 0, "idle.exe")]);
    *state.cpu_interrupt_permille.lock() = 18;
    *state.cpu_dpc_permille.lock() = 32;
    *state.interrupts_per_sec.lock() = 15_000;
    *state.dpc_rate.lock() = 2_400;

    let backend = MockBackend::from_state(Arc::clone(&state));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::Paused,
        ..AppSettings::default()
    };
    let engine = EngineCoordinator::new(backend, settings).unwrap();
    let _perf_lease = engine.acquire_lease(MonitorDomain::Performance);

    // Wait for initial performance sample.
    assert!(wait_until(Duration::from_secs(2), || {
        !engine
            .snapshot()
            .performance
            .cpu_interrupt_history
            .is_empty()
    }));

    let snap1 = engine.snapshot();
    assert_eq!(snap1.performance.latest.interrupts_per_sec, 15_000);
    assert_eq!(snap1.performance.latest.dpc_rate, 2_400);
    assert_eq!(snap1.performance.cpu_interrupt_history.latest(), Some(18));
    assert_eq!(snap1.performance.cpu_dpc_history.latest(), Some(32));

    // Inject a sampling gap (> 5 s timestamp jump) and updated rates.
    *state.extra_ts_jump_100ns.lock() += 60_000_000;
    *state.cpu_interrupt_permille.lock() = 44;
    *state.cpu_dpc_permille.lock() = 55;
    *state.interrupts_per_sec.lock() = 28_000;
    *state.dpc_rate.lock() = 6_100;

    engine
        .send_command_with_reply(EngineCommand::ForceRefresh)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    let snap2 = engine.snapshot();
    assert_eq!(snap2.performance.latest.interrupts_per_sec, 28_000);
    assert_eq!(snap2.performance.latest.dpc_rate, 6_100);
    let intr: Vec<u16> = snap2
        .performance
        .cpu_interrupt_history
        .iter_ordered()
        .collect();
    let dpc: Vec<u16> = snap2.performance.cpu_dpc_history.iter_ordered().collect();
    assert!(
        intr.contains(&HistoryRing::<60>::GAP_SENTINEL),
        "expected gap sentinel in interrupt history: {intr:?}"
    );
    assert!(
        dpc.contains(&HistoryRing::<60>::GAP_SENTINEL),
        "expected gap sentinel in DPC history: {dpc:?}"
    );
    assert_eq!(intr.last().copied(), Some(44));
    assert_eq!(dpc.last().copied(), Some(55));

    engine.shutdown();
}

#[test]
fn process_inspector_target_switch_during_inflight_poll_loads_new_target_when_paused() {
    let proc_a = MockProcSpec::new(601, 61, 0, "slow-a.exe");
    let proc_b = MockProcSpec::new(602, 62, 0, "fast-b.exe");
    let key_a = proc_a.key;
    let key_b = proc_b.key;

    let mut raw = MockState::new_raw(vec![proc_a, proc_b]);
    *raw.inspector_slow_pid.lock() = Some(key_a.pid);
    raw.inspector_slow_sleep = Duration::from_millis(60);
    let state = Arc::new(raw);
    state.inspector_threads_data.lock().push(ProcessThreadInfo {
        tid: 8001,
        state: ThreadState::Ready,
        ..ProcessThreadInfo::default()
    });
    state.inspector_modules_data.lock().push(ProcessModuleInfo {
        name: Arc::from("kernel32.dll"),
        path: Arc::from(r"C:\Windows\System32\kernel32.dll"),
        ..ProcessModuleInfo::default()
    });

    let backend = MockBackend::from_state(Arc::clone(&state));
    let settings = AppSettings {
        refresh_speed: RefreshSpeed::Paused,
        ..AppSettings::default()
    };
    let config = EngineConfig {
        inspector_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    };
    let engine = EngineCoordinator::with_config(backend, settings, config).unwrap();
    let _lease = engine.acquire_lease(MonitorDomain::ProcessInspector);

    // Start polling A (both dynamic & heavy will sleep 60ms on the slow lane).
    engine
        .send_command_with_reply(EngineCommand::SetInspectedProcess(Some(key_a)))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    // Wait until A's polls are in flight, then immediately switch target to B while paused.
    assert!(wait_until(Duration::from_secs(2), || {
        state.inspector_threads_calls.load(Ordering::Acquire) >= 1
            && state.inspector_modules_calls.load(Ordering::Acquire) >= 1
    }));

    engine
        .send_command_with_reply(EngineCommand::SetInspectedProcess(Some(key_b)))
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    // Once A's stale results finish and are discarded, B must immediately be scheduled & loaded.
    assert!(wait_until(Duration::from_secs(2), || {
        let s = engine.snapshot();
        s.process_inspector.target == Some(key_b)
            && s.process_inspector.data.key == key_b
            && s.process_inspector.security_state == InspectorSectionState::Loaded
            && s.process_inspector.threads_state == InspectorSectionState::Loaded
            && s.process_inspector.connections_state == InspectorSectionState::Loaded
            && s.process_inspector.modules_state == InspectorSectionState::Loaded
            && s.process_inspector.open_files_state == InspectorSectionState::Loaded
    }));

    engine.shutdown();
}
