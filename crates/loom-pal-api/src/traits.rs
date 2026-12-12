//! Zero-cost static-dispatch Platform Abstraction Layer (PAL) trait contracts.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use loom_types::{
    AdminStartupStatus, AppHistoryRecord, CapabilityFlags, CpuAffinityMask, DiskDeviceSample,
    ExeStaticAsset, FileLockHolder, HardwareStaticInfo, IoPriority, LaunchAtStartupStatus,
    MemoryPurgeKind, PagePriority, PlatformProfile, ProcessColdMeta, ProcessKey, ProcessModuleInfo,
    ProcessPriority, ProcessSecurityInfo, ProcessSocketRecord, ProcessThreadInfo, RunTaskRequest,
    ServiceRecord, StartupEntry, TaskManagerReplacementState, TaskManagerReplacementStatus,
    Timestamp100Ns, TreeKillReport, UserSessionRecord, WaitChainNode, WindowPickResult,
};

use crate::{PalError, PerfSampleScratch, ProcessSampleScratch};

/// Root compile-time monomorphized contract implemented by each OS backend.
///
/// The engine (`EngineCoordinator<B: PlatformBackend>`) binds to a concrete backend
/// statically via `loom-pal`'s `#[cfg(target_os)]` type alias, avoiding dynamic
/// dispatch (`dyn Trait`) and boxed futures on hot paths.
pub trait PlatformBackend: Send + Sync + 'static {
    /// Platform-specific compact per-process extension payload (`()` for zero overhead).
    type ProcessExt: Copy + Default + Send + Sync + 'static;

    /// Fast-lane pure-memory kernel sampler running on the dedicated sampling thread.
    type FastSampler: FastSystemSampler<Ext = Self::ProcessExt>;

    /// Slow-lane bulkhead metadata prober for disk/Shell/PE/IOCTL queries.
    type SlowProber: SlowMetadataProber;

    /// On-demand system service controller.
    type ServiceMgr: ServiceManager;

    /// On-demand startup applications manager.
    type StartupMgr: StartupManager;

    /// On-demand user sessions manager.
    type SessionMgr: SessionManager;

    /// On-demand application resource history reader.
    type HistoryReader: AppHistoryReader;

    /// System process control, diagnostics, and elevation operator.
    type Operator: SystemOperator;

    /// Static platform identity profile advertised by this backend.
    const PLATFORM: PlatformProfile;

    /// Compile-time capability bitmask advertised by this backend.
    const CAPABILITIES: CapabilityFlags;

    /// Boosts the current Loom process priority early during startup so the UI
    /// remains responsive under 100% CPU contention.
    fn boost_self_priority();

    /// Transitions the current Loom process into or out of low-power background mode
    /// (e.g., Windows `NORMAL_PRIORITY_CLASS` + `EcoQoS` while deeply dormant in the tray,
    /// restoring `HIGH_PRIORITY_CLASS` on wake).
    fn set_self_background_mode(_background: bool) {}

    /// Hints the OS memory manager to trim idle physical pages from Loom's working set
    /// while deeply dormant in the system tray.
    fn trim_self_working_set() {}

    /// Toggles native always-on-top z-order for Loom's primary application window.
    fn set_main_window_always_on_top(_enabled: bool) {}

    /// Returns `true` when Loom's primary native window is currently minimized.
    fn is_main_window_minimized() -> bool {
        false
    }

    /// Hides Loom's primary native window (`SW_HIDE`) without destroying its surface,
    /// enabling instant shallow-dormancy wakeup. Returns `true` when the window was hidden.
    fn hide_main_window() -> bool {
        false
    }

    /// Restores Loom's primary native window (if minimized or hidden) and brings it to foreground focus.
    fn restore_and_focus_main_window() {}

    /// Reads the operating system's active accent color as `(r, g, b)`, if available.
    fn system_accent_color() -> Option<(u8, u8, u8)> {
        None
    }

    /// Returns the preferred filename extension (without leading dot) for process memory dumps.
    fn default_minidump_extension() -> &'static str {
        "dmp"
    }

    /// Initializes the platform backend and any lightweight static hardware caches.
    fn initialize() -> Result<Self, PalError>
    where
        Self: Sized;

    /// Creates a fast-lane sampler instance owned by the dedicated fast sampling thread.
    fn create_fast_sampler(&self) -> Result<Self::FastSampler, PalError>;

    /// Creates a slow-lane metadata prober instance for the slow-lane bulkhead pool.
    fn create_slow_prober(&self) -> Result<Self::SlowProber, PalError>;

    /// Returns a shared reference to the service manager.
    fn service_manager(&self) -> &Self::ServiceMgr;

    /// Returns a shared reference to the startup applications manager.
    fn startup_manager(&self) -> &Self::StartupMgr;

    /// Returns a shared reference to the user session manager.
    fn session_manager(&self) -> &Self::SessionMgr;

    /// Returns a shared reference to the application history reader.
    fn history_reader(&self) -> &Self::HistoryReader;

    /// Returns a shared reference to the system control operator.
    fn operator(&self) -> &Self::Operator;
}

