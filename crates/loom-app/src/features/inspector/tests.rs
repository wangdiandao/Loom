//! Unit and `#[gpui_kit::test]` integration tests for the on-demand 4-tab Process Inspector.

use std::sync::Arc;

use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, px, size};
use loom_config::{AppSettings, ConfigStore};
use loom_engine::EngineCoordinator;
use loom_pal::{NativeBackend, PlatformBackend as _};
use loom_types::{
    AppSnapshot, DetailsRowProjection, InspectorSectionState, MonitorDomain, ProcessArch,
    ProcessKey, ProcessLifecycleState, ProcessPriority, ProcessProtectionLevel, ProcessStatusFlags,
    ProcessThreadInfo, SignatureStatus, SocketProtocol, SortDirection, ThreadState,
    UacVirtualization,
};

use crate::bridge::UiStore;
use crate::i18n;
use crate::shell::ShellHandle;

use super::general_tab::resolve_live_process_metadata;
use super::network_tab::{format_endpoint, format_socket_protocol};
use super::threads_tab::{ThreadSortColumn, format_thread_state, sort_threads};
use super::{
    InspectorTab, ProcessInspectorView, open_process_inspector_dialog,
    render_section_state_placeholder,
};

#[test]
fn thread_sorting_and_state_formatting_are_deterministic() {
    let mut threads = vec![
        ProcessThreadInfo {
            tid: 30,
            state: ThreadState::Waiting,
            wait_reason: 15,
            priority: 8,
            base_priority: 8,
            cpu_time_100ns: 500,
            cycle_time: 0,
            cpu_permille: 40,
            start_address: 0x1000,
        },
        ProcessThreadInfo {
            tid: 10,
            state: ThreadState::Running,
            wait_reason: 0,
            priority: 12,
            base_priority: 10,
            cpu_time_100ns: 1_500,
            cycle_time: 0,
            cpu_permille: 180,
            start_address: 0x2000,
        },
        ProcessThreadInfo {
            tid: 20,
            state: ThreadState::Ready,
            wait_reason: 0,
            priority: 8,
            base_priority: 8,
            cpu_time_100ns: 200,
            cycle_time: 0,
            cpu_permille: 180,
            start_address: 0x3000,
        },
    ];

    sort_threads(
        &mut threads,
        ThreadSortColumn::Cpu,
        SortDirection::Descending,
    );
    assert_eq!(
        threads.iter().map(|t| t.tid).collect::<Vec<_>>(),
        vec![10, 20, 30]
    );

    sort_threads(
        &mut threads,
        ThreadSortColumn::Tid,
        SortDirection::Ascending,
    );
    assert_eq!(
        threads.iter().map(|t| t.tid).collect::<Vec<_>>(),
        vec![10, 20, 30]
    );

    sort_threads(
        &mut threads,
        ThreadSortColumn::CpuTime,
        SortDirection::Descending,
    );
    assert_eq!(
        threads.iter().map(|t| t.tid).collect::<Vec<_>>(),
        vec![10, 30, 20]
    );

    assert_eq!(
        format_thread_state(ThreadState::Waiting, 15),
        "Waiting (15)"
    );
    assert_eq!(format_thread_state(ThreadState::Waiting, 0), "Waiting");
    assert_eq!(format_thread_state(ThreadState::Running, 0), "Running");
}

#[test]
fn network_endpoint_and_protocol_formatting_handles_ipv4_and_ipv6() {
    assert_eq!(format_socket_protocol(SocketProtocol::Tcp), "TCP");
    assert_eq!(format_socket_protocol(SocketProtocol::Tcp6), "TCPv6");
    assert_eq!(format_socket_protocol(SocketProtocol::Udp), "UDP");
    assert_eq!(format_socket_protocol(SocketProtocol::Udp6), "UDPv6");
    assert_eq!(format_endpoint("127.0.0.1", 8080), "127.0.0.1:8080");
    assert_eq!(format_endpoint("::1", 443), "[::1]:443");
}

