//! Fast-lane delta computation and pre-sorted, pre-filtered snapshot projections.
//!
//! All sorting, searching, grouping, and tree flattening happen off the UI thread
//! inside [`ProjectionEngine`] using dense process indices and reused scratch
//! buffers so virtualized UI tables perform `O(1)` indexing.

mod deadband_sort;
mod details;
mod mgmt_tables;
mod performance;
mod processes;
mod state;
mod windows_groups;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_config::AppSettings;
use loom_pal_api::ProcessSampleScratch;
use loom_types::{
    AppHistorySlice, AppHistorySortColumn, DetailsRowProjection, DetailsSortColumn,
    DetailsViewMode, DiskDeviceSlice, GpuAdapterSlice, HardwareStaticInfo, HistoryRing,
    NetAdapterSlice, PlatformProfile, ProcessCategory, ProcessKey, ProcessRowKind,
    ProcessRowProjection, ProcessSocketRecord, ProcessSortColumn, ProcessStatusFlags,
    ProcessViewMode, ServicesSortColumn, SortDirection, StartupSortColumn, SystemPerfSample,
    Timestamp100Ns, UsersRowProjection, UsersSortColumn,
};

pub use deadband_sort::{
    CPU_SORT_DEADBAND_PERMILLE, GPU_SORT_DEADBAND_PERMILLE, RATE_SORT_DEADBAND_BPS,
};
use state::{
    ComputedProcess, DeltaTracker, DetailsSortSignature, LiveAppHistoryEntry, ProcSortSignature,
    ProjectionScratch, StringInterner, TerminatedGhost, effective_status_with_entry,
};

/// Default highlight duration (`2 s`) for transient `New` and `Terminated` process rows.
pub const PROCESS_LIFECYCLE_DURATION: Duration = Duration::from_secs(2);

/// Upper bound on concurrently retained `Terminated` ghost rows to bound memory under churn.
const MAX_TERMINATED_GHOSTS: usize = 256;

use crate::leaks::{LeakDetector, LeakDetectorConfig, LeakSampleInput};
use crate::slow_lane::ColdMetaCache;
use crate::tree::{FastBuildHasher, ProcessTree};