/// Fast-lane kernel sampling contract (sub-millisecond, pure-memory calls only).
///
/// Implementations must never perform blocking disk I/O, network requests, WMI/PDH
/// calls, or cross-process synchronous window messaging.
pub trait FastSystemSampler: Send {
    /// Platform-specific compact extension payload stored inline in [`loom_types::ProcessHotSample`].
    type Ext: Copy + Default + Send + Sync + 'static;

    /// Captures a complete process snapshot into `scratch` and returns the sample timestamp.
    fn sample_processes(
        &mut self,
        scratch: &mut ProcessSampleScratch<Self::Ext>,
    ) -> Result<Timestamp100Ns, PalError>;

    /// Captures system-wide hardware performance counters into `scratch` and returns the timestamp.
    fn sample_performance(
        &mut self,
        scratch: &mut PerfSampleScratch,
    ) -> Result<Timestamp100Ns, PalError>;

    /// Enables or disables optional elevated per-process network byte attribution.
    fn set_per_process_network_enabled(&mut self, _enabled: bool) {}

    /// Enables or disables optional elevated per-process physical disk I/O attribution.
    fn set_per_process_disk_enabled(&mut self, _enabled: bool) {}

    /// Returns `true` when per-process `disk_read_bytes`/`disk_write_bytes` reflect physical
    /// storage I/O (rather than total process I/O including IPC pipes and cached transfers).
    fn is_per_process_disk_physical(&self) -> bool {
        true
    }

    /// Enables or disables per-process GPU telemetry during [`Self::sample_processes`].
    ///
    /// Newly created samplers default to enabled. Coordinators may temporarily disable
    /// per-process GPU queries on Tick 0 so the initial boot snapshot publishes immediately
    /// before cold GPU adapter discovery and per-process kernel queries run on Tick 1.
    fn set_per_process_gpu_enabled(&mut self, _enabled: bool) {}

    /// Releases or shrinks over-grown reusable scratch buffers while the engine is deeply
    /// dormant in the system tray.
    fn trim_dormant_buffers(&mut self) {}
}

/// Slow-lane bulkhead metadata prober for operations that may touch disk or Shell APIs.
///
/// Executed exclusively on the bounded slow-lane worker pool with timeout / circuit-breaker
/// protection so unresponsive drives or remote paths never stall the fast lane or UI.
pub trait SlowMetadataProber: Send + Sync {
    /// Resolves infrequently changing metadata (exe path, command line, user, arch, UAC)
    /// for a live process validated by `key`.
    fn probe_process(&self, key: ProcessKey) -> Result<ProcessColdMeta, PalError>;

    /// Extracts path-level static binary metadata (publisher, description, DPI-matched RGBA icon)
    /// for `exe_path`, bypassing deep I/O for UNC / network-mapped drives.
    fn probe_exe_asset(&self, exe_path: &str) -> Result<ExeStaticAsset, PalError>;

    /// Probes static CPU brand/topology/cache metadata and SMBIOS physical memory hardware info.
    ///
    /// Executed once on demand on the slow-lane bulkhead pool when `MonitorDomain::Performance`
    /// is leased.
    fn probe_hardware_static_info(&self) -> Result<HardwareStaticInfo, PalError> {
        Ok(HardwareStaticInfo::default())
    }

    /// Probes physical disk devices (`0..N`) for active time, throughput, average response
    /// latency, and media metadata behind per-device circuit-breaker isolation.
    fn probe_disk_performance(&self) -> Result<Vec<DiskDeviceSample>, PalError> {
        Ok(Vec::new())
    }

