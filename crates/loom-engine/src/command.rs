//! Engine commands, structured outcomes, and event feedback channels.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crossbeam_channel::Sender;
use loom_pal_api::PalError;
use loom_types::{
    AdminStartupStatus, AppHistorySortColumn, BackgroundPerfSampling, CpuAffinityMask,
    DetailsSortColumn, DetailsViewMode, FileLockHolder, IoPriority, LaunchAtStartupStatus,
    MemoryPurgeKind, PagePriority, ProcessKey, ProcessPriority, ProcessRule, ProcessSocketRecord,
    ProcessSortColumn, ProcessViewMode, RefreshSpeed, RunTaskRequest, ServicesSortColumn,
    SortDirection, StartupSortColumn, TaskManagerReplacementStatus, TreeKillReport,
    UsersSortColumn, WaitChainNode, WindowPickResult,
};
use parking_lot::Mutex;
use thiserror::Error;

use crate::wake::SnapshotWakeSignal;

/// Commands dispatched from UI slices or headless callers into [`crate::EngineCoordinator`].
#[derive(Debug, Clone)]
pub enum EngineCommand {
    /// Updates the fast-lane periodic sampling cadence.
    SetRefreshSpeed(RefreshSpeed),
    /// Updates the background performance-only sampling cadence while dormant in the system tray.
    SetBackgroundPerfSampling(BackgroundPerfSampling),
    /// Updates the global case-insensitive search query applied to process/details projections.
    SetSearchQuery(String),
    /// Switches the Processes view between grouped sections and parent-child tree mode.
    SetProcessViewMode(ProcessViewMode),
    /// Updates the sort column and direction of the Processes view.
    SetProcessSort {
        /// Column to sort by.
        column: ProcessSortColumn,
        /// Ascending or descending direction.
        direction: SortDirection,
    },
    /// Toggles the expanded/collapsed state of a row in the Processes view.
    ToggleProcessExpanded(ProcessKey),
    /// Switches the Details view between flat table and parent-child tree mode.
    SetDetailsViewMode(DetailsViewMode),
    /// Updates the sort column and direction of the Details view.
    SetDetailsSort {
        /// Column to sort by.
        column: DetailsSortColumn,
        /// Ascending or descending direction.
        direction: SortDirection,
    },
    /// Toggles the expanded/collapsed state of a row in the Details tree view.
    ToggleDetailsExpanded(ProcessKey),
    /// Updates the sort column and direction of the Services view.
    SetServicesSort {
        /// Column to sort by.
        column: ServicesSortColumn,
        /// Ascending or descending direction.
        direction: SortDirection,
    },
    /// Updates or clears the optional hosting process ID filter of the Services view.
    SetServicesFilterPid(Option<u32>),
    /// Updates the sort column and direction of the Startup Applications view.
    SetStartupSort {
        /// Column to sort by.
        column: StartupSortColumn,
        /// Ascending or descending direction.
        direction: SortDirection,
    },
    /// Updates the sort column and direction of the Users view.
    SetUsersSort {
        /// Column to sort by.
        column: UsersSortColumn,
        /// Ascending or descending direction.
        direction: SortDirection,
    },
    /// Toggles the expanded/collapsed state of a user session row in the Users view.
    ToggleUserSessionExpanded(u32),
    /// Updates the sort column and direction of the App History view.
    SetAppHistorySort {
        /// Column to sort by.
        column: AppHistorySortColumn,
        /// Ascending or descending direction.
        direction: SortDirection,
    },
    /// Enters or exits window dormancy (minimized / closed to tray) to suspend fast-lane ticks.
    SetWindowDormant(bool),
    /// Releases non-essential cached tables, inactive domain lists, and excess scratch capacity
    /// while deeply dormant in the system tray (no-op if no longer dormant).
    TrimDormantMemory,
    /// Freezes or unfreezes displayed [`ProcessKey`] row order in the Processes view while live metrics keep updating.
    SetProcessOrderFreeze(bool),
    /// Freezes or unfreezes displayed [`ProcessKey`] row order in the Details view while live metrics keep updating.
    SetDetailsOrderFreeze(bool),
    /// Freezes or unfreezes displayed session and child-process row order in the Users view while live metrics keep updating.
    SetUsersOrderFreeze(bool),
    /// Freezes or unfreezes displayed application row order in the App History view while cumulative usage keeps updating.
    SetAppHistoryOrderFreeze(bool),
    /// Temporarily pauses snapshot updates without altering `RefreshSpeed`.
    SetTempFreeze(bool),
    /// Triggers an immediate sampling and projection pass even when paused.
    ForceRefresh,
    /// Launches a new process via [`loom_pal_api::SystemOperator::run_new_task`].
    RunNewTask(RunTaskRequest),
    /// Terminates a single process verified by [`ProcessKey`].
    TerminateProcess(ProcessKey),
    /// Computes bottom-up kill order from the latest verified tree and terminates the process tree.
    TerminateProcessTree(ProcessKey),
    /// Suspends all threads of a non-critical process verified by [`ProcessKey`].
    SuspendProcess(ProcessKey),
    /// Resumes all threads of a previously suspended process verified by [`ProcessKey`].
    ResumeProcess(ProcessKey),
    /// Safely restarts the desktop shell / file explorer (e.g., `explorer.exe`) on the slow lane.
    RestartExplorer,
    /// Queries processes holding open file or directory locks on `path` on the slow lane.
    FindFileLocks {
        /// Target file or directory path to inspect.
        path: PathBuf,
    },
    /// Enables or disables attributing `msedgewebview2.exe` processes under their host app group.
    SetWebView2HostGrouping(bool),
    /// Enables or disables advisory in-memory resource leak warnings on process rows.
    SetShowLeakWarnings(bool),
    /// Adds an executable path or image name to the leak-warning ignore list.
    IgnoreLeakPath(String),
    /// Hides or shows core Windows system processes (except interactive shell tools) in process lists.
    SetHideSystemProcesses(bool),
    /// Enables or disables Efficiency Mode (`EcoQoS`) for a process.
    SetEfficiencyMode {
        /// Target process lifecycle key.
        key: ProcessKey,
        /// Desired Efficiency Mode state.
        enabled: bool,
    },
    /// Changes the scheduling priority class of a process.
    SetPriority {
        /// Target process lifecycle key.
        key: ProcessKey,
        /// Target priority class.
        priority: ProcessPriority,
    },
    /// Queries the current multi-group CPU affinity mask of a process.
    GetAffinity(ProcessKey),
    /// Applies a new multi-group CPU affinity mask to a process.
    SetAffinity {
        /// Target process lifecycle key.
        key: ProcessKey,
        /// Target CPU affinity mask.
        mask: CpuAffinityMask,
    },
    /// Enables or disables UAC virtualization for a process.
    SetUacVirtualization {
        /// Target process lifecycle key.
        key: ProcessKey,
        /// Desired UAC virtualization state.
        enabled: bool,
    },
    /// Inspects the cross-process wait chain / deadlock graph for a process on the slow lane.
    AnalyzeWaitChain(ProcessKey),
    /// Streams a cancellable process memory minidump to `dest` on the slow lane.
    WriteMiniDump {
        /// Target process lifecycle key.
        key: ProcessKey,
        /// Destination `.DMP` file path.
        dest: PathBuf,
        /// Shared cancellation flag polled during dump streaming.
        cancel: Arc<AtomicBool>,
    },
    /// Launches the OS-configured JIT debugger attached to a process on the slow lane.
    AttachDebugger(ProcessKey),
    /// Opens the native OS executable file picker on the slow lane.
    BrowseExecutable,
    /// Opens the OS file explorer and selects `PathBuf`.
    OpenFileLocation(PathBuf),
    /// Opens the native OS properties dialog for `PathBuf`.
    ShowFileProperties(PathBuf),
    /// Opens the user's browser searching online for the supplied query.
    SearchOnline(String),
    /// Relaunches Loom elevated and restores the given route identifier.
    RelaunchElevated(String),
    /// Starts an OS system service identified by its internal name.
    StartService(String),
    /// Stops an OS system service identified by its internal name.
    StopService(String),
    /// Restarts an OS system service identified by its internal name.
    RestartService(String),
    /// Launches the native OS services management console (e.g., `services.msc`).
    OpenServicesConsole,
    /// Enables or disables a registered startup application entry by its stable ID.
    SetStartupEnabled {
        /// Stable startup entry identifier from [`loom_types::StartupEntry::id`].
        id: String,
        /// Desired enabled state.
        enabled: bool,
    },
    /// Disconnects the logged-in OS user session identified by `session_id`.
    DisconnectSession(u32),
    /// Clears persisted and live in-memory cumulative application usage history.
    ClearAppHistory,
    /// Queries the read-only status of OS-level system Task Manager replacement on the slow lane.
    QueryTaskManagerReplacement,
    /// Enables or restores OS-level system Task Manager replacement on the slow lane.
    SetTaskManagerReplacement(bool),
    /// Launches the built-in OS Task Manager directly (bypassing replacement) on the slow lane.
    OpenNativeTaskManager,
    /// Queries the read-only status of persistent administrator startup on the slow lane.
    QueryAdminStartup,
    /// Enables or disables persistent administrator startup on the slow lane.
    SetAdminStartup(bool),
    /// Queries the read-only status of silent launch at OS sign-in on the slow lane.
    QueryLaunchAtStartup,
    /// Enables or disables silent launch at OS sign-in on the slow lane.
    SetLaunchAtStartup(bool),
    /// Enables or disables transient New/Terminated process lifecycle highlighting.
    SetHighlightProcessLifecycle(bool),
    /// Replaces the active per-executable process policy rules (does not retroactively apply
    /// to processes already running prior to this update; use [`Self::ReapplyProcessRules`] for that).
    SetProcessRules(Vec<ProcessRule>),
    /// Re-evaluates active process policy rules against all currently live processes.
    ReapplyProcessRules,
    /// Sets or clears the target process for the lease-gated Process Inspector slice.
    SetInspectedProcess(Option<ProcessKey>),
    /// Explicitly refreshes the lease-gated Process Inspector slice for the active target.
    RefreshProcessInspector {
        /// When `true`, also re-queries loaded modules and open file handles.
        include_modules_and_files: bool,
    },
    /// Changes the I/O scheduling priority of a process on the slow lane.
    SetIoPriority {
        /// Target process lifecycle key.
        key: ProcessKey,
        /// Target I/O priority.
        priority: IoPriority,
    },
    /// Changes the memory page priority of a process on the slow lane.
    SetPagePriority {
        /// Target process lifecycle key.
        key: ProcessKey,
        /// Target memory page priority.
        priority: PagePriority,
    },
    /// Gracefully requests a process's top-level windows to close asynchronously on the slow lane.
    CloseProcessWindow(ProcessKey),
    /// Terminates and relaunches a process using its cached executable path and command line on the slow lane.
    RestartProcess(ProcessKey),
    /// Force-closes a single remote handle held by `pid` on the slow lane.
    ForceCloseHandle {
        /// Numeric process ID holding the handle.
        pid: u32,
        /// OS handle value to close.
        handle_value: usize,
    },
    /// Terminates a single TCP connection by its 4-tuple on the slow lane.
    CloseTcpConnection {
        /// Local IP address string.
        local_addr: String,
        /// Local TCP port.
        local_port: u16,
        /// Remote IP address string.
        remote_addr: String,
        /// Remote TCP port.
        remote_port: u16,
    },
    /// Suspends a single OS thread by numeric thread ID on the slow lane.
    SuspendThread(u32),
    /// Resumes a single OS thread by numeric thread ID on the slow lane.
    ResumeThread(u32),
    /// Executes an on-demand OS memory list purge on the slow lane.
    PurgeMemoryList(MemoryPurgeKind),
    /// Identifies the desktop window under the cursor on the slow lane and resolves its owning [`ProcessKey`].
    PickWindowAtCursor,
    /// Computes the local SHA-256 hex digest of `path` on the slow lane, keyed by `request_id`.
    ComputeFileSha256 {
        /// Caller-assigned request identifier echoed in [`CommandSuccess::FileSha256`].
        request_id: u64,
        /// Filesystem path of the file to hash.
        path: PathBuf,
    },
    /// Queries full-state TCP/UDP network connections (optionally filtered by PID) on the slow lane.
    ListNetworkConnections {
        /// Optional owning process ID filter (`None` lists all connections).
        pid_filter: Option<u32>,
    },
    /// Requests a clean shutdown of the engine coordinator threads.
    Shutdown,
}