/// View filtering, grouping, sorting, freeze, and tree expansion parameters.
#[derive(Debug, Clone)]
pub struct ViewProjectionConfig {
    /// Active structured / case-insensitive search query.
    pub search_query: String,
    /// Processes view mode (`Grouped` or `Tree`).
    pub process_view_mode: ProcessViewMode,
    /// Processes table sort column.
    pub process_sort_column: ProcessSortColumn,
    /// Processes table sort direction.
    pub process_sort_direction: SortDirection,
    /// Expanded rows in the Processes view.
    pub process_expanded: HashSet<ProcessKey>,
    /// Whether Processes table row order is currently frozen in place.
    pub process_order_frozen: bool,
    /// Captured [`ProcessKey`] order honored while `process_order_frozen` is `true`.
    pub frozen_process_order: Vec<ProcessKey>,
    /// Details view mode (`Flat` or `Tree`).
    pub details_view_mode: DetailsViewMode,
    /// Details table sort column.
    pub details_sort_column: DetailsSortColumn,
    /// Details table sort direction.
    pub details_sort_direction: SortDirection,
    /// Expanded rows in the Details tree view.
    pub details_expanded: HashSet<ProcessKey>,
    /// Whether Details table row order is currently frozen in place.
    pub details_order_frozen: bool,
    /// Captured [`ProcessKey`] order honored while `details_order_frozen` is `true`.
    pub frozen_details_order: Vec<ProcessKey>,
    /// Whether sort hysteresis deadband is enabled on high-frequency metric columns (`Cpu`, `Gpu`, `Disk`, `Network`).
    pub sort_deadband_enabled: bool,
    /// Services table sort column.
    pub services_sort_column: ServicesSortColumn,
    /// Services table sort direction.
    pub services_sort_direction: SortDirection,
    /// Optional hosting PID filter for the Services view.
    pub services_filter_pid: Option<u32>,
    /// Startup Applications table sort column.
    pub startup_sort_column: StartupSortColumn,
    /// Startup Applications table sort direction.
    pub startup_sort_direction: SortDirection,
    /// Users table sort column.
    pub users_sort_column: UsersSortColumn,
    /// Users table sort direction.
    pub users_sort_direction: SortDirection,
    /// Expanded OS session IDs in the Users view.
    pub users_expanded: HashSet<u32>,
    /// Whether Users table session and child-process row order is currently frozen in place.
    pub users_order_frozen: bool,
    /// Captured OS session ID order honored while `users_order_frozen` is `true`.
    pub frozen_users_session_order: Vec<u32>,
    /// Captured child [`ProcessKey`] order honored while `users_order_frozen` is `true`.
    pub frozen_users_process_order: Vec<ProcessKey>,
    /// App History table sort column.
    pub app_history_sort_column: AppHistorySortColumn,
    /// App History table sort direction.
    pub app_history_sort_direction: SortDirection,
    /// Whether App History table row order is currently frozen in place.
    pub app_history_order_frozen: bool,
    /// Captured `app_id` order honored while `app_history_order_frozen` is `true`.
    pub frozen_app_history_order: Vec<Arc<str>>,
    /// Whether `msedgewebview2.exe` subprocesses are grouped under their host app on Windows.
    pub webview2_host_grouping: bool,
    /// Whether advisory resource-leak warnings are attached to projected rows.
    pub show_leak_warnings: bool,
    /// Case-insensitive executable paths or image names excluded from leak warnings.
    pub leak_ignored_paths: Vec<String>,
    /// Whether core OS system processes (except interactive shells) are hidden in process tables.
    pub hide_windows_system_processes: bool,
    /// Whether newly spawned (`New`) and recently exited (`Terminated`) processes are highlighted.
    pub highlight_process_lifecycle: bool,
}

impl Default for ViewProjectionConfig {
    fn default() -> Self {
        Self {
            search_query: String::new(),
            process_view_mode: ProcessViewMode::default(),
            process_sort_column: ProcessSortColumn::default(),
            process_sort_direction: SortDirection::default(),
            process_expanded: HashSet::new(),
            process_order_frozen: false,
            frozen_process_order: Vec::new(),
            details_view_mode: DetailsViewMode::default(),
            details_sort_column: DetailsSortColumn::default(),
            details_sort_direction: SortDirection::default(),
            details_expanded: HashSet::new(),
            details_order_frozen: false,
            frozen_details_order: Vec::new(),
            sort_deadband_enabled: true,
            services_sort_column: ServicesSortColumn::Name,
            services_sort_direction: SortDirection::Ascending,
            services_filter_pid: None,
            startup_sort_column: StartupSortColumn::Name,
            startup_sort_direction: SortDirection::Ascending,
            users_sort_column: UsersSortColumn::Cpu,
            users_sort_direction: SortDirection::Descending,
            users_expanded: HashSet::new(),
            users_order_frozen: false,
            frozen_users_session_order: Vec::new(),
            frozen_users_process_order: Vec::new(),
            app_history_sort_column: AppHistorySortColumn::CpuTime,
            app_history_sort_direction: SortDirection::Descending,
            app_history_order_frozen: false,
            frozen_app_history_order: Vec::new(),
            webview2_host_grouping: true,
            show_leak_warnings: true,
            leak_ignored_paths: Vec::new(),
            hide_windows_system_processes: false,
            highlight_process_lifecycle: true,
        }
    }
}