#[test]
fn resolve_live_process_metadata_finds_matching_details_row() {
    let key = ProcessKey::new(777, 123_456);
    let mut snapshot = AppSnapshot::default();
    Arc::make_mut(&mut snapshot.details)
        .rows
        .push(DetailsRowProjection {
            key,
            parent_key: Some(ProcessKey::new(100, 10_000)),
            depth: 0,
            has_children: false,
            is_expanded: false,
            name: Arc::from("inspector_target.exe"),
            description: None,
            publisher: None,
            icon: None,
            status: ProcessStatusFlags::empty(),
            user_name: None,
            session_id: 1,
            cpu_permille: 0,
            cpu_time_100ns: 0,
            private_working_set_bytes: 0,
            working_set_bytes: 0,
            working_set_delta_bytes: 0,
            commit_bytes: 0,
            thread_count: 1,
            handle_count: 1,
            priority: ProcessPriority::Normal,
            arch: ProcessArch::X64,
            uac_virtualization: UacVirtualization::Unknown,
            gpu_dedicated_bytes: 0,
            gpu_shared_bytes: 0,
            exe_path: Some(Arc::from(r"C:\Apps\inspector_target.exe")),
            command_line: Some(Arc::from(r#""C:\Apps\inspector_target.exe" --serve"#)),
            leak_warning: None,
            lifecycle: ProcessLifecycleState::Normal,
            protection: ProcessProtectionLevel::None,
            io_priority: None,
            page_priority: None,
            signature_status: SignatureStatus::Verified,
            signer_name: Some(Arc::from("Example Signer")),
        });

    let meta = resolve_live_process_metadata(&snapshot, key);
    assert_eq!(meta.name.as_deref(), Some("inspector_target.exe"));
    assert_eq!(
        meta.exe_path.as_deref(),
        Some(r"C:\Apps\inspector_target.exe")
    );
    assert_eq!(meta.parent_key, Some(ProcessKey::new(100, 10_000)));
}

#[gpui_kit::test]
fn process_inspector_acquires_lease_switches_tabs_and_drops_lease_on_close(
    cx: &mut TestAppContext,
) {
    let _locale_guard = i18n::locale_test_lock();
    cx.update(gpui_kit::init);

    let dir = tempfile::tempdir().expect("tempdir");
    let config_store = ConfigStore::new(dir.path().join("settings.toml"));
    let backend = NativeBackend::initialize().expect("native backend");
    let coordinator =
        Arc::new(EngineCoordinator::new(backend, AppSettings::default()).expect("coordinator"));
    let coordinator_ref = Arc::clone(&coordinator);

    assert!(
        !coordinator_ref
            .leases()
            .is_active(MonitorDomain::ProcessInspector),
        "inspector lease must start inactive"
    );

    let store = cx.new(|cx| UiStore::new(coordinator, config_store, AppSettings::default(), cx));
    let shell = ShellHandle::new(|_, _, _| {});
    let target_key = ProcessKey::new(std::process::id(), 1);

    // 1. Mount ProcessInspectorView directly to verify RAII lease acquire, 4-tab switching,
    //    section placeholders, and immediate lease release.
    let store_for_view = store.clone();
    let shell_for_view = shell.clone();
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), move |window, cx| {
            let view = cx.new(|cx| {
                ProcessInspectorView::new(target_key, store_for_view, shell_for_view, cx)
            });
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        })
        .expect("open window")
    });
    cx.simulate_window_resize(window.into(), size(px(900.), px(640.)));
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    assert!(
        coordinator_ref
            .leases()
            .is_active(MonitorDomain::ProcessInspector),
        "opening ProcessInspectorView must acquire MonitorDomain::ProcessInspector lease"
    );

    let inspector = window
        .read_with(&vcx, |root, _| {
            root.view()
                .clone()
                .downcast::<ProcessInspectorView>()
                .expect("root wraps ProcessInspectorView")
        })
        .expect("read root");

    assert!(inspector.read_with(&vcx, |v, _| v.has_active_lease()));
    assert_eq!(
        inspector.read_with(&vcx, |v, _| v.active_tab()),
        InspectorTab::General
    );

    // Verify all 4 section states render cleanly without panicking.
    vcx.update(|_, cx| {
        assert!(
            render_section_state_placeholder(InspectorSectionState::Loaded, &store, cx).is_none()
        );
        assert!(
            render_section_state_placeholder(InspectorSectionState::NotLoaded, &store, cx)
                .is_some()
        );
        assert!(
            render_section_state_placeholder(InspectorSectionState::Unsupported, &store, cx)
                .is_some()
        );
        assert!(
            render_section_state_placeholder(InspectorSectionState::AccessDenied, &store, cx)
                .is_some()
        );
        assert!(
            render_section_state_placeholder(InspectorSectionState::Failed, &store, cx).is_some()
        );
    });

    // Cycle through all 4 tabs and draw each cleanly.
    for tab in [
        InspectorTab::Threads,
        InspectorTab::Network,
        InspectorTab::ModulesFiles,
        InspectorTab::General,
    ] {
        inspector.update(&mut vcx, |this, cx| this.select_tab(tab, cx));
        assert_eq!(inspector.read_with(&vcx, |v, _| v.active_tab()), tab);
        vcx.update(|window, cx| window.draw(cx).clear(cx));
    }

    // Releasing the lease drops MonitorDomain::ProcessInspector immediately (zero polling).
    inspector.update(&mut vcx, |this, cx| this.release_lease(cx));
    assert!(!inspector.read_with(&vcx, |v, _| v.has_active_lease()));
    assert!(
        !coordinator_ref
            .leases()
            .is_active(MonitorDomain::ProcessInspector),
        "releasing inspector must drop MonitorDomain::ProcessInspector lease immediately"
    );

    // 2. Verify open_process_inspector_dialog opens inside Root dialog layer and acquires lease,
    //    then closing the dialog drops the lease cleanly.
    vcx.update(|window, cx| {
        open_process_inspector_dialog(target_key, store.clone(), shell.clone(), window, cx);
    });
    vcx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(
        coordinator_ref
            .leases()
            .is_active(MonitorDomain::ProcessInspector),
        "open_process_inspector_dialog must acquire ProcessInspector lease"
    );

    vcx.update(|window, cx| {
        use gpui_kit::component::WindowExt as _;
        window.close_dialog(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    assert!(
        !coordinator_ref
            .leases()
            .is_active(MonitorDomain::ProcessInspector),
        "closing Process Inspector dialog must release ProcessInspector lease"
    );

    coordinator_ref.shutdown();
}