/// Tag identifying which [`EngineCommand`] produced a [`CommandEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandKind {
    /// [`EngineCommand::SetRefreshSpeed`]
    SetRefreshSpeed,
    /// [`EngineCommand::SetBackgroundPerfSampling`]
    SetBackgroundPerfSampling,
    /// [`EngineCommand::SetSearchQuery`]
    SetSearchQuery,
    /// [`EngineCommand::SetProcessViewMode`]
    SetProcessViewMode,
    /// [`EngineCommand::SetProcessSort`]
    SetProcessSort,
    /// [`EngineCommand::ToggleProcessExpanded`]
    ToggleProcessExpanded,
    /// [`EngineCommand::SetDetailsViewMode`]
    SetDetailsViewMode,
    /// [`EngineCommand::SetDetailsSort`]
    SetDetailsSort,
    /// [`EngineCommand::ToggleDetailsExpanded`]
    ToggleDetailsExpanded,
    /// [`EngineCommand::SetServicesSort`]
    SetServicesSort,
    /// [`EngineCommand::SetServicesFilterPid`]
    SetServicesFilterPid,
    /// [`EngineCommand::SetStartupSort`]
    SetStartupSort,
    /// [`EngineCommand::SetUsersSort`]
    SetUsersSort,
    /// [`EngineCommand::ToggleUserSessionExpanded`]
    ToggleUserSessionExpanded,
    /// [`EngineCommand::SetAppHistorySort`]
    SetAppHistorySort,
    /// [`EngineCommand::SetWindowDormant`]
    SetWindowDormant,
    /// [`EngineCommand::TrimDormantMemory`]
    TrimDormantMemory,
    /// [`EngineCommand::SetProcessOrderFreeze`]
    SetProcessOrderFreeze,
    /// [`EngineCommand::SetDetailsOrderFreeze`]
    SetDetailsOrderFreeze,
    /// [`EngineCommand::SetUsersOrderFreeze`]
    SetUsersOrderFreeze,
    /// [`EngineCommand::SetAppHistoryOrderFreeze`]
    SetAppHistoryOrderFreeze,
    /// [`EngineCommand::SetTempFreeze`]
    SetTempFreeze,
    /// [`EngineCommand::ForceRefresh`]
    ForceRefresh,
    /// [`EngineCommand::RunNewTask`]
    RunNewTask,
    /// [`EngineCommand::TerminateProcess`]
    TerminateProcess,
    /// [`EngineCommand::TerminateProcessTree`]
    TerminateProcessTree,
    /// [`EngineCommand::SuspendProcess`]
    SuspendProcess,
    /// [`EngineCommand::ResumeProcess`]
    ResumeProcess,
    /// [`EngineCommand::RestartExplorer`]
    RestartExplorer,
    /// [`EngineCommand::FindFileLocks`]
    FindFileLocks,
    /// [`EngineCommand::SetWebView2HostGrouping`]
    SetWebView2HostGrouping,
    /// [`EngineCommand::SetShowLeakWarnings`]
    SetShowLeakWarnings,
    /// [`EngineCommand::IgnoreLeakPath`]
    IgnoreLeakPath,
    /// [`EngineCommand::SetHideSystemProcesses`]
    SetHideSystemProcesses,
    /// [`EngineCommand::SetEfficiencyMode`]
    SetEfficiencyMode,
    /// [`EngineCommand::SetPriority`]
    SetPriority,
    /// [`EngineCommand::GetAffinity`]
    GetAffinity,
    /// [`EngineCommand::SetAffinity`]
    SetAffinity,
    /// [`EngineCommand::SetUacVirtualization`]
    SetUacVirtualization,
    /// [`EngineCommand::AnalyzeWaitChain`]
    AnalyzeWaitChain,
    /// [`EngineCommand::WriteMiniDump`]
    WriteMiniDump,
    /// [`EngineCommand::AttachDebugger`]
    AttachDebugger,
    /// [`EngineCommand::BrowseExecutable`]
    BrowseExecutable,
    /// [`EngineCommand::OpenFileLocation`]
    OpenFileLocation,
    /// [`EngineCommand::ShowFileProperties`]
    ShowFileProperties,
    /// [`EngineCommand::SearchOnline`]
    SearchOnline,
    /// [`EngineCommand::RelaunchElevated`]
    RelaunchElevated,
    /// [`EngineCommand::StartService`]
    StartService,
    /// [`EngineCommand::StopService`]
    StopService,
    /// [`EngineCommand::RestartService`]
    RestartService,
    /// [`EngineCommand::OpenServicesConsole`]
    OpenServicesConsole,
    /// [`EngineCommand::SetStartupEnabled`]
    SetStartupEnabled,
    /// [`EngineCommand::DisconnectSession`]
    DisconnectSession,
    /// [`EngineCommand::ClearAppHistory`]
    ClearAppHistory,
    /// [`EngineCommand::QueryTaskManagerReplacement`]
    QueryTaskManagerReplacement,
    /// [`EngineCommand::SetTaskManagerReplacement`]
    SetTaskManagerReplacement,
    /// [`EngineCommand::OpenNativeTaskManager`]
    OpenNativeTaskManager,
    /// [`EngineCommand::QueryAdminStartup`]
    QueryAdminStartup,
    /// [`EngineCommand::SetAdminStartup`]
    SetAdminStartup,
    /// [`EngineCommand::QueryLaunchAtStartup`]
    QueryLaunchAtStartup,
    /// [`EngineCommand::SetLaunchAtStartup`]
    SetLaunchAtStartup,
    /// [`EngineCommand::SetHighlightProcessLifecycle`]
    SetHighlightProcessLifecycle,
    /// [`EngineCommand::SetProcessRules`]
    SetProcessRules,
    /// [`EngineCommand::ReapplyProcessRules`]
    ReapplyProcessRules,
    /// [`EngineCommand::SetInspectedProcess`]
    SetInspectedProcess,
    /// [`EngineCommand::RefreshProcessInspector`]
    RefreshProcessInspector,
    /// [`EngineCommand::SetIoPriority`]
    SetIoPriority,
    /// [`EngineCommand::SetPagePriority`]
    SetPagePriority,
    /// [`EngineCommand::CloseProcessWindow`]
    CloseProcessWindow,
    /// [`EngineCommand::RestartProcess`]
    RestartProcess,
    /// [`EngineCommand::ForceCloseHandle`]
    ForceCloseHandle,
    /// [`EngineCommand::CloseTcpConnection`]
    CloseTcpConnection,
    /// [`EngineCommand::SuspendThread`]
    SuspendThread,
    /// [`EngineCommand::ResumeThread`]
    ResumeThread,
    /// [`EngineCommand::PurgeMemoryList`]
    PurgeMemoryList,
    /// [`EngineCommand::PickWindowAtCursor`]
    PickWindowAtCursor,
    /// [`EngineCommand::ComputeFileSha256`]
    ComputeFileSha256,
    /// [`EngineCommand::ListNetworkConnections`]
    ListNetworkConnections,
    /// [`EngineCommand::Shutdown`]
    Shutdown,
}