impl ViewProjectionConfig {
    /// Initializes a [`ViewProjectionConfig`] from persisted [`AppSettings`].
    pub fn from_settings(settings: &AppSettings) -> Self {
        Self {
            process_view_mode: settings.process_view_mode,
            webview2_host_grouping: settings.webview2_host_grouping,
            show_leak_warnings: settings.show_leak_warnings,
            leak_ignored_paths: settings.leak_ignored_paths.clone(),
            hide_windows_system_processes: settings.hide_windows_system_processes,
            highlight_process_lifecycle: settings.highlight_process_lifecycle,
            ..Self::default()
        }
    }

    /// Captures the current displayed [`ProcessKey`] row order from a [`loom_types::ProcessTableSlice`]
    /// and enables [`Self::process_order_frozen`].
    pub fn freeze_process_order(&mut self, rows: &[ProcessRowProjection]) {
        self.frozen_process_order.clear();
        self.frozen_process_order.extend(
            rows.iter()
                .filter(|r| r.kind == ProcessRowKind::Process)
                .map(|r| r.key),
        );
        self.process_order_frozen = true;
    }

    /// Captures the current displayed [`ProcessKey`] row order from a [`loom_types::DetailsTableSlice`]
    /// and enables [`Self::details_order_frozen`].
    pub fn freeze_details_order(&mut self, rows: &[DetailsRowProjection]) {
        self.frozen_details_order.clear();
        self.frozen_details_order.extend(rows.iter().map(|r| r.key));
        self.details_order_frozen = true;
    }

    /// Captures the current displayed session and child-process row order from a
    /// [`loom_types::UsersSlice`] and enables [`Self::users_order_frozen`].
    pub fn freeze_users_order(&mut self, rows: &[UsersRowProjection]) {
        self.frozen_users_session_order.clear();
        self.frozen_users_process_order.clear();
        for row in rows {
            match row {
                UsersRowProjection::Session { session_id, .. } => {
                    self.frozen_users_session_order.push(*session_id);
                }
                UsersRowProjection::Process { process, .. } => {
                    self.frozen_users_process_order.push(process.key);
                }
            }
        }
        self.users_order_frozen = true;
    }

    /// Captures the current displayed `app_id` row order from an [`AppHistorySlice`]
    /// and enables [`Self::app_history_order_frozen`].
    pub fn freeze_app_history_order(&mut self, slice: &AppHistorySlice) {
        self.frozen_app_history_order.clear();
        self.frozen_app_history_order.extend(
            slice
                .visible_indices
                .iter()
                .filter_map(|&idx| slice.items.get(idx))
                .map(|rec| Arc::clone(&rec.app_id)),
        );
        self.app_history_order_frozen = true;
    }
}

/// Fast-lane delta, history-ring, tree, and view-projection engine.
#[derive(Debug)]
pub struct ProjectionEngine {
    platform: PlatformProfile,
    delta_tracker: DeltaTracker,
    interner: StringInterner,
    latest_timestamp: Timestamp100Ns,
    latest_perf: SystemPerfSample,
    computed: Vec<ComputedProcess>,
    prev_computed_scratch: Vec<ComputedProcess>,
    seen_keys_scratch: HashSet<ProcessKey, FastBuildHasher>,
    prev_live_keys_scratch: HashSet<ProcessKey, FastBuildHasher>,
    lifecycle_duration_100ns: u64,
    lifecycle_tracking_enabled: bool,
    lifecycle_baseline_established: bool,
    lifecycle_new_until: HashMap<ProcessKey, Timestamp100Ns, FastBuildHasher>,
    terminated_ghosts: Vec<TerminatedGhost>,
    tree_links_scratch: Vec<(ProcessKey, u32)>,
    latest_tree: ProcessTree,
    total_cpu_permille: u16,
    total_memory_permille: u16,
    total_disk_bytes_per_sec: u64,
    total_net_bytes_per_sec: u64,
    total_gpu_permille: u16,
    disk_io_is_physical: bool,
    cpu_history: HistoryRing<60>,
    cpu_kernel_history: HistoryRing<60>,
    cpu_interrupt_history: HistoryRing<60>,
    cpu_dpc_history: HistoryRing<60>,
    mem_history: HistoryRing<60>,
    per_core_permille: Vec<u16>,
    per_core_history: Vec<HistoryRing<60>>,
    per_core_kernel_permille: Vec<u16>,
    per_core_kernel_history: Vec<HistoryRing<60>>,
    hardware_info: HardwareStaticInfo,
    disks: Vec<DiskDeviceSlice>,
    networks: Vec<NetAdapterSlice>,
    gpus: Vec<GpuAdapterSlice>,
    latest_disk_read_bps: u64,
    latest_disk_write_bps: u64,
    app_history_live: HashMap<Arc<str>, LiveAppHistoryEntry, FastBuildHasher>,
    listening_ports: HashSet<(u32, u16)>,
    leak_detector: LeakDetector,
    prev_proc_sort_signature: Option<ProcSortSignature>,
    prev_proc_deadband: HashMap<ProcessKey, (usize, u64), FastBuildHasher>,
    prev_details_sort_signature: Option<DetailsSortSignature>,
    prev_details_deadband: HashMap<ProcessKey, (usize, u64), FastBuildHasher>,
    next_deadband_scratch: HashMap<ProcessKey, (usize, u64), FastBuildHasher>,
    scratch: ProjectionScratch,
}

