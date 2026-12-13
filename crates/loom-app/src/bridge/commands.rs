//! Typed UI command helpers dispatching [`EngineCommand`]s and persisting [`loom_config::AppSettings`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crossbeam_channel::Receiver;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Entity, Window};
use loom_config::TableColumnSetting;
use loom_engine::{CommandEvent, EngineCommand, EngineCommandError};
use loom_pal::PalError;
use loom_types::{
    AccentColorPreference, AppHistorySortColumn, BackgroundPerfSampling, CpuAffinityMask,
    DetailsSortColumn, DetailsViewMode, IoPriority, LanguagePreference, MemoryPurgeKind,
    PagePriority, PerformanceChartMode, ProcessKey, ProcessPriority, ProcessRule,
    ProcessSortColumn, ProcessViewMode, RefreshSpeed, ResourceDisplayMode, RunTaskRequest,
    ServicesSortColumn, SortDirection, StartupPage, StartupSortColumn, ThemePreference,
    TrayMiniGraphMode, UsersSortColumn,
};
use loom_ui_kit::{DEFAULT_ACCENT_RGB, apply_accent_to_theme};

use crate::bootstrap;
use crate::bridge::UiStore;
use crate::i18n;

/// Returns the operating system's current accent color, falling back to [`DEFAULT_ACCENT_RGB`].
pub(crate) fn system_accent_rgb() -> (u8, u8, u8) {
    loom_pal::window::system_accent_color().unwrap_or(DEFAULT_ACCENT_RGB)
}

/// Resolves an [`AccentColorPreference`] into a concrete sRGB `(r, g, b)` accent color.
pub(crate) fn resolve_accent_rgb(accent: AccentColorPreference) -> (u8, u8, u8) {
    accent.rgb().unwrap_or_else(system_accent_rgb)
}