impl EngineCommand {
    /// Returns the lightweight [`CommandKind`] tag for this command.
    #[inline]
    pub const fn kind(&self) -> CommandKind {
        match self {
            Self::SetRefreshSpeed(_) => CommandKind::SetRefreshSpeed,
            Self::SetBackgroundPerfSampling(_) => CommandKind::SetBackgroundPerfSampling,
            Self::SetSearchQuery(_) => CommandKind::SetSearchQuery,
            Self::SetProcessViewMode(_) => CommandKind::SetProcessViewMode,
            Self::SetProcessSort { .. } => CommandKind::SetProcessSort,
            Self::ToggleProcessExpanded(_) => CommandKind::ToggleProcessExpanded,
            Self::SetDetailsViewMode(_) => CommandKind::SetDetailsViewMode,
            Self::SetDetailsSort { .. } => CommandKind::SetDetailsSort,
            Self::ToggleDetailsExpanded(_) => CommandKind::ToggleDetailsExpanded,
            Self::SetServicesSort { .. } => CommandKind::SetServicesSort,
            Self::SetServicesFilterPid(_) => CommandKind::SetServicesFilterPid,
            Self::SetStartupSort { .. } => CommandKind::SetStartupSort,
            Self::SetUsersSort { .. } => CommandKind::SetUsersSort,
            Self::ToggleUserSessionExpanded(_) => CommandKind::ToggleUserSessionExpanded,
            Self::SetAppHistorySort { .. } => CommandKind::SetAppHistorySort,
            Self::SetWindowDormant(_) => CommandKind::SetWindowDormant,
            Self::TrimDormantMemory => CommandKind::TrimDormantMemory,
            Self::SetProcessOrderFreeze(_) => CommandKind::SetProcessOrderFreeze,
            Self::SetDetailsOrderFreeze(_) => CommandKind::SetDetailsOrderFreeze,
            Self::SetUsersOrderFreeze(_) => CommandKind::SetUsersOrderFreeze,
            Self::SetAppHistoryOrderFreeze(_) => CommandKind::SetAppHistoryOrderFreeze,
            Self::SetTempFreeze(_) => CommandKind::SetTempFreeze,
            Self::ForceRefresh => CommandKind::ForceRefresh,
            Self::RunNewTask(_) => CommandKind::RunNewTask,
            Self::TerminateProcess(_) => CommandKind::TerminateProcess,
            Self::TerminateProcessTree(_) => CommandKind::TerminateProcessTree,
            Self::SuspendProcess(_) => CommandKind::SuspendProcess,
            Self::ResumeProcess(_) => CommandKind::ResumeProcess,
            Self::RestartExplorer => CommandKind::RestartExplorer,
            Self::FindFileLocks { .. } => CommandKind::FindFileLocks,
            Self::SetWebView2HostGrouping(_) => CommandKind::SetWebView2HostGrouping,
            Self::SetShowLeakWarnings(_) => CommandKind::SetShowLeakWarnings,
            Self::IgnoreLeakPath(_) => CommandKind::IgnoreLeakPath,
            Self::SetHideSystemProcesses(_) => CommandKind::SetHideSystemProcesses,
            Self::SetEfficiencyMode { .. } => CommandKind::SetEfficiencyMode,
            Self::SetPriority { .. } => CommandKind::SetPriority,
            Self::GetAffinity(_) => CommandKind::GetAffinity,
            Self::SetAffinity { .. } => CommandKind::SetAffinity,
            Self::SetUacVirtualization { .. } => CommandKind::SetUacVirtualization,
            Self::AnalyzeWaitChain(_) => CommandKind::AnalyzeWaitChain,
            Self::WriteMiniDump { .. } => CommandKind::WriteMiniDump,
            Self::AttachDebugger(_) => CommandKind::AttachDebugger,
            Self::BrowseExecutable => CommandKind::BrowseExecutable,
            Self::OpenFileLocation(_) => CommandKind::OpenFileLocation,
            Self::ShowFileProperties(_) => CommandKind::ShowFileProperties,
            Self::SearchOnline(_) => CommandKind::SearchOnline,
            Self::RelaunchElevated(_) => CommandKind::RelaunchElevated,
            Self::StartService(_) => CommandKind::StartService,
            Self::StopService(_) => CommandKind::StopService,
            Self::RestartService(_) => CommandKind::RestartService,
            Self::OpenServicesConsole => CommandKind::OpenServicesConsole,
            Self::SetStartupEnabled { .. } => CommandKind::SetStartupEnabled,
            Self::DisconnectSession(_) => CommandKind::DisconnectSession,
            Self::ClearAppHistory => CommandKind::ClearAppHistory,
            Self::QueryTaskManagerReplacement => CommandKind::QueryTaskManagerReplacement,
            Self::SetTaskManagerReplacement(_) => CommandKind::SetTaskManagerReplacement,
            Self::OpenNativeTaskManager => CommandKind::OpenNativeTaskManager,
            Self::QueryAdminStartup => CommandKind::QueryAdminStartup,
            Self::SetAdminStartup(_) => CommandKind::SetAdminStartup,
            Self::QueryLaunchAtStartup => CommandKind::QueryLaunchAtStartup,
            Self::SetLaunchAtStartup(_) => CommandKind::SetLaunchAtStartup,
            Self::SetHighlightProcessLifecycle(_) => CommandKind::SetHighlightProcessLifecycle,
            Self::SetProcessRules(_) => CommandKind::SetProcessRules,
            Self::ReapplyProcessRules => CommandKind::ReapplyProcessRules,
            Self::SetInspectedProcess(_) => CommandKind::SetInspectedProcess,
            Self::RefreshProcessInspector { .. } => CommandKind::RefreshProcessInspector,
            Self::SetIoPriority { .. } => CommandKind::SetIoPriority,
            Self::SetPagePriority { .. } => CommandKind::SetPagePriority,
            Self::CloseProcessWindow(_) => CommandKind::CloseProcessWindow,
            Self::RestartProcess(_) => CommandKind::RestartProcess,
            Self::ForceCloseHandle { .. } => CommandKind::ForceCloseHandle,
            Self::CloseTcpConnection { .. } => CommandKind::CloseTcpConnection,
            Self::SuspendThread(_) => CommandKind::SuspendThread,
            Self::ResumeThread(_) => CommandKind::ResumeThread,
            Self::PurgeMemoryList(_) => CommandKind::PurgeMemoryList,
            Self::PickWindowAtCursor => CommandKind::PickWindowAtCursor,
            Self::ComputeFileSha256 { .. } => CommandKind::ComputeFileSha256,
            Self::ListNetworkConnections { .. } => CommandKind::ListNetworkConnections,
            Self::Shutdown => CommandKind::Shutdown,
        }
    }
}

