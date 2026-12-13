//! Cross-platform, OS-independent, and UI-independent domain models for Loom.
//!
//! `loom-types` sits at the root of the workspace dependency DAG and intentionally
//! avoids any platform FFI, UI toolkit, or async runtime dependencies.

#![warn(missing_docs)]

pub mod control;
pub mod history;
pub mod inspector;
pub mod performance;
pub mod platform;
pub mod prefs;
pub mod process;
pub mod snapshot;
pub mod time;
pub mod update;

pub use control::{
    AdminStartupStatus, CapabilityFlags, FileLockHolder, LaunchAtStartupStatus, MemoryPurgeKind,
    ProcessSocketRecord, RunTaskRequest, SocketProtocol, TaskManagerReplacementState,
    TaskManagerReplacementStatus, TcpConnectionState, TreeKillItem, TreeKillReport, WaitChainNode,
    WindowPickResult,
};
pub use history::{HistoryRing, HistoryRingIter, ThroughputRing, ThroughputRingIter};
pub use inspector::{
    InspectorSectionState, ProcessInspectorSlice, ProcessInspectorSnapshot, ProcessModuleInfo,
    ProcessSecurityInfo, ProcessThreadInfo,
};
pub use performance::{
    CpuCoreKind, CpuStaticInfo, DiskDeviceSample, DiskDeviceSlice, DiskMediaType, GpuAdapterSample,
    GpuAdapterSlice, GpuEngineSample, GpuEngineSlice, HardwareStaticInfo, MemoryHardwareInfo,
    NetAdapterSample, NetAdapterSlice, NetConnectionType, PerformanceSlice, SystemPerfSample,
};
pub use platform::{PlatformKind, PlatformProfile};
pub use prefs::{
    AccentColorPreference, AppHistorySortColumn, BackgroundPerfSampling, DetailsSortColumn,
    DetailsViewMode, LanguagePreference, PerformanceChartMode, ProcessSortColumn, ProcessViewMode,
    RefreshSpeed, ResourceDisplayMode, ServicesSortColumn, SortDirection, StartupPage,
    StartupSortColumn, ThemePreference, TrayMiniGraphMode, UsersSortColumn,
};
pub use process::{
    CpuAffinityMask, ExeIconRgba, ExeStaticAsset, IntegrityLevel, IoPriority, LeakKind,
    LeakWarning, PagePriority, ProcessArch, ProcessCategory, ProcessColdMeta, ProcessHotSample,
    ProcessKey, ProcessLifecycleState, ProcessPriority, ProcessProtectionLevel,
    ProcessProtectionSigner, ProcessRule, ProcessStatusFlags, SignatureStatus, ThreadState,
    UacVirtualization,
};
pub use snapshot::{
    AppHistoryRecord, AppHistorySlice, AppSnapshot, DetailsRowProjection, DetailsTableSlice,
    DomainRevisions, MonitorDomain, ProcessRowKind, ProcessRowProjection, ProcessTableSlice,
    ServiceRecord, ServiceState, ServicesSlice, StartupEntry, StartupImpact, StartupSlice,
    UserSessionProcess, UserSessionRecord, UserSessionState, UsersRowProjection, UsersSlice,
};
pub use time::Timestamp100Ns;
pub use update::{
    InstallKind, PreparedUpdate, SemVer, UPDATE_MANIFEST_SCHEMA_VERSION, UpdateArtifact,
    UpdateDownloadProgress, UpdateInfo, UpdateManifest, UpdateState,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_arithmetic_and_conversions() {
        let t1 = Timestamp100Ns::new(25_000_000); // 2.5s
        let t2 = Timestamp100Ns::new(10_000_000); // 1.0s

        let diff = t1.saturating_sub(t2);
        assert_eq!(diff.as_raw(), 15_000_000);
        assert_eq!(diff.as_millis(), 1_500);
        assert!((diff.as_secs_f64() - 1.5).abs() < 1e-12);

        // Saturates at 0 when subtracting a later timestamp.
        assert_eq!(t2.saturating_sub(t1), Timestamp100Ns(0));
        assert_eq!(Timestamp100Ns(9_999).as_millis(), 0);
        assert_eq!(Timestamp100Ns(10_000).as_millis(), 1);
    }

    #[test]
    fn process_key_ordering_and_parent_validation() {
        let a = ProcessKey::new(100, 1_000);
        let b = ProcessKey::new(100, 2_000);
        let c = ProcessKey::new(200, 1_500);

        // Lexicographical ordering: pid first, then create_time_100ns.
        assert!(a < b);
        assert!(b < c);
        assert_ne!(a, b);

        // Parent validation guards against PID reuse and self-parenting.
        assert!(a.is_valid_parent_of(c));
        assert!(!b.is_valid_parent_of(c)); // parent created AFTER child (reused PID)
        assert!(!a.is_valid_parent_of(a)); // self cannot be own parent
        assert!(!a.is_valid_parent_of(b)); // same PID cannot be parent of recycled PID
    }

    #[test]
    fn history_ring_push_wraparound_and_f32_conversion() {
        let mut ring = HistoryRing::<4>::new();
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.latest(), None);
        assert_eq!(ring.iter_ordered().collect::<Vec<_>>(), Vec::<u16>::new());

        ring.push(100);
        ring.push(250);
        assert!(!ring.is_empty());
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.latest(), Some(250));
        assert_eq!(ring.iter_ordered().collect::<Vec<_>>(), vec![100, 250]);

        // Clamp values > 1000 permille and test wraparound past capacity 4.
        ring.push(500);
        ring.push(1250); // clamped to 1000
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.latest(), Some(1000));
        assert_eq!(
            ring.iter_ordered().collect::<Vec<_>>(),
            vec![100, 250, 500, 1000]
        );

        ring.push(750);
        ring.push(0);
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.latest(), Some(0));
        assert_eq!(
            ring.iter_ordered().collect::<Vec<_>>(),
            vec![500, 1000, 750, 0]
        );
        assert_eq!(ring.to_vec_f32(), vec![50.0, 100.0, 75.0, 0.0]);

        // Verify Copy semantics.
        let copy = ring;
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(copy.len(), 4);
    }

    #[test]
    fn throughput_ring_push_wraparound_and_max_value() {
        let mut ring = ThroughputRing::<4>::new();
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.latest(), None);
        assert_eq!(ring.max_value(), 0);
        assert_eq!(ring.to_vec(), Vec::<u64>::new());

        ring.push(1_000);
        ring.push(5_000_000_000);
        assert!(!ring.is_empty());
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.latest(), Some(5_000_000_000));
        assert_eq!(ring.max_value(), 5_000_000_000);
        assert_eq!(ring.iter().collect::<Vec<_>>(), vec![1_000, 5_000_000_000]);

        ring.push(250);
        ring.push(4_096);
        ring.push(2_048); // evicts 1_000
        ring.push(8_192); // evicts 5_000_000_000
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.latest(), Some(8_192));
        assert_eq!(ring.to_vec(), vec![250, 4_096, 2_048, 8_192]);
        assert_eq!(ring.max_value(), 8_192);

        let copy = ring;
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(copy.len(), 4);
    }

    #[test]
    fn cpu_affinity_mask_supports_more_than_64_cpus() {
        // Test 128 logical CPUs (2 full groups)
        let mask128 = CpuAffinityMask::all(128);
        assert_eq!(mask128.group_count(), 2);
        assert_eq!(mask128.enabled_count(), 128);
        assert!(!mask128.is_empty());
        assert!(mask128.is_enabled(0));
        assert!(mask128.is_enabled(63));
        assert!(mask128.is_enabled(64));
        assert!(mask128.is_enabled(127));
        assert!(!mask128.is_enabled(128));

        // Test 192 + 5 = 197 logical CPUs (4 groups, spills beyond inline SmallVec<[u64; 2]>)
        let mut mask197 = CpuAffinityMask::all(197);
        assert_eq!(mask197.group_count(), 4);
        assert_eq!(mask197.enabled_count(), 197);
        assert!(mask197.is_enabled(196));
        assert!(!mask197.is_enabled(197));

        assert!(mask197.set(64, false));
        assert!(mask197.set(196, false));
        assert!(!mask197.set(197, true)); // out of bounds
        assert!(!mask197.is_enabled(64));
        assert!(!mask197.is_enabled(196));
        assert_eq!(mask197.enabled_count(), 195);

        // Test empty mask and enabling specific high CPUs
        let mut empty = CpuAffinityMask::empty(96);
        assert!(empty.is_empty());
        assert_eq!(empty.enabled_count(), 0);
        assert!(empty.set(0, true));
        assert!(empty.set(70, true));
        assert!(empty.set(95, true));
        assert!(!empty.is_empty());
        assert_eq!(empty.enabled_count(), 3);
        assert!(empty.is_enabled(0));
        assert!(empty.is_enabled(70));
        assert!(empty.is_enabled(95));
        assert!(!empty.is_enabled(64));
    }

    #[test]
    fn process_hot_sample_is_copy_for_zst_ext() {
        fn assert_copy<T: Copy>() {}
        assert_copy::<ProcessHotSample<()>>();
        assert_copy::<HistoryRing<60>>();
        assert_copy::<ThroughputRing<60>>();
        assert_copy::<SystemPerfSample>();
        assert_copy::<PlatformKind>();
        assert_copy::<PlatformProfile>();
    }

    #[test]
    fn platform_profile_constants_and_defaults() {
        assert_eq!(PlatformKind::default(), PlatformKind::Unknown);
        assert_eq!(PlatformProfile::default(), PlatformProfile::UNKNOWN);
        assert_eq!(PlatformProfile::WINDOWS.kind, PlatformKind::Windows);
        assert_eq!(PlatformProfile::WINDOWS.os_name, "Windows");
        assert_eq!(PlatformProfile::LINUX.kind, PlatformKind::Linux);
        assert_eq!(PlatformProfile::LINUX.os_name, "Linux");
        assert_eq!(PlatformProfile::MACOS.kind, PlatformKind::Macos);
        assert_eq!(PlatformProfile::MACOS.os_name, "macOS");
        assert_eq!(AppSnapshot::default().platform, PlatformProfile::UNKNOWN);
    }

    #[test]
    fn process_category_system_accepts_legacy_windows_serde_alias() {
        use serde::Deserialize as _;
        use serde::de::value::{Error as ValueError, StrDeserializer};

        let sys_de: StrDeserializer<'_, ValueError> = StrDeserializer::new("System");
        assert_eq!(
            ProcessCategory::deserialize(sys_de).expect("deserialize System"),
            ProcessCategory::System
        );

        let legacy_de: StrDeserializer<'_, ValueError> = StrDeserializer::new("Windows");
        assert_eq!(
            ProcessCategory::deserialize(legacy_de).expect("deserialize legacy Windows alias"),
            ProcessCategory::System
        );

        assert_eq!(ProcessStatusFlags::KERNEL.bits(), 1 << 7);
        assert_eq!(CapabilityFlags::ALWAYS_ON_TOP.bits(), 1 << 11);
        assert_eq!(CapabilityFlags::SUSPEND_RESUME.bits(), 1 << 14);
        assert_eq!(CapabilityFlags::FILE_LOCKS.bits(), 1 << 15);
        assert_eq!(CapabilityFlags::PROCESS_SOCKETS.bits(), 1 << 16);
        assert_eq!(CapabilityFlags::ELEVATED_PROCESS_NET.bits(), 1 << 17);
        assert_eq!(CapabilityFlags::ELEVATED_PROCESS_DISK.bits(), 1 << 20);
        assert_eq!(CapabilityFlags::WINDOW_PICKER.bits(), 1 << 24);
        assert_eq!(CapabilityFlags::IO_PAGE_PRIORITY.bits(), 1 << 25);
        assert_eq!(CapabilityFlags::FORCE_CLOSE_HANDLE.bits(), 1 << 26);
        assert_eq!(CapabilityFlags::TCP_DISCONNECT.bits(), 1 << 27);
        assert_eq!(CapabilityFlags::PROCESS_INSPECTOR.bits(), 1 << 28);
        assert_eq!(CapabilityFlags::MEMORY_PURGE.bits(), 1 << 29);
        assert_eq!(CapabilityFlags::TRAY_MINI_GRAPH.bits(), 1 << 30);
        assert_eq!(CapabilityFlags::SIGNATURE_VERIFY.bits(), 1 << 31);
        assert_eq!(MonitorDomain::COUNT, 10);
        assert_eq!(MonitorDomain::ProcessNetwork.index(), 7);
        assert_eq!(MonitorDomain::Processes.index(), 8);
        assert_eq!(MonitorDomain::ProcessInspector.index(), 9);
    }

    #[test]
    fn system_informer_domain_enums_and_helpers_behave_consistently() {
        fn assert_copy<T: Copy>() {}
        assert_copy::<ProcessProtectionSigner>();
        assert_copy::<ProcessProtectionLevel>();
        assert_copy::<ProcessLifecycleState>();
        assert_copy::<IoPriority>();
        assert_copy::<PagePriority>();
        assert_copy::<SignatureStatus>();
        assert_copy::<IntegrityLevel>();
        assert_copy::<ThreadState>();
        assert_copy::<TcpConnectionState>();
        assert_copy::<MemoryPurgeKind>();
        assert_copy::<TrayMiniGraphMode>();

        // PS_PROTECTION byte decoding: low 3 bits = type (1=PPL, 2=PP), upper 4 bits = signer.
        assert_eq!(
            ProcessProtectionLevel::from_ps_protection_byte(0x00),
            ProcessProtectionLevel::None
        );
        assert!(!ProcessProtectionLevel::None.is_protected());
        assert_eq!(ProcessProtectionLevel::None.signer(), None);
        assert_eq!(ProcessProtectionLevel::None.kind_label(), None);

        let ppl_am = ProcessProtectionLevel::from_ps_protection_byte((3 << 4) | 1);
        assert_eq!(
            ppl_am,
            ProcessProtectionLevel::ProtectedLight(ProcessProtectionSigner::Antimalware)
        );
        assert!(ppl_am.is_protected());
        assert!(ppl_am.is_ppl());
        assert_eq!(ppl_am.signer(), Some(ProcessProtectionSigner::Antimalware));
        assert_eq!(ppl_am.kind_label(), Some("PPL"));

        let pp_tcb = ProcessProtectionLevel::from_ps_protection_byte((6 << 4) | 2);
        assert_eq!(
            pp_tcb,
            ProcessProtectionLevel::Protected(ProcessProtectionSigner::WinTcb)
        );
        assert!(pp_tcb.is_protected());
        assert!(!pp_tcb.is_ppl());
        assert_eq!(pp_tcb.kind_label(), Some("PP"));

        // IoPriority & PagePriority raw conversions.
        assert_eq!(IoPriority::from_raw(0), Some(IoPriority::VeryLow));
        assert_eq!(IoPriority::from_raw(2), Some(IoPriority::Normal));
        assert_eq!(IoPriority::from_raw(3), Some(IoPriority::High));
        assert_eq!(IoPriority::from_raw(4), None);
        assert_eq!(IoPriority::Normal.as_raw(), 2);

        assert_eq!(PagePriority::from_raw(0), Some(PagePriority::Lowest));
        assert_eq!(PagePriority::from_raw(1), Some(PagePriority::VeryLow));
        assert_eq!(PagePriority::from_raw(5), Some(PagePriority::Normal));
        assert_eq!(PagePriority::from_raw(6), None);
        assert_eq!(PagePriority::Normal.as_raw(), 5);

        // SignatureStatus & ThreadState & TcpConnectionState.
        assert!(SignatureStatus::Verified.is_verified());
        assert!(!SignatureStatus::Unsigned.is_verified());
        assert_eq!(ThreadState::from_kthread_state(5), ThreadState::Waiting);
        assert_eq!(ThreadState::from_kthread_state(99), ThreadState::Unknown);

        assert_eq!(
            TcpConnectionState::from_mib_state(5),
            TcpConnectionState::Established
        );
        assert_eq!(TcpConnectionState::Established.as_str(), "ESTABLISHED");
        assert!(TcpConnectionState::Established.can_disconnect());
        assert!(!TcpConnectionState::Listen.can_disconnect());
        assert!(!TcpConnectionState::Udp.can_disconnect());

        let estab = ProcessSocketRecord {
            protocol: SocketProtocol::Tcp,
            local_addr: std::sync::Arc::from("127.0.0.1"),
            local_port: 50000,
            remote_addr: Some(std::sync::Arc::from("93.184.216.34")),
            remote_port: Some(443),
            state: std::sync::Arc::from("ESTABLISHED"),
            pid: 42,
        };
        assert_eq!(estab.tcp_state(), TcpConnectionState::Established);
        assert!(estab.can_disconnect());

        let listener = ProcessSocketRecord {
            protocol: SocketProtocol::Tcp,
            local_addr: std::sync::Arc::from("0.0.0.0"),
            local_port: 80,
            remote_addr: None,
            remote_port: None,
            state: std::sync::Arc::from("LISTEN"),
            pid: 42,
        };
        assert_eq!(listener.tcp_state(), TcpConnectionState::Listen);
        assert!(!listener.can_disconnect());

        // ProcessRule defaults & action check.
        let mut rule = ProcessRule::default();
        assert!(rule.enabled);
        assert!(!rule.has_actions());
        rule.io_priority = Some(IoPriority::Low);
        assert!(rule.has_actions());

        // SystemPerfSample interrupt/DPC fields remain Copy & Default.
        let perf = SystemPerfSample::default();
        assert_eq!(perf.cpu_interrupt_permille, 0);
        assert_eq!(perf.cpu_dpc_permille, 0);
        assert_eq!(perf.interrupts_per_sec, 0);
        assert_eq!(perf.dpc_rate, 0);
    }

    #[test]
    fn history_and_throughput_rings_handle_gap_sentinels_without_breaking_copy_or_max() {
        let mut h = HistoryRing::<4>::new();
        h.push(250);
        h.push_gap();
        h.push(1500); // clamped to 1000
        assert!(HistoryRing::<4>::is_gap(HistoryRing::<4>::GAP_SENTINEL));
        assert!(!HistoryRing::<4>::is_gap(1000));
        assert_eq!(h.to_vec_f32(), vec![25.0, 0.0, 100.0]);
        assert_eq!(h.to_vec_opt_f32(), vec![Some(25.0), None, Some(100.0)]);
        assert_eq!(
            std::mem::size_of::<HistoryRing<60>>(),
            60 * std::mem::size_of::<u16>() + 2 * std::mem::size_of::<usize>()
        );

        let mut t = ThroughputRing::<4>::new();
        t.push_gap();
        assert_eq!(t.max_value(), 0);
        t.push(1024);
        t.push_gap();
        t.push(4096);
        assert!(ThroughputRing::<4>::is_gap(
            ThroughputRing::<4>::GAP_SENTINEL
        ));
        assert_eq!(t.max_value(), 4096);
        assert_eq!(t.to_vec_opt(), vec![None, Some(1024), None, Some(4096)]);
        // Real push of u64::MAX must clamp so it never collides with GAP_SENTINEL.
        t.push(u64::MAX);
        assert!(!ThroughputRing::<4>::is_gap(t.latest().unwrap()));
        assert_eq!(t.latest(), Some(u64::MAX - 1));
    }

    #[test]
    fn accent_color_preference_hex_parsing_and_serde_roundtrip() {
        use serde::Deserialize as _;
        use serde::de::value::{Error as ValueError, StrDeserializer};

        assert_eq!(
            AccentColorPreference::default(),
            AccentColorPreference::System
        );
        assert!(AccentColorPreference::System.is_system());
        assert_eq!(AccentColorPreference::System.rgb(), None);
        assert_eq!(AccentColorPreference::System.to_hex(), None);

        let custom = AccentColorPreference::custom(0x1D, 0xC5, 0xF4);
        assert!(!custom.is_system());
        assert_eq!(custom.rgb(), Some((0x1D, 0xC5, 0xF4)));
        assert_eq!(custom.to_hex().as_deref(), Some("#1DC5F4"));
        assert_eq!(
            AccentColorPreference::format_hex(0x00, 0x78, 0xD4),
            "#0078D4"
        );

        assert_eq!(
            AccentColorPreference::parse_hex("#0078d4"),
            Some((0x00, 0x78, 0xD4))
        );
        assert_eq!(
            AccentColorPreference::parse_hex("  1dc5f4 "),
            Some((0x1D, 0xC5, 0xF4))
        );
        assert_eq!(
            AccentColorPreference::parse_hex("#3af"),
            Some((0x33, 0xAA, 0xFF))
        );
        assert_eq!(AccentColorPreference::parse_hex("#12345"), None);
        assert_eq!(AccentColorPreference::parse_hex("#GGGGGG"), None);
        assert_eq!(AccentColorPreference::parse_hex("非hex"), None);

        let sys_de: StrDeserializer<'_, ValueError> = StrDeserializer::new("system");
        assert_eq!(
            AccentColorPreference::deserialize(sys_de).expect("deserialize system"),
            AccentColorPreference::System
        );

        let hex_de: StrDeserializer<'_, ValueError> = StrDeserializer::new("#8764b8");
        assert_eq!(
            AccentColorPreference::deserialize(hex_de).expect("deserialize hex"),
            AccentColorPreference::custom(0x87, 0x64, 0xB8)
        );

        let bad_de: StrDeserializer<'_, ValueError> = StrDeserializer::new("not-a-color");
        assert!(AccentColorPreference::deserialize(bad_de).is_err());
    }
}