    /// Lists currently listening TCP and UDP socket endpoints across all processes.
    fn list_listening_ports(&self) -> Result<Vec<ProcessSocketRecord>, PalError> {
        Ok(Vec::new())
    }

    /// Lists active TCP and UDP network connections across all states (`LISTEN`, `ESTABLISHED`,
    /// `TIME_WAIT`, etc.), optionally filtered to a single process ID.
    fn list_network_connections(
        &self,
        _pid_filter: Option<u32>,
    ) -> Result<Vec<ProcessSocketRecord>, PalError> {
        Ok(Vec::new())
    }

    /// Computes the lowercase hexadecimal SHA-256 hash of the local file at `path`.
    fn compute_file_sha256(&self, _path: &str) -> Result<String, PalError> {
        Err(PalError::Unsupported(
            "file SHA-256 hashing is not supported on this platform",
        ))
    }

    /// Probes detailed security, token, protection, priority, and Authenticode signature metadata
    /// for the on-demand Process Inspector.
    fn probe_process_security(&self, _key: ProcessKey) -> Result<ProcessSecurityInfo, PalError> {
        Err(PalError::Unsupported(
            "process security inspection is not supported on this platform",
        ))
    }

    /// Lists live OS threads belonging to the verified process `key`.
    fn list_process_threads(&self, _key: ProcessKey) -> Result<Vec<ProcessThreadInfo>, PalError> {
        Err(PalError::Unsupported(
            "process thread enumeration is not supported on this platform",
        ))
    }

    /// Lists executable modules and shared libraries loaded inside the verified process `key`.
    fn list_process_modules(&self, _key: ProcessKey) -> Result<Vec<ProcessModuleInfo>, PalError> {
        Err(PalError::Unsupported(
            "process module enumeration is not supported on this platform",
        ))
    }

    /// Lists open file handles currently held by the verified process `key`.
    fn list_process_open_files(&self, _key: ProcessKey) -> Result<Vec<FileLockHolder>, PalError> {
        Err(PalError::Unsupported(
            "process open file enumeration is not supported on this platform",
        ))
    }
}

/// On-demand system service enumeration and lifecycle control contract.
pub trait ServiceManager: Send + Sync {
    /// Enumerates all system services visible to the current user.
    fn list_services(&self) -> Result<Vec<ServiceRecord>, PalError>;

    /// Starts the service identified by `name`.
    fn start_service(&self, name: &str) -> Result<(), PalError>;

    /// Stops the service identified by `name`.
    fn stop_service(&self, name: &str) -> Result<(), PalError>;

    /// Restarts the service identified by `name`.
    fn restart_service(&self, name: &str) -> Result<(), PalError>;

    /// Launches the native OS services management console (e.g., `services.msc`).
    fn open_services_console(&self) -> Result<(), PalError>;
}

/// On-demand startup applications enumeration and toggle contract.
pub trait StartupManager: Send + Sync {
    /// Returns `(last_bios_time_ms, startup_entries)`.
    fn list_startup_entries(&self) -> Result<(Option<u64>, Vec<StartupEntry>), PalError>;

    /// Enables or disables the startup entry identified by `id`.
    fn set_startup_enabled(&self, id: &str, enabled: bool) -> Result<(), PalError>;
}

/// On-demand OS user session enumeration and management contract.
pub trait SessionManager: Send + Sync {
    /// Lists active and disconnected user sessions.
    fn list_sessions(&self) -> Result<Vec<UserSessionRecord>, PalError>;

    /// Disconnects the user session identified by `session_id`.
    fn disconnect_session(&self, session_id: u32) -> Result<(), PalError>;
}

/// On-demand cumulative application resource history reader contract.
pub trait AppHistoryReader: Send + Sync {
    /// Returns `(since_epoch_secs, records)`.
    fn read_history(&self) -> Result<(Option<u64>, Vec<AppHistoryRecord>), PalError>;

    /// Clears accumulated application usage history.
    fn clear_history(&self) -> Result<(), PalError>;

    /// Atomically persists `(since_epoch_secs, records)` to the backing history store.
    fn save_history(
        &self,
        _since_epoch_secs: u64,
        _records: &[AppHistoryRecord],
    ) -> Result<(), PalError> {
        Ok(())
    }
}