/// Result of [`EngineCommand::PickWindowAtCursor`] pairing the raw OS window pick
/// with its resolved live [`ProcessKey`] for direct UI navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedWindow {
    /// Raw OS window metadata returned by [`loom_pal_api::SystemOperator::pick_window_at_cursor`].
    pub window: WindowPickResult,
    /// Live [`ProcessKey`] matching [`WindowPickResult::pid`] in the latest process sample, if found.
    pub process_key: Option<ProcessKey>,
}

/// Successful payload returned by an executed [`EngineCommand`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSuccess {
    /// Command completed without an additional return value.
    Ack,
    /// [`EngineCommand::RunNewTask`] launched a new process (with optional PID).
    TaskLaunched {
        /// Spawned OS process identifier, when reported by the backend.
        pid: Option<u32>,
    },
    /// [`EngineCommand::TerminateProcessTree`] completed with per-process outcomes.
    ProcessTreeTerminated(TreeKillReport),
    /// [`EngineCommand::GetAffinity`] returned the target process's CPU affinity mask.
    Affinity(CpuAffinityMask),
    /// [`EngineCommand::AnalyzeWaitChain`] returned the inspected wait-chain tree roots.
    WaitChain(Vec<WaitChainNode>),
    /// [`EngineCommand::WriteMiniDump`] completed and wrote the dump file at the returned path.
    MiniDumpWritten(PathBuf),
    /// [`EngineCommand::BrowseExecutable`] completed with an optional selected file path.
    FilePicked(Option<PathBuf>),
    /// [`EngineCommand::FindFileLocks`] returned all processes/services locking the queried path.
    FileLocks(Vec<FileLockHolder>),
    /// [`EngineCommand::QueryTaskManagerReplacement`] or [`EngineCommand::SetTaskManagerReplacement`]
    /// returned the verified OS Task Manager replacement status.
    TaskManagerReplacementStatus(TaskManagerReplacementStatus),
    /// [`EngineCommand::QueryAdminStartup`] or [`EngineCommand::SetAdminStartup`]
    /// returned the verified persistent administrator startup status.
    AdminStartupStatus(AdminStartupStatus),
    /// [`EngineCommand::QueryLaunchAtStartup`] or [`EngineCommand::SetLaunchAtStartup`]
    /// returned the verified silent launch-at-startup status.
    LaunchAtStartupStatus(LaunchAtStartupStatus),
    /// [`EngineCommand::PickWindowAtCursor`] resolved the desktop window under the cursor.
    WindowPicked(Option<PickedWindow>),
    /// [`EngineCommand::ComputeFileSha256`] computed the local SHA-256 hex digest.
    FileSha256 {
        /// Request identifier echoed from [`EngineCommand::ComputeFileSha256`].
        request_id: u64,
        /// Hashed filesystem path.
        path: PathBuf,
        /// Lowercase hexadecimal SHA-256 digest.
        sha256: String,
    },
    /// [`EngineCommand::ListNetworkConnections`] returned full-state TCP/UDP connections.
    NetworkConnections(Vec<ProcessSocketRecord>),
}