/// Applies a [`ThemePreference`] (`System` / `Light` / `Dark`) and [`AccentColorPreference`]
/// to GPUI Kit immediately, returning the queried OS system accent color when `accent` tracks
/// the system accent so callers do not repeat registry/DWM queries on startup.
pub(crate) fn apply_theme(
    pref: ThemePreference,
    accent: AccentColorPreference,
    window: Option<&mut Window>,
    cx: &mut App,
) -> Option<(u8, u8, u8)> {
    match pref {
        ThemePreference::System => Theme::sync_system_appearance(window, cx),
        ThemePreference::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemePreference::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    let (accent_rgb, queried_sys) = match accent.rgb() {
        Some(custom) => (custom, None),
        None => {
            let sys = system_accent_rgb();
            (sys, Some(sys))
        }
    };
    Theme::update(cx, |theme| {
        apply_accent_to_theme(theme, accent_rgb);
    });
    queried_sys
}

/// Ergonomic namespace of typed UI command & preference mutation helpers.
pub(crate) struct UiCommands;

impl UiCommands {
    /// Updates the fast-lane refresh speed in the engine and persists it to `settings.toml`.
    pub(crate) fn set_refresh_speed(store: &Entity<UiStore>, speed: RefreshSpeed, cx: &mut App) {
        store.update(cx, |store, cx| {
            store.record_active_refresh_speed(speed);
            let _ = store.dispatch_command(EngineCommand::SetRefreshSpeed(speed));
            let _ = store.update_settings(|s| s.refresh_speed = speed, cx);
        });
    }

    /// Updates the dormant tray background performance-only sampling cadence in the engine and
    /// persists it to `settings.toml`.
    pub(crate) fn set_background_perf_sampling(
        store: &Entity<UiStore>,
        cadence: BackgroundPerfSampling,
        cx: &mut App,
    ) {
        if store.read(cx).settings().background_perf_sampling == cadence {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.dispatch_command(EngineCommand::SetBackgroundPerfSampling(cadence));
            let _ = store.update_settings(|s| s.background_perf_sampling = cadence, cx);
        });
    }

    /// Toggles between [`RefreshSpeed::Paused`] and the user's previously active refresh speed.
    ///
    /// Returns the newly active [`RefreshSpeed`].
    pub(crate) fn toggle_pause_refresh(store: &Entity<UiStore>, cx: &mut App) -> RefreshSpeed {
        let next = store.update(cx, |store, _| store.next_pause_toggle_speed());
        Self::set_refresh_speed(store, next, cx);
        next
    }

    /// Triggers an immediate sampling and projection pass even while paused.
    pub(crate) fn force_refresh(store: &Entity<UiStore>, cx: &mut App) {
        let _ = store.read(cx).dispatch_command(EngineCommand::ForceRefresh);
    }

    /// Freezes or unfreezes live table row order (e.g., Hold `Ctrl`) while background
    /// sampling and metrics keep refreshing normally without altering [`RefreshSpeed`].
    pub(crate) fn set_order_freeze(store: &Entity<UiStore>, frozen: bool, cx: &mut App) {
        store.update(cx, |store, cx| {
            store.set_order_frozen(frozen, cx);
        });
    }

    /// Updates and immediately applies the application theme preference (`System` / `Light` / `Dark`).
    pub(crate) fn set_theme(
        store: &Entity<UiStore>,
        theme: ThemePreference,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        let accent = store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.theme = theme, cx);
            store.settings().accent_color
        });
        apply_theme(theme, accent, window, cx);
    }

    /// Updates and immediately applies the application theme accent color (`System` or custom hex).
    pub(crate) fn set_accent_color(
        store: &Entity<UiStore>,
        accent: AccentColorPreference,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        let theme = store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.accent_color = accent, cx);
            store.settings().theme
        });
        apply_theme(theme, accent, window, cx);
    }

    /// Updates and persists the Performance chart rendering mode (`Classic` vs. `Smooth`).
    pub(crate) fn set_performance_chart_mode(
        store: &Entity<UiStore>,
        mode: PerformanceChartMode,
        cx: &mut App,
    ) {
        if store.read(cx).settings().performance_chart_mode == mode {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.performance_chart_mode = mode, cx);
        });
    }

    /// Updates and immediately applies the UI and tray localization (`zh-CN` / `en-US`).
    pub(crate) fn set_language(
        store: &Entity<UiStore>,
        language: LanguagePreference,
        cx: &mut App,
    ) {
        i18n::apply_locale(language);
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.language = language, cx);
        });
        bootstrap::refresh_localized_shell_chrome(cx);
        cx.refresh_windows();
    }

    /// Updates and persists the default startup navigation page.
    pub(crate) fn set_startup_page(store: &Entity<UiStore>, page: StartupPage, cx: &mut App) {
        if store.read(cx).settings().startup_page == page {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.startup_page = page, cx);
        });
    }

    /// Updates, persists, and live-applies the native window Always-on-Top state.
    #[allow(dead_code)]
    pub(crate) fn set_always_on_top(store: &Entity<UiStore>, enabled: bool, cx: &mut App) {
        if store.read(cx).settings().always_on_top == enabled {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.always_on_top = enabled, cx);
        });
        bootstrap::apply_always_on_top(enabled);
    }

    /// Updates and persists whether closing the window keeps Loom resident in the system tray.
    pub(crate) fn set_close_to_tray(store: &Entity<UiStore>, enabled: bool, cx: &mut App) {
        if store.read(cx).settings().close_to_tray == enabled {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.close_to_tray = enabled, cx);
        });
    }

    /// Updates and persists whether the left navigation sidebar is collapsed.
    pub(crate) fn set_sidebar_collapsed(store: &Entity<UiStore>, collapsed: bool, cx: &mut App) {
        if store.read(cx).settings().sidebar_collapsed == collapsed {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.sidebar_collapsed = collapsed, cx);
        });
    }

    /// Updates the global case-insensitive search query in [`UiStore`] and the engine.
    pub(crate) fn set_search_query(store: &Entity<UiStore>, query: String, cx: &mut App) {
        store.update(cx, |store, cx| {
            store.set_search_query(query, cx);
        });
    }

    /// Switches the Processes view between Grouped and Process Tree modes and persists it.
    pub(crate) fn set_process_view_mode(
        store: &Entity<UiStore>,
        mode: ProcessViewMode,
        cx: &mut App,
    ) {
        store.update(cx, |store, cx| {
            let _ = store.dispatch_command(EngineCommand::SetProcessViewMode(mode));
            let _ = store.update_settings(|s| s.process_view_mode = mode, cx);
        });
    }

    /// Enables or disables attributing `msedgewebview2.exe` processes under their hosting app group.
    #[allow(dead_code)]
    pub(crate) fn set_webview2_host_grouping(store: &Entity<UiStore>, enabled: bool, cx: &mut App) {
        store.update(cx, |store, cx| {
            let _ = store.dispatch_command(EngineCommand::SetWebView2HostGrouping(enabled));
            let _ = store.update_settings(|s| s.webview2_host_grouping = enabled, cx);
        });
    }

    /// Enables or disables advisory in-memory resource leak warnings on process rows.
    #[allow(dead_code)]
    pub(crate) fn set_show_leak_warnings(store: &Entity<UiStore>, enabled: bool, cx: &mut App) {
        store.update(cx, |store, cx| {
            let _ = store.dispatch_command(EngineCommand::SetShowLeakWarnings(enabled));
            let _ = store.update_settings(|s| s.show_leak_warnings = enabled, cx);
        });
    }

    /// Adds an executable path or image name to the resource-leak ignore list and persists it.
    #[allow(dead_code)]
    pub(crate) fn ignore_leak_path(store: &Entity<UiStore>, path: String, cx: &mut App) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return;
        }
        let normalized = trimmed.to_owned();
        store.update(cx, |store, cx| {
            let _ = store.dispatch_command(EngineCommand::IgnoreLeakPath(normalized.clone()));
            let _ = store.update_settings(
                |s| {
                    if !s.leak_ignored_paths.iter().any(|p| p == &normalized) {
                        s.leak_ignored_paths.push(normalized);
                    }
                },
                cx,
            );
        });
    }

    /// Hides or shows core Windows system processes in process lists and persists the preference.
    #[allow(dead_code)]
    pub(crate) fn set_hide_system_processes(store: &Entity<UiStore>, hide: bool, cx: &mut App) {
        store.update(cx, |store, cx| {
            let _ = store.dispatch_command(EngineCommand::SetHideSystemProcesses(hide));
            let _ = store.update_settings(|s| s.hide_windows_system_processes = hide, cx);
        });
    }

    /// Toggles expansion of a parent process row in the Processes view.
    pub(crate) fn toggle_process_expanded(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ToggleProcessExpanded(key));
    }

    /// Requests an on-demand elevated relaunch preserving the given route identifier.
    pub(crate) fn relaunch_elevated(store: &Entity<UiStore>, route: &str, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::RelaunchElevated(route.to_owned()));
    }

    /// Launches a new task via the slow-lane operator.
    pub(crate) fn run_new_task(store: &Entity<UiStore>, req: RunTaskRequest, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::RunNewTask(req));
    }

    /// Terminates a single process verified by [`ProcessKey`].
    pub(crate) fn terminate_process(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::TerminateProcess(key));
    }

    /// Terminates a verified process tree in bottom-up (leaves-to-root) order.
    pub(crate) fn terminate_process_tree(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::TerminateProcessTree(key));
    }

    /// Suspends all threads of a non-critical process verified by [`ProcessKey`].
    #[allow(dead_code)]
    pub(crate) fn suspend_process(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SuspendProcess(key));
    }

    /// Resumes all threads of a previously suspended process verified by [`ProcessKey`].
    #[allow(dead_code)]
    pub(crate) fn resume_process(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ResumeProcess(key));
    }

    /// Safely restarts the desktop shell / Windows Explorer on the slow lane.
    pub(crate) fn restart_explorer(store: &Entity<UiStore>, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::RestartExplorer);
    }

    /// Queries processes holding open file or directory locks on `path` via the slow lane,
    /// returning a oneshot reply receiver with [`loom_engine::CommandSuccess::FileLocks`].
    pub(crate) fn find_file_locks(
        store: &Entity<UiStore>,
        path: PathBuf,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::FindFileLocks { path })
    }

    /// Enables or disables Efficiency Mode (`EcoQoS`) for `key`.
    pub(crate) fn set_efficiency_mode(
        store: &Entity<UiStore>,
        key: ProcessKey,
        enabled: bool,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetEfficiencyMode { key, enabled });
    }

    /// Sets the scheduling priority class of `key`.
    pub(crate) fn set_priority(
        store: &Entity<UiStore>,
        key: ProcessKey,
        priority: ProcessPriority,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetPriority { key, priority });
    }

    /// Applies a new multi-group CPU affinity mask to `key`.
    pub(crate) fn set_affinity(
        store: &Entity<UiStore>,
        key: ProcessKey,
        mask: CpuAffinityMask,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetAffinity { key, mask });
    }

    /// Queries the current multi-group CPU affinity mask of `key`, returning a oneshot reply receiver.
    pub(crate) fn get_affinity_async(
        store: &Entity<UiStore>,
        key: ProcessKey,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::GetAffinity(key))
    }

    /// Enables or disables UAC virtualization for `key`.
    pub(crate) fn set_uac_virtualization(
        store: &Entity<UiStore>,
        key: ProcessKey,
        enabled: bool,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetUacVirtualization { key, enabled });
    }

    /// Inspects the wait chain / deadlock graph for `key` on the slow lane, returning a oneshot reply receiver.
    pub(crate) fn analyze_wait_chain_async(
        store: &Entity<UiStore>,
        key: ProcessKey,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::AnalyzeWaitChain(key))
    }

    /// Streams a cancellable process memory minidump to `dest` on the slow lane, returning a oneshot reply receiver.
    pub(crate) fn write_minidump_async(
        store: &Entity<UiStore>,
        key: ProcessKey,
        dest: PathBuf,
        cancel: Arc<AtomicBool>,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::WriteMiniDump { key, dest, cancel })
    }

    /// Launches the OS-configured JIT debugger attached to `key` on the slow lane.
    pub(crate) fn attach_debugger(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::AttachDebugger(key));
    }

    /// Registers or clears the system-wide global wakeup hotkey live and persists it to `settings.toml`.
    pub(crate) fn set_global_hotkey(
        store: &Entity<UiStore>,
        hotkey: Option<String>,
        cx: &mut App,
    ) -> Result<(), PalError> {
        let normalized = hotkey.and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        });
        bootstrap::apply_global_hotkey(normalized.as_deref(), cx)?;
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.global_hotkey = normalized, cx);
        });
        Ok(())
    }

    /// Opens the native executable file picker on the slow lane, returning a oneshot reply receiver.
    pub(crate) fn browse_executable_async(
        store: &Entity<UiStore>,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::BrowseExecutable)
    }

    /// Opens the OS file explorer and selects `path`.
    pub(crate) fn open_file_location(store: &Entity<UiStore>, path: PathBuf, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::OpenFileLocation(path));
    }

    /// Opens the native OS properties dialog for `path`.
    pub(crate) fn show_file_properties(store: &Entity<UiStore>, path: PathBuf, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ShowFileProperties(path));
    }

    /// Opens the user's default browser searching online for `query`.
    pub(crate) fn search_online(store: &Entity<UiStore>, query: String, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SearchOnline(query));
    }

    /// Updates the sort column and direction of the Processes table.
    pub(crate) fn set_process_sort(
        store: &Entity<UiStore>,
        column: ProcessSortColumn,
        direction: SortDirection,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetProcessSort { column, direction });
    }

    /// Updates the sort column and direction of the Details table.
    pub(crate) fn set_details_sort(
        store: &Entity<UiStore>,
        column: DetailsSortColumn,
        direction: SortDirection,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetDetailsSort { column, direction });
    }

    /// Switches the Details view between Flat and Process Tree modes.
    pub(crate) fn set_details_view_mode(
        store: &Entity<UiStore>,
        mode: DetailsViewMode,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetDetailsViewMode(mode));
    }

    /// Toggles expansion of a parent process row in the Details tree view.
    pub(crate) fn toggle_details_expanded(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ToggleDetailsExpanded(key));
    }

    /// Updates and atomically persists per-column resource display modes (`Values` vs. `Percent`).
    pub(crate) fn set_resource_display_modes(
        store: &Entity<UiStore>,
        memory: ResourceDisplayMode,
        disk: ResourceDisplayMode,
        network: ResourceDisplayMode,
        cx: &mut App,
    ) {
        store.update(cx, |store, cx| {
            let _ = store.update_settings(
                |s| {
                    s.memory_display_mode = memory;
                    s.disk_display_mode = disk;
                    s.network_display_mode = network;
                },
                cx,
            );
        });
    }

    /// Appends a command to the MRU "Run new task" history and persists it atomically.
    pub(crate) fn record_run_task_history(store: &Entity<UiStore>, command: String, cx: &mut App) {
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.push_run_task_history(command), cx);
        });
    }

    /// Persists the Processes table column layout (order, widths, visibility) to `settings.toml`.
    pub(crate) fn set_processes_columns(
        store: &Entity<UiStore>,
        columns: Vec<TableColumnSetting>,
        cx: &mut App,
    ) {
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.processes_columns = columns, cx);
        });
    }

    /// Persists the Details table column layout (order, widths, visibility) to `settings.toml`.
    pub(crate) fn set_details_columns(
        store: &Entity<UiStore>,
        columns: Vec<TableColumnSetting>,
        cx: &mut App,
    ) {
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.details_columns = columns, cx);
        });
    }

    /// Starts an OS system service identified by its internal name.
    pub(crate) fn start_service(store: &Entity<UiStore>, name: String, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::StartService(name));
    }

    /// Stops an OS system service identified by its internal name.
    pub(crate) fn stop_service(store: &Entity<UiStore>, name: String, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::StopService(name));
    }

    /// Restarts an OS system service identified by its internal name.
    pub(crate) fn restart_service(store: &Entity<UiStore>, name: String, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::RestartService(name));
    }

    /// Launches the native OS services management console (e.g., `services.msc`).
    pub(crate) fn open_services_console(store: &Entity<UiStore>, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::OpenServicesConsole);
    }

    /// Enables or disables a registered startup application entry by its stable ID.
    pub(crate) fn set_startup_enabled(
        store: &Entity<UiStore>,
        id: String,
        enabled: bool,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetStartupEnabled { id, enabled });
    }

    /// Disconnects the logged-in OS user session identified by `session_id`.
    pub(crate) fn disconnect_session(store: &Entity<UiStore>, session_id: u32, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::DisconnectSession(session_id));
    }

    /// Clears persisted and live in-memory cumulative application usage history.
    pub(crate) fn clear_app_history(store: &Entity<UiStore>, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ClearAppHistory);
    }

    /// Updates the sort column and direction of the Services table on the backend engine.
    pub(crate) fn set_services_sort(
        store: &Entity<UiStore>,
        column: ServicesSortColumn,
        direction: SortDirection,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetServicesSort { column, direction });
    }

    /// Updates or clears the optional hosting PID filter of the Services table on the backend engine.
    pub(crate) fn set_services_filter_pid(store: &Entity<UiStore>, pid: Option<u32>, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetServicesFilterPid(pid));
    }

    /// Updates the sort column and direction of the Startup Applications table on the backend engine.
    pub(crate) fn set_startup_sort(
        store: &Entity<UiStore>,
        column: StartupSortColumn,
        direction: SortDirection,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetStartupSort { column, direction });
    }

    /// Updates the sort column and direction of the Users table on the backend engine.
    pub(crate) fn set_users_sort(
        store: &Entity<UiStore>,
        column: UsersSortColumn,
        direction: SortDirection,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetUsersSort { column, direction });
    }

    /// Toggles the expanded/collapsed state of a user session row in the Users table on the backend engine.
    pub(crate) fn toggle_user_session_expanded(
        store: &Entity<UiStore>,
        session_id: u32,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ToggleUserSessionExpanded(session_id));
    }

    /// Updates the sort column and direction of the App History table on the backend engine.
    pub(crate) fn set_app_history_sort(
        store: &Entity<UiStore>,
        column: AppHistorySortColumn,
        direction: SortDirection,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetAppHistorySort { column, direction });
    }

    /// Queries the current OS Task Manager replacement status on the slow lane.
    pub(crate) fn query_task_manager_replacement_async(
        store: &Entity<UiStore>,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::QueryTaskManagerReplacement)
    }

    /// Enables or restores OS Task Manager replacement on the slow lane.
    pub(crate) fn set_task_manager_replacement_async(
        store: &Entity<UiStore>,
        enabled: bool,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::SetTaskManagerReplacement(enabled))
    }

    /// Launches the built-in OS Task Manager directly (bypassing any active IFEO entry).
    pub(crate) fn open_native_task_manager(store: &Entity<UiStore>, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::OpenNativeTaskManager);
    }

    /// Queries the current persistent administrator startup status on the slow lane.
    pub(crate) fn query_admin_startup_async(
        store: &Entity<UiStore>,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::QueryAdminStartup)
    }

    /// Enables or disables persistent administrator startup on the slow lane.
    pub(crate) fn set_admin_startup_async(
        store: &Entity<UiStore>,
        enabled: bool,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::SetAdminStartup(enabled))
    }

    /// Queries the current read-only silent launch-at-startup status on the slow lane.
    pub(crate) fn query_launch_at_startup_async(
        store: &Entity<UiStore>,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::QueryLaunchAtStartup)
    }

    /// Enables or disables silent launch at OS sign-in on the slow lane.
    pub(crate) fn set_launch_at_startup_async(
        store: &Entity<UiStore>,
        enabled: bool,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::SetLaunchAtStartup(enabled))
    }

    /// Enables or disables automatic startup update checks and persists the preference.
    pub(crate) fn set_auto_check_updates(store: &Entity<UiStore>, enabled: bool, cx: &mut App) {
        if store.read(cx).settings().auto_check_updates == enabled {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.auto_check_updates = enabled, cx);
        });
    }

    /// Persists or clears the semantic version skipped during automatic update checks.
    pub(crate) fn set_skipped_update_version(
        store: &Entity<UiStore>,
        version: Option<String>,
        cx: &mut App,
    ) {
        let normalized = version.and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        });
        if store.read(cx).settings().skipped_update_version == normalized {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.skipped_update_version = normalized, cx);
        });
    }

    /// Enables or disables transient New/Terminated process lifecycle row highlighting,
    /// persisting to `settings.toml` and notifying the engine immediately.
    #[allow(dead_code)]
    pub(crate) fn set_highlight_process_lifecycle(
        store: &Entity<UiStore>,
        enabled: bool,
        cx: &mut App,
    ) {
        if store.read(cx).settings().highlight_process_lifecycle == enabled {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.dispatch_command(EngineCommand::SetHighlightProcessLifecycle(enabled));
            let _ = store.update_settings(|s| s.highlight_process_lifecycle = enabled, cx);
        });
    }

    /// Updates and persists the CPU-only system tray live mini-graph mode.
    #[allow(dead_code)]
    pub(crate) fn set_tray_mini_graph(
        store: &Entity<UiStore>,
        mode: TrayMiniGraphMode,
        cx: &mut App,
    ) {
        if store.read(cx).settings().tray_mini_graph == mode {
            return;
        }
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.tray_mini_graph = mode, cx);
            store.sync_tray_mini_graph(cx);
        });
    }

    /// Replaces the active per-executable process policy rules, persists them to `settings.toml`,
    /// and dispatches [`EngineCommand::SetProcessRules`].
    #[allow(dead_code)]
    pub(crate) fn set_process_rules(
        store: &Entity<UiStore>,
        rules: Vec<ProcessRule>,
        cx: &mut App,
    ) {
        let sanitized = sanitize_process_rules_list(rules);
        store.update(cx, |store, cx| {
            let _ = store.update_settings(|s| s.process_rules = sanitized.clone(), cx);
            let _ = store.dispatch_command(EngineCommand::SetProcessRules(sanitized));
        });
    }

    /// Inserts or updates a per-executable process policy rule (matched case-insensitively by
    /// `exe_name_or_path`), persists to `settings.toml`, and dispatches [`EngineCommand::SetProcessRules`].
    #[allow(dead_code)]
    pub(crate) fn upsert_process_rule(
        store: &Entity<UiStore>,
        mut rule: ProcessRule,
        cx: &mut App,
    ) {
        let trimmed = rule.exe_name_or_path.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.len() != rule.exe_name_or_path.len() {
            rule.exe_name_or_path = trimmed.to_owned();
        }
        rule.note = rule.note.take().and_then(|n| {
            let t = n.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_owned())
            }
        });
        store.update(cx, |store, cx| {
            let _ = store.update_settings(
                |s| {
                    if let Some(existing) = s.process_rules.iter_mut().find(|existing| {
                        existing
                            .exe_name_or_path
                            .eq_ignore_ascii_case(&rule.exe_name_or_path)
                    }) {
                        *existing = rule;
                    } else {
                        s.process_rules.push(rule);
                    }
                    s.process_rules =
                        sanitize_process_rules_list(std::mem::take(&mut s.process_rules));
                },
                cx,
            );
            let sanitized = store.settings().process_rules.clone();
            let _ = store.dispatch_command(EngineCommand::SetProcessRules(sanitized));
        });
    }

    /// Removes the per-executable process policy rule matching `exe_name_or_path`
    /// (case-insensitively), persists to `settings.toml`, and updates the engine.
    #[allow(dead_code)]
    pub(crate) fn remove_process_rule(
        store: &Entity<UiStore>,
        exe_name_or_path: &str,
        cx: &mut App,
    ) {
        let target = exe_name_or_path.trim();
        if target.is_empty() {
            return;
        }
        store.update(cx, |store, cx| {
            let mut changed = false;
            let _ = store.update_settings(
                |s| {
                    let before = s.process_rules.len();
                    s.process_rules
                        .retain(|r| !r.exe_name_or_path.eq_ignore_ascii_case(target));
                    changed = s.process_rules.len() != before;
                },
                cx,
            );
            if changed {
                let updated = store.settings().process_rules.clone();
                let _ = store.dispatch_command(EngineCommand::SetProcessRules(updated));
            }
        });
    }

    /// Explicitly re-evaluates all enabled process policy rules against currently live processes.
    #[allow(dead_code)]
    pub(crate) fn reapply_process_rules(store: &Entity<UiStore>, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ReapplyProcessRules);
    }

    /// Changes the I/O scheduling priority of `key` on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn set_io_priority(
        store: &Entity<UiStore>,
        key: ProcessKey,
        priority: IoPriority,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetIoPriority { key, priority });
    }

    /// Changes the memory page priority of `key` on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn set_page_priority(
        store: &Entity<UiStore>,
        key: ProcessKey,
        priority: PagePriority,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetPagePriority { key, priority });
    }

    /// Gracefully posts `WM_CLOSE` to top-level windows owned by `key` on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn close_process_window(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::CloseProcessWindow(key));
    }

    /// Terminates and relaunches `key` using its cached image path and command line on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn restart_process(store: &Entity<UiStore>, key: ProcessKey, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::RestartProcess(key));
    }

    /// Force-closes a remote OS handle held by `pid` on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn force_close_handle(
        store: &Entity<UiStore>,
        pid: u32,
        handle_value: usize,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ForceCloseHandle { pid, handle_value });
    }

    /// Force-closes a remote OS handle held by `pid` on the slow lane, returning a oneshot reply receiver.
    #[allow(dead_code)]
    pub(crate) fn force_close_handle_async(
        store: &Entity<UiStore>,
        pid: u32,
        handle_value: usize,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::ForceCloseHandle { pid, handle_value })
    }

    /// Terminates a single TCP connection by its 4-tuple on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn close_tcp_connection(
        store: &Entity<UiStore>,
        local_addr: String,
        local_port: u16,
        remote_addr: String,
        remote_port: u16,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::CloseTcpConnection {
                local_addr,
                local_port,
                remote_addr,
                remote_port,
            });
    }

    /// Suspends a single OS thread by numeric thread ID on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn suspend_thread(store: &Entity<UiStore>, tid: u32, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SuspendThread(tid));
    }

    /// Resumes a single OS thread by numeric thread ID on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn resume_thread(store: &Entity<UiStore>, tid: u32, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ResumeThread(tid));
    }

    /// Executes an on-demand OS memory list purge on the slow lane.
    #[allow(dead_code)]
    pub(crate) fn purge_memory_list(store: &Entity<UiStore>, kind: MemoryPurgeKind, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::PurgeMemoryList(kind));
    }

    /// Picks the desktop window currently under the cursor on the slow lane.
    ///
    /// Completion is delivered via [`crate::bridge::UiCommandResultEvent::WindowPicked`].
    #[allow(dead_code)]
    pub(crate) fn pick_window_at_cursor(store: &Entity<UiStore>, cx: &mut App) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::PickWindowAtCursor);
    }

    /// Picks the desktop window currently under the cursor on the slow lane, returning a oneshot reply receiver.
    #[allow(dead_code)]
    pub(crate) fn pick_window_at_cursor_async(
        store: &Entity<UiStore>,
        cx: &App,
    ) -> Result<Receiver<CommandEvent>, EngineCommandError> {
        store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::PickWindowAtCursor)
    }

    /// Computes the local SHA-256 hex digest of `path` on the slow lane.
    ///
    /// Returns the assigned monotonic `request_id`. Completion is broadcast via
    /// [`crate::bridge::UiCommandResultEvent::FileSha256Computed`].
    #[allow(dead_code)]
    pub(crate) fn compute_file_sha256(store: &Entity<UiStore>, path: PathBuf, cx: &mut App) -> u64 {
        let request_id = next_sha256_request_id();
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::ComputeFileSha256 { request_id, path });
        request_id
    }

    /// Computes the local SHA-256 hex digest of `path` on the slow lane, returning `(request_id, reply_rx)`.
    #[allow(dead_code)]
    pub(crate) fn compute_file_sha256_async(
        store: &Entity<UiStore>,
        path: PathBuf,
        cx: &App,
    ) -> Result<(u64, Receiver<CommandEvent>), EngineCommandError> {
        let request_id = next_sha256_request_id();
        let rx = store
            .read(cx)
            .dispatch_command_with_reply(EngineCommand::ComputeFileSha256 { request_id, path })?;
        Ok((request_id, rx))
    }

    /// Sets or clears the target process for the lease-gated Process Inspector slice.
    #[allow(dead_code)]
    pub(crate) fn set_inspected_process(
        store: &Entity<UiStore>,
        key: Option<ProcessKey>,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::SetInspectedProcess(key));
    }

    /// Explicitly refreshes the lease-gated Process Inspector slice for the active target.
    #[allow(dead_code)]
    pub(crate) fn refresh_process_inspector(
        store: &Entity<UiStore>,
        include_modules_and_files: bool,
        cx: &mut App,
    ) {
        let _ = store
            .read(cx)
            .dispatch_command(EngineCommand::RefreshProcessInspector {
                include_modules_and_files,
            });
    }

    /// Opens `https://www.virustotal.com/gui/search/<query>` in the user's default browser.
    ///
    /// Strictly zero background network requests or file uploads: only launches a standard
    /// browser search URL for a locally computed SHA-256 hash or query string.
    #[allow(dead_code)]
    pub(crate) fn search_virustotal(sha256_or_query: &str) -> Result<(), PalError> {
        let url = build_virustotal_search_url(sha256_or_query)
            .ok_or_else(|| PalError::InvalidArgument("empty VirusTotal search query".to_owned()))?;
        loom_pal::updater::open_external_url(&url)
    }
}