/// Process control, diagnostics, shell integration, and elevation contract.
///
/// Operations denied due to insufficient privilege must return
/// [`PalError::ElevationRequired`] so the UI can offer an on-demand UAC elevation prompt.
pub trait SystemOperator: Send + Sync {
    /// Launches a new task/process, returning the spawned PID when available.
    fn run_new_task(&self, req: &RunTaskRequest) -> Result<Option<u32>, PalError>;

    /// Terminates a single process after verifying its [`ProcessKey`] identity.
    fn terminate_process(&self, key: ProcessKey) -> Result<(), PalError>;

    /// Terminates an ordered slice of process keys (typically bottom-up leaves-to-root).
    fn terminate_process_tree(&self, targets: &[ProcessKey]) -> Result<TreeKillReport, PalError>;

    /// Enables or disables Efficiency Mode (`EcoQoS`) for `key`.
    fn set_efficiency_mode(&self, key: ProcessKey, enabled: bool) -> Result<(), PalError>;

    /// Sets the scheduling priority class of `key`.
    fn set_priority(&self, key: ProcessKey, priority: ProcessPriority) -> Result<(), PalError>;

    /// Queries the current CPU affinity mask of `key`.
    fn get_affinity(&self, key: ProcessKey) -> Result<CpuAffinityMask, PalError>;

    /// Applies a new CPU affinity mask to `key`.
    fn set_affinity(&self, key: ProcessKey, mask: &CpuAffinityMask) -> Result<(), PalError>;

    /// Enables or disables UAC virtualization for `key`.
    fn set_uac_virtualization(&self, key: ProcessKey, enabled: bool) -> Result<(), PalError>;

    /// Inspects the cross-process wait chain / deadlock graph for `key`.
    fn analyze_wait_chain(&self, key: ProcessKey) -> Result<Vec<WaitChainNode>, PalError>;

    /// Streams a process memory minidump to `dest`, checking `cancel` periodically.
    fn write_minidump(
        &self,
        key: ProcessKey,
        dest: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), PalError>;