/// Structured outcome of executing an [`EngineCommand`].
#[derive(Debug, Clone)]
pub enum CommandOutcome {
    /// Command succeeded with payload.
    Ok(CommandSuccess),
    /// Command failed with a structured [`PalError`] (wrapped in `Arc` for fanout).
    Err(Arc<PalError>),
}

impl CommandOutcome {
    /// Wraps a [`PalError`] into [`Self::Err`].
    #[inline]
    pub fn err(error: PalError) -> Self {
        Self::Err(Arc::new(error))
    }

    /// Returns `true` if the command succeeded.
    #[inline]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok(_))
    }

    /// Returns `true` if the command failed with [`PalError::ElevationRequired`].
    #[inline]
    pub fn is_elevation_required(&self) -> bool {
        matches!(self, Self::Err(err) if matches!(err.as_ref(), PalError::ElevationRequired))
    }

    /// Returns the success payload if [`Self::Ok`].
    #[inline]
    pub fn as_ok(&self) -> Option<&CommandSuccess> {
        match self {
            Self::Ok(ok) => Some(ok),
            Self::Err(_) => None,
        }
    }

    /// Returns a reference to the underlying [`PalError`] if [`Self::Err`].
    #[inline]
    pub fn as_error(&self) -> Option<&PalError> {
        match self {
            Self::Ok(_) => None,
            Self::Err(err) => Some(err.as_ref()),
        }
    }
}