impl Default for ProjectionEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectionEngine {
    /// Creates a fresh [`ProjectionEngine`] with pre-sized reusable buffers
    /// and [`PlatformProfile::UNKNOWN`].
    pub fn new() -> Self {
        Self::with_platform(PlatformProfile::UNKNOWN)
    }

    /// Creates a fresh [`ProjectionEngine`] configured for `platform`.
    pub fn with_platform(platform: PlatformProfile) -> Self {
        Self::with_platform_and_leak_config(platform, LeakDetectorConfig::default())
    }

    /// Creates a fresh [`ProjectionEngine`] configured for `platform` and explicit [`LeakDetectorConfig`].
    pub fn with_platform_and_leak_config(
        platform: PlatformProfile,
        leak_config: LeakDetectorConfig,
    ) -> Self {
        Self {
            platform,
            delta_tracker: DeltaTracker::with_capacity(512),
            interner: StringInterner::default(),
            latest_timestamp: Timestamp100Ns::default(),
            latest_perf: SystemPerfSample::default(),
            computed: Vec::with_capacity(512),
            prev_computed_scratch: Vec::with_capacity(512),
            seen_keys_scratch: HashSet::with_capacity_and_hasher(512, FastBuildHasher),
            prev_live_keys_scratch: HashSet::with_capacity_and_hasher(512, FastBuildHasher),
            lifecycle_duration_100ns: duration_to_100ns(PROCESS_LIFECYCLE_DURATION),
            lifecycle_tracking_enabled: true,
            lifecycle_baseline_established: false,
            lifecycle_new_until: HashMap::with_capacity_and_hasher(64, FastBuildHasher),
            terminated_ghosts: Vec::with_capacity(32),
            tree_links_scratch: Vec::with_capacity(512),
            latest_tree: ProcessTree::default(),
            total_cpu_permille: 0,
            total_memory_permille: 0,
            total_disk_bytes_per_sec: 0,
            total_net_bytes_per_sec: 0,
            total_gpu_permille: 0,
            disk_io_is_physical: true,
            cpu_history: HistoryRing::new(),
            cpu_kernel_history: HistoryRing::new(),
            cpu_interrupt_history: HistoryRing::new(),
            cpu_dpc_history: HistoryRing::new(),
            mem_history: HistoryRing::new(),
            per_core_permille: Vec::new(),
            per_core_history: Vec::new(),
            per_core_kernel_permille: Vec::new(),
            per_core_kernel_history: Vec::new(),
            hardware_info: HardwareStaticInfo::default(),
            disks: Vec::new(),
            networks: Vec::new(),
            gpus: Vec::new(),
            latest_disk_read_bps: 0,
            latest_disk_write_bps: 0,
            app_history_live: HashMap::with_hasher(FastBuildHasher),
            listening_ports: HashSet::new(),
            leak_detector: LeakDetector::with_config(leak_config),
            prev_proc_sort_signature: None,
            prev_proc_deadband: HashMap::with_capacity_and_hasher(512, FastBuildHasher),
            prev_details_sort_signature: None,
            prev_details_deadband: HashMap::with_capacity_and_hasher(512, FastBuildHasher),
            next_deadband_scratch: HashMap::with_capacity_and_hasher(512, FastBuildHasher),
            scratch: ProjectionScratch::with_capacity(512),
        }
    }

