//! On-demand Process Inspector domain snapshots and sub-records.
//!
//! All inspector data is gathered strictly on demand while a
//! [`crate::MonitorDomain::ProcessInspector`] RAII lease is held.

use std::sync::Arc;

use crate::{
    FileLockHolder, IntegrityLevel, IoPriority, PagePriority, ProcessKey, ProcessProtectionLevel,
    ProcessSocketRecord, SignatureStatus, ThreadState, Timestamp100Ns,
};

/// Security, token, priority, protection, and Authenticode summary for a single process.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessSecurityInfo {
    /// Token mandatory integrity level (Untrusted through System/Protected).
    pub integrity_level: IntegrityLevel,
    /// OS kernel process protection level (None / PPL / Protected Process).
    pub protection: ProcessProtectionLevel,
    /// Whether the process runs inside an AppContainer sandbox.
    pub is_app_container: bool,
    /// Optional packaged application identity (e.g., MSIX/UWP Package Family Name).
    pub package_family_name: Option<Arc<str>>,
    /// Whether the process token is elevated (`None` if access to the token was denied).
    pub is_elevated: Option<bool>,
    /// Current I/O scheduling priority hint, if readable.
    pub io_priority: Option<IoPriority>,
    /// Current memory page priority, if readable.
    pub page_priority: Option<PagePriority>,
    /// Offline Authenticode / catalog signature verification status for the executable.
    pub signature_status: SignatureStatus,
    /// Verified certificate subject / signer display name, if signed.
    pub signer_name: Option<Arc<str>>,
}

/// Telemetry and scheduling metadata for a single OS thread inside an inspected process.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessThreadInfo {
    /// Operating-system numeric thread identifier.
    pub tid: u32,
    /// Current kernel thread scheduler state.
    pub state: ThreadState,
    /// Platform-specific wait reason code (e.g., Windows `KWAIT_REASON`).
    pub wait_reason: u32,
    /// Dynamic current scheduling priority.
    pub priority: i32,
    /// Base scheduling priority.
    pub base_priority: i32,
    /// Cumulative CPU time (kernel + user) in 100-nanosecond ticks.
    pub cpu_time_100ns: u64,
    /// Cumulative processor cycle counter delta or total cycles.
    pub cycle_time: u64,
    /// Instantaneous CPU utilization in permille (`0..=1000`).
    pub cpu_permille: u16,
    /// Thread entry / start virtual address (`0` if unavailable).
    pub start_address: u64,
}

/// Loaded executable module or shared library mapped inside an inspected process.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessModuleInfo {
    /// Module file name (e.g., `"ntdll.dll"`).
    pub name: Arc<str>,
    /// Full filesystem path to the loaded module image.
    pub path: Arc<str>,
    /// Base virtual memory address where the module is mapped.
    pub base_address: u64,
    /// Mapped image size in bytes.
    pub size_bytes: u64,
    /// Optional binary file description from version resources.
    pub description: Option<Arc<str>>,
    /// Optional binary publisher / company name from version resources or signature.
    pub publisher: Option<Arc<str>>,
}

/// Aggregated on-demand snapshot backing the 4-tab Process Inspector view.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessInspectorSnapshot {
    /// Composite process lifecycle key being inspected.
    pub key: ProcessKey,
    /// General security, token, priority, protection, and signature details.
    pub security: ProcessSecurityInfo,
    /// Live threads currently belonging to the process.
    pub threads: Vec<ProcessThreadInfo>,
    /// Active TCP/UDP network connections owned by the process.
    pub connections: Vec<ProcessSocketRecord>,
    /// Loaded modules / shared libraries mapped into the process.
    pub modules: Vec<ProcessModuleInfo>,
    /// Open file handles held by the process.
    pub open_files: Vec<FileLockHolder>,
}

/// Load state of a single Process Inspector section (tab data source).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InspectorSectionState {
    /// The section has not been fetched yet (or was released with its lease).
    #[default]
    NotLoaded,
    /// The section data was fetched successfully and is current.
    Loaded,
    /// The active platform backend does not support this section.
    Unsupported,
    /// Access to the target process was denied (elevation may be required).
    AccessDenied,
    /// Fetching the section failed for another reason (e.g., process exited, timeout).
    Failed,
}

impl InspectorSectionState {
    /// Returns `true` if the section holds freshly loaded data.
    #[inline]
    pub const fn is_loaded(self) -> bool {
        matches!(self, Self::Loaded)
    }
}

/// Published snapshot slice for the on-demand Process Inspector.
///
/// Populated strictly while a [`crate::MonitorDomain::ProcessInspector`] lease is held
/// and an inspection target is set; reset to [`Default`] when the lease is released.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessInspectorSlice {
    /// Monotonic revision number of this slice.
    pub revision: u64,
    /// Timestamp of the most recent section refresh.
    pub timestamp: Timestamp100Ns,
    /// Currently inspected process (`None` when nothing is inspected).
    pub target: Option<ProcessKey>,
    /// Whether the inspected process has exited (polling stops; last data is retained).
    pub target_exited: bool,
    /// Aggregated inspector data for [`Self::target`].
    pub data: ProcessInspectorSnapshot,
    /// Load state of [`ProcessInspectorSnapshot::security`].
    pub security_state: InspectorSectionState,
    /// Load state of [`ProcessInspectorSnapshot::threads`].
    pub threads_state: InspectorSectionState,
    /// Load state of [`ProcessInspectorSnapshot::connections`].
    pub connections_state: InspectorSectionState,
    /// Load state of [`ProcessInspectorSnapshot::modules`].
    pub modules_state: InspectorSectionState,
    /// Load state of [`ProcessInspectorSnapshot::open_files`].
    pub open_files_state: InspectorSectionState,
}