/// Event emitted when an [`EngineCommand`] completes on the fast or slow lane.
#[derive(Debug, Clone)]
pub struct CommandEvent {
    /// Kind of command that completed.
    pub kind: CommandKind,
    /// Optional process target associated with this command.
    pub target: Option<ProcessKey>,
    /// Structured result (`Ok` or [`PalError`]).
    pub outcome: CommandOutcome,
}

impl CommandEvent {
    /// Creates a new [`CommandEvent`].
    #[inline]
    pub fn new(kind: CommandKind, target: Option<ProcessKey>, outcome: CommandOutcome) -> Self {
        Self {
            kind,
            target,
            outcome,
        }
    }

    /// Returns `true` if the command succeeded.
    #[inline]
    pub const fn is_ok(&self) -> bool {
        self.outcome.is_ok()
    }

    /// Returns `true` if the command failed with [`PalError::ElevationRequired`].
    #[inline]
    pub fn is_elevation_required(&self) -> bool {
        self.outcome.is_elevation_required()
    }

    /// Returns a reference to the underlying [`PalError`], if any.
    #[inline]
    pub fn error(&self) -> Option<&PalError> {
        self.outcome.as_error()
    }
}

/// Errors returned when submitting an [`EngineCommand`] to [`crate::EngineCoordinator`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EngineCommandError {
    /// The bounded command queue is currently full.
    #[error("engine command queue is full")]
    QueueFull,
    /// The engine coordinator has already shut down and disconnected its command channel.
    #[error("engine coordinator has shut down")]
    Disconnected,
}