    /// Updates whether per-process disk counters come from physical storage telemetry (e.g.,
    /// elevated Windows ETW `Microsoft-Windows-Kernel-Disk`) or total process I/O fallback,
    /// resetting per-process disk delta baselines across transitions to prevent spikes.
    pub fn set_disk_io_is_physical(&mut self, is_physical: bool) {
        if self.disk_io_is_physical != is_physical {
            self.disk_io_is_physical = is_physical;
            self.delta_tracker.reset_disk_baselines();
        }
    }

    /// Enables or disables tracking of transient `New` and `Terminated` process highlights.
    ///
    /// Disabling immediately clears any retained ghost rows and active `New` markers.
    pub fn set_lifecycle_tracking_enabled(&mut self, enabled: bool) {
        self.lifecycle_tracking_enabled = enabled;
        if !enabled {
            self.lifecycle_new_until.clear();
            self.terminated_ghosts.clear();
        }
    }

    /// Configures the highlight retention duration for `New` and `Terminated` processes.
    pub fn set_lifecycle_duration(&mut self, duration: Duration) {
        self.lifecycle_duration_100ns = duration_to_100ns(duration);
        if self.lifecycle_duration_100ns == 0 {
            self.lifecycle_new_until.clear();
            self.terminated_ghosts.clear();
        }
    }

    /// Resets the lifecycle baseline so the next sample tick establishes a fresh baseline
    /// without marking existing processes `New` or previously-seen processes `Terminated`
    /// (used on dormancy resume, pause gaps, or sampling discontinuities).
    pub fn reset_lifecycle_baseline(&mut self) {
        self.lifecycle_baseline_established = false;
        self.lifecycle_new_until.clear();
        self.terminated_ghosts.clear();
    }

    /// Returns `true` if `key` is currently retained as a `Terminated` ghost row.
    #[inline]
    pub fn is_terminated_ghost(&self, key: ProcessKey) -> bool {
        self.terminated_ghosts.iter().any(|g| g.proc.key == key)
    }

    /// Returns `true` if `key` is present in the latest live process sample.
    #[inline]
    pub fn is_live(&self, key: ProcessKey) -> bool {
        self.seen_keys_scratch.contains(&key)
    }

    /// Resolves a numeric OS `pid` to its live [`ProcessKey`] in the latest sample, if present.
    #[inline]
    pub fn resolve_pid(&self, pid: u32) -> Option<ProcessKey> {
        self.computed
            .iter()
            .filter(|p| p.key.pid == pid)
            .max_by_key(|p| p.key.create_time_100ns)
            .map(|p| p.key)
    }