    /// Launches the OS-configured JIT debugger attached to `key`.
    fn attach_debugger(&self, _key: ProcessKey) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "attach debugger is not supported on this platform",
        ))
    }

    /// Suspends all threads of a non-critical process verified by `key`.
    fn suspend_process(&self, _key: ProcessKey) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "suspend process is not supported on this platform",
        ))
    }

    /// Resumes all threads of a previously suspended process verified by `key`.
    fn resume_process(&self, _key: ProcessKey) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "resume process is not supported on this platform",
        ))
    }

    /// Safely restarts the desktop shell / file explorer (e.g., `explorer.exe`).
    fn restart_explorer(&self) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "restart explorer is not supported on this platform",
        ))
    }

    /// Queries processes currently holding open file or directory locks on `path`.
    fn find_file_locks(&self, _path: &Path) -> Result<Vec<FileLockHolder>, PalError> {
        Err(PalError::Unsupported(
            "file lock finder is not supported on this platform",
        ))
    }

    /// Queries the top-level window and owning process currently beneath the OS pointer cursor.
    fn pick_window_at_cursor(&self) -> Result<Option<WindowPickResult>, PalError> {
        Err(PalError::Unsupported(
            "window picker is not supported on this platform",
        ))
    }

    /// Requests graceful asynchronous closure of `key`'s primary window (e.g., `PostMessageW(WM_CLOSE)`).
    ///
    /// Implementations must never block synchronously on hung target windows.
    fn close_process_window(&self, _key: ProcessKey) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "graceful window close is not supported on this platform",
        ))
    }

    /// Terminates `key` and relaunches it using `exe_path` and `command_line`.
    fn restart_process(
        &self,
        _key: ProcessKey,
        _exe_path: &str,
        _command_line: &str,
    ) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "restart process is not supported on this platform",
        ))
    }

    /// Sets the I/O scheduling priority hint of `key`.
    fn set_io_priority(&self, _key: ProcessKey, _priority: IoPriority) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "setting process I/O priority is not supported on this platform",
        ))
    }

    /// Sets the memory page priority of `key`.
    fn set_page_priority(&self, _key: ProcessKey, _priority: PagePriority) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "setting process page priority is not supported on this platform",
        ))
    }

    /// Forcibly closes kernel handle `handle_value` inside process `pid`
    /// (e.g., `DuplicateHandle(..., DUPLICATE_CLOSE_SOURCE)`).
    fn force_close_handle(&self, _pid: u32, _handle_value: usize) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "force-closing remote handles is not supported on this platform",
        ))
    }

    /// Terminates an active TCP connection matching the 4-tuple (e.g., `SetTcpEntry(MIB_TCP_STATE_DELETE_TCB)`).
    fn close_tcp_connection(
        &self,
        _local_addr: &str,
        _local_port: u16,
        _remote_addr: &str,
        _remote_port: u16,
    ) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "closing TCP connections is not supported on this platform",
        ))
    }

    /// Suspends an individual OS thread identified by `tid`.
    fn suspend_thread(&self, _tid: u32) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "suspending individual threads is not supported on this platform",
        ))
    }

    /// Resumes a previously suspended OS thread identified by `tid`.
    fn resume_thread(&self, _tid: u32) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "resuming individual threads is not supported on this platform",
        ))
    }

    /// Performs an explicit, user-triggered OS memory list purge operation.
    fn purge_memory_list(&self, _kind: MemoryPurgeKind) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "memory list purge is not supported on this platform",
        ))
    }

    /// Queries the current read-only status of OS-level system Task Manager replacement.
    fn task_manager_replacement_status(&self) -> Result<TaskManagerReplacementStatus, PalError> {
        Ok(TaskManagerReplacementStatus {
            state: TaskManagerReplacementState::Unsupported,
            can_enable: false,
            can_restore: false,
            conflict_detail: None,
            recovery_path: None,
            unprotected_path: false,
        })
    }

    /// Enables or restores OS-level system Task Manager replacement (e.g., Windows IFEO).
    fn set_task_manager_replacement(
        &self,
        _enabled: bool,
    ) -> Result<TaskManagerReplacementStatus, PalError> {
        Err(PalError::Unsupported(
            "system task manager replacement is not supported on this platform",
        ))
    }

    /// Launches the OS built-in Task Manager directly, bypassing any active replacement entry.
    fn open_native_task_manager(&self) -> Result<(), PalError> {
        Err(PalError::Unsupported(
            "opening native task manager is not supported on this platform",
        ))
    }

    /// Queries the current read-only status of persistent administrator startup.
    fn admin_startup_status(&self) -> Result<AdminStartupStatus, PalError> {
        Ok(AdminStartupStatus::default())
    }

    /// Enables or disables persistent administrator startup (e.g., Windows Task Scheduler).
    fn set_admin_startup(&self, _enabled: bool) -> Result<AdminStartupStatus, PalError> {
        Err(PalError::Unsupported(
            "persistent administrator startup is not supported on this platform",
        ))
    }

    /// Queries the current read-only status of launching Loom silently at OS sign-in.
    fn launch_at_startup_status(&self) -> Result<LaunchAtStartupStatus, PalError> {
        Ok(LaunchAtStartupStatus::default())
    }

    /// Enables or disables launching Loom silently in the background at OS sign-in.
    fn set_launch_at_startup(&self, _enabled: bool) -> Result<LaunchAtStartupStatus, PalError> {
        Err(PalError::Unsupported(
            "launch at startup is not supported on this platform",
        ))
    }

    /// Relaunches Loom with elevated privileges and instructs the new instance
    /// to restore `restore_route`.
    fn relaunch_self_elevated(&self, restore_route: &str) -> Result<(), PalError>;

    /// Opens the OS file explorer and selects `path`.
    fn open_file_location(&self, path: &Path) -> Result<(), PalError>;

    /// Opens the native OS properties dialog for `path`.
    fn show_file_properties(&self, path: &Path) -> Result<(), PalError>;

    /// Opens the user's default browser searching online for `query`.
    fn search_online(&self, query: &str) -> Result<(), PalError>;

    /// Opens a native executable file picker dialog for the "Run new task" flow.
    fn browse_executable(&self) -> Result<Option<PathBuf>, PalError>;

    /// Returns `true` if the current Loom process is running with elevated privileges.
    fn is_elevated(&self) -> bool;

    /// Returns the number of logical CPUs on the host machine.
    fn logical_cpu_count(&self) -> u32;
}