/// Internal command envelope pairing an [`EngineCommand`] with an optional oneshot reply channel.
#[derive(Debug)]
pub(crate) struct CommandEnvelope {
    pub command: EngineCommand,
    pub reply: Option<Sender<CommandEvent>>,
}

/// Multi-subscriber event fanout bus for [`CommandEvent`] notifications.
#[derive(Debug, Default)]
pub(crate) struct EventBus {
    subscribers: Mutex<Vec<Sender<CommandEvent>>>,
    wake_signal: Option<SnapshotWakeSignal>,
}

impl EventBus {
    pub(crate) fn with_wake_signal(wake_signal: SnapshotWakeSignal) -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
            wake_signal: Some(wake_signal),
        }
    }

    pub(crate) fn subscribe(&self, capacity: usize) -> crossbeam_channel::Receiver<CommandEvent> {
        let (tx, rx) = crossbeam_channel::bounded(capacity.max(16));
        self.subscribers.lock().push(tx);
        rx
    }

    pub(crate) fn emit(&self, event: CommandEvent, reply: Option<Sender<CommandEvent>>) {
        if let Some(reply_tx) = reply {
            let _ = reply_tx.try_send(event.clone());
        }
        let mut subs = self.subscribers.lock();
        subs.retain(|tx| match tx.try_send(event.clone()) {
            Ok(()) | Err(crossbeam_channel::TrySendError::Full(_)) => true,
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
        });
        drop(subs);
        if let Some(ref wake) = self.wake_signal {
            wake.notify();
        }
    }
}