    /// Iterates over all [`ProcessKey`]s whose cold metadata should be retained in cache
    /// (both live processes and active `Terminated` ghost rows).
    #[inline]
    pub fn retained_keys(&self) -> impl Iterator<Item = ProcessKey> + '_ {
        self.computed
            .iter()
            .map(|p| p.key)
            .chain(self.terminated_ghosts.iter().map(|g| g.proc.key))
    }

    /// Replaces the cached on-demand listening `(pid, local_port)` lookup set.
    pub fn set_listening_ports(&mut self, sockets: &[ProcessSocketRecord]) {
        self.listening_ports.clear();
        self.listening_ports.reserve(sockets.len());
        for sock in sockets {
            self.listening_ports.insert((sock.pid, sock.local_port));
        }
    }

    /// Clears the cached on-demand listening port set when no `:PORT` query is active.
    pub fn clear_listening_ports(&mut self) {
        self.listening_ports.clear();
    }

    /// Evaluates the pure in-memory [`LeakDetector`] at `now` when its cadence has elapsed.
    ///
    /// Returns `true` if a leak-detection evaluation pass ran.
    pub fn update_leak_detector(&mut self, now: Instant, cold_cache: &ColdMetaCache) -> bool {
        if !self.leak_detector.should_evaluate(now) {
            return false;
        }
        let Self {
            computed,
            latest_tree,
            leak_detector,
            ..
        } = self;
        let iter = computed.iter().enumerate().map(|(idx, proc)| {
            let cold_entry = cold_cache.get_entry(proc.key);
            let exe_path = cold_entry.and_then(|e| e.meta.exe_path.as_deref());
            LeakSampleInput {
                key: proc.key,
                name: &proc.name,
                exe_path,
                category: proc.category,
                status: effective_status_with_entry(proc, cold_entry, cold_cache),
                has_window: proc.window_title.is_some() || proc.category == ProcessCategory::App,
                has_live_parent: latest_tree.parent_index(idx).is_some(),
                handle_count: proc.handle_count,
                child_count: latest_tree.children_indices(idx).len() as u32,
                cpu_time_100ns: proc.cpu_time_100ns,
            }
        });
        leak_detector.update_at_iter(now, computed.len(), iter)
    }

    /// Returns the static [`PlatformProfile`] bound to this projection engine.
    #[inline]
    pub const fn platform(&self) -> PlatformProfile {
        self.platform
    }

    /// Ingests a new fast-lane process snapshot, computing per-process deltas and
    /// rebuilding the PID-reuse-safe [`ProcessTree`] in place.
    pub fn ingest_process_sample<Ext>(
        &mut self,
        timestamp: Timestamp100Ns,
        scratch: &ProcessSampleScratch<Ext>,
        fallback_logical_cpus: u32,
    ) {
        let elapsed_100ns = self.delta_tracker.begin_tick(timestamp);
        let logical_cpus = u64::from(
            scratch
                .perf
                .logical_cpu_count
                .max(fallback_logical_cpus)
                .max(1),
        );
        let mem_total_bytes = scratch.perf.mem_total_bytes;

        std::mem::swap(&mut self.computed, &mut self.prev_computed_scratch);
        self.computed.clear();
        std::mem::swap(
            &mut self.seen_keys_scratch,
            &mut self.prev_live_keys_scratch,
        );
        self.seen_keys_scratch.clear();
        self.tree_links_scratch.clear();

        let mut sum_cpu_permille: u32 = 0;
        let mut sum_disk_bps: u64 = 0;
        let mut sum_net_bps: u64 = 0;
        let mut sum_gpu_permille: u32 = 0;

        for sample in &scratch.samples {
            if !self.seen_keys_scratch.insert(sample.key) {
                continue;
            }

            let cpu_time_100ns = sample
                .kernel_time_100ns
                .saturating_add(sample.user_time_100ns);
            let disk_bytes = sample
                .disk_read_bytes
                .saturating_add(sample.disk_write_bytes);
            let net_bytes = sample.net_recv_bytes.saturating_add(sample.net_sent_bytes);

            let (
                cpu_permille,
                disk_bytes_per_sec,
                net_bytes_per_sec,
                delta_cpu_100ns,
                delta_net_bytes,
                working_set_delta_bytes,
            ) = self.delta_tracker.compute_for_process(
                sample.key,
                cpu_time_100ns,
                disk_bytes,
                net_bytes,
                sample.working_set_bytes,
                elapsed_100ns,
                logical_cpus,
            );

            let memory_permille = if mem_total_bytes > 0 {
                ((u128::from(sample.private_working_set_bytes) * 1_000)
                    / u128::from(mem_total_bytes))
                .min(1_000) as u16
            } else {
                0
            };

            if !sample.status.contains(ProcessStatusFlags::SYSTEM_IDLE) {
                sum_cpu_permille = sum_cpu_permille.saturating_add(u32::from(cpu_permille));
            }
            sum_disk_bps = sum_disk_bps.saturating_add(disk_bytes_per_sec);
            sum_net_bps = sum_net_bps.saturating_add(net_bytes_per_sec);
            sum_gpu_permille = sum_gpu_permille.saturating_add(u32::from(sample.gpu_util_permille));

            let raw_name = scratch.str_slice(sample.name_offset, sample.name_len);
            let name = self.interner.intern(raw_name);

            let raw_title = scratch.str_slice(sample.window_title_offset, sample.window_title_len);
            let window_title = if raw_title.is_empty() {
                None
            } else {
                Some(self.interner.intern(raw_title))
            };

            self.tree_links_scratch
                .push((sample.key, sample.parent_pid));
            self.computed.push(ComputedProcess {
                key: sample.key,
                session_id: sample.session_id,
                thread_count: sample.thread_count,
                handle_count: sample.handle_count,
                cpu_time_100ns,
                delta_cpu_100ns,
                cpu_permille,
                private_working_set_bytes: sample.private_working_set_bytes,
                working_set_bytes: sample.working_set_bytes,
                working_set_delta_bytes,
                commit_bytes: sample.commit_bytes,
                memory_permille,
                disk_bytes_per_sec,
                net_bytes_per_sec,
                delta_net_bytes,
                gpu_dedicated_bytes: sample.gpu_dedicated_bytes,
                gpu_shared_bytes: sample.gpu_shared_bytes,
                gpu_util_permille: sample.gpu_util_permille,
                priority: sample.priority,
                category: sample.category,
                status: sample.status,
                name,
                window_title,
            });
        }

        self.delta_tracker.finish_tick(timestamp);
        self.latest_tree.rebuild(&self.tree_links_scratch);
        self.latest_timestamp = timestamp;

        if !self.lifecycle_baseline_established {
            self.lifecycle_baseline_established = true;
            self.lifecycle_new_until.clear();
            self.terminated_ghosts.clear();
            self.prev_computed_scratch.clear();
        } else if self.lifecycle_tracking_enabled && self.lifecycle_duration_100ns > 0 {
            self.lifecycle_new_until
                .retain(|k, &mut exp| exp > timestamp && self.seen_keys_scratch.contains(k));
            self.terminated_ghosts.retain(|g| {
                g.expires_at > timestamp && !self.seen_keys_scratch.contains(&g.proc.key)
            });
            let expire_at = Timestamp100Ns::new(
                timestamp
                    .as_raw()
                    .saturating_add(self.lifecycle_duration_100ns),
            );
            for proc in &self.computed {
                if !self.prev_live_keys_scratch.contains(&proc.key) {
                    self.lifecycle_new_until.insert(proc.key, expire_at);
                }
            }
            for mut prev in self.prev_computed_scratch.drain(..) {
                if !self.seen_keys_scratch.contains(&prev.key) {
                    self.lifecycle_new_until.remove(&prev.key);
                    if self.terminated_ghosts.len() >= MAX_TERMINATED_GHOSTS {
                        self.terminated_ghosts.remove(0);
                    }
                    prev.cpu_permille = 0;
                    prev.disk_bytes_per_sec = 0;
                    prev.net_bytes_per_sec = 0;
                    prev.gpu_util_permille = 0;
                    prev.working_set_delta_bytes = 0;
                    self.terminated_ghosts.push(TerminatedGhost {
                        proc: prev,
                        expires_at: expire_at,
                    });
                }
            }
        } else {
            self.lifecycle_new_until.clear();
            self.terminated_ghosts.clear();
            self.prev_computed_scratch.clear();
        }

        self.latest_perf = scratch.perf;
        if self.latest_perf.timestamp == Timestamp100Ns::default() {
            self.latest_perf.timestamp = timestamp;
        }
        if self.latest_perf.logical_cpu_count == 0 {
            self.latest_perf.logical_cpu_count = logical_cpus as u32;
        }
        if self.latest_perf.process_count == 0 {
            self.latest_perf.process_count = self.computed.len() as u32;
        }

        self.total_cpu_permille = if scratch.perf.cpu_total_permille > 0 {
            scratch.perf.cpu_total_permille.min(1_000)
        } else {
            sum_cpu_permille.min(1_000) as u16
        };
        if self.latest_perf.cpu_total_permille == 0 {
            self.latest_perf.cpu_total_permille = self.total_cpu_permille;
        }

        self.total_memory_permille = self.latest_perf.mem_util_permille();

        if self.latest_perf.disk_read_bytes_per_sec == 0
            && self.latest_perf.disk_write_bytes_per_sec == 0
        {
            self.latest_perf.disk_read_bytes_per_sec = self.latest_disk_read_bps;
            self.latest_perf.disk_write_bytes_per_sec = self.latest_disk_write_bps;
        }
        if self.latest_perf.physical_core_count == 0 {
            self.latest_perf.physical_core_count = self.hardware_info.cpu.physical_cores;
        }
        if self.latest_perf.cpu_base_freq_mhz == 0 {
            self.latest_perf.cpu_base_freq_mhz = self.hardware_info.cpu.base_freq_mhz;
        }

        let perf_disk_bps = self
            .latest_perf
            .disk_read_bytes_per_sec
            .saturating_add(self.latest_perf.disk_write_bytes_per_sec);
        self.total_disk_bytes_per_sec = if perf_disk_bps > 0 {
            perf_disk_bps
        } else {
            sum_disk_bps
        };

        let perf_net_bps = scratch
            .perf
            .net_recv_bytes_per_sec
            .saturating_add(scratch.perf.net_sent_bytes_per_sec);
        self.total_net_bytes_per_sec = if perf_net_bps > 0 {
            perf_net_bps
        } else {
            sum_net_bps
        };

        self.total_gpu_permille = if scratch.perf.gpu_util_permille > 0 {
            scratch.perf.gpu_util_permille.min(1_000)
        } else {
            sum_gpu_permille.min(1_000) as u16
        };
    }

    /// Returns the latest verified PID-reuse-safe [`ProcessTree`].
    #[inline]
    pub fn latest_tree(&self) -> &ProcessTree {
        &self.latest_tree
    }

    /// Returns the timestamp of the most recently ingested sample.
    #[inline]
    pub fn latest_timestamp(&self) -> Timestamp100Ns {
        self.latest_timestamp
    }

    /// Iterates over the [`ProcessKey`]s of all processes in the latest sample.
    #[inline]
    pub fn live_keys(&self) -> impl Iterator<Item = ProcessKey> + '_ {
        self.computed.iter().map(|p| p.key)
    }

    /// Iterates over `(key, category, private_working_set_bytes)` for all live processes
    /// so the coordinator can prioritize slow-lane metadata probes for foreground apps first.
    #[inline]
    pub fn live_probe_candidates(
        &self,
    ) -> impl Iterator<Item = (ProcessKey, ProcessCategory, u64)> + '_ {
        self.computed
            .iter()
            .map(|p| (p.key, p.category, p.private_working_set_bytes))
    }
}

#[inline]
fn duration_to_100ns(duration: Duration) -> u64 {
    (duration.as_nanos() / 100).min(u128::from(u64::MAX)) as u64
}