static NEXT_SHA256_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_sha256_request_id() -> u64 {
    NEXT_SHA256_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

#[allow(dead_code)]
fn sanitize_process_rules_list(rules: Vec<ProcessRule>) -> Vec<ProcessRule> {
    let mut cleaned: Vec<ProcessRule> = Vec::with_capacity(rules.len());
    for mut rule in rules {
        let trimmed = rule.exe_name_or_path.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() != rule.exe_name_or_path.len() {
            rule.exe_name_or_path = trimmed.to_owned();
        }
        rule.note = rule.note.take().and_then(|n| {
            let t = n.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_owned())
            }
        });
        if cleaned.iter().any(|existing| {
            existing
                .exe_name_or_path
                .eq_ignore_ascii_case(&rule.exe_name_or_path)
        }) {
            continue;
        }
        cleaned.push(rule);
    }
    cleaned
}

/// Builds a percent-encoded `https://www.virustotal.com/gui/search/<q>` URL, returning `None`
/// for blank queries.
pub(crate) fn build_virustotal_search_url(sha256_or_query: &str) -> Option<String> {
    let trimmed = sha256_or_query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut url = String::from("https://www.virustotal.com/gui/search/");
    for byte in trimmed.bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            url.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(url, "%{byte:02X}");
        }
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::build_virustotal_search_url;

    #[test]
    fn virustotal_search_url_encodes_hashes_and_queries() {
        assert_eq!(build_virustotal_search_url(""), None);
        assert_eq!(build_virustotal_search_url("   "), None);
        assert_eq!(
            build_virustotal_search_url("e3b0c44298fc1c149afbf4c8996fb924"),
            Some(
                "https://www.virustotal.com/gui/search/e3b0c44298fc1c149afbf4c8996fb924".to_owned()
            )
        );
        assert_eq!(
            build_virustotal_search_url("  notepad.exe /test?a=1  "),
            Some("https://www.virustotal.com/gui/search/notepad.exe%20%2Ftest%3Fa%3D1".to_owned())
        );
    }
}
