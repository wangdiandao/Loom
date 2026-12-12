//! Configuration schema definitions and forward migration helpers.

use loom_types::{
    AccentColorPreference, BackgroundPerfSampling, LanguagePreference, PerformanceChartMode,
    ProcessRule, ProcessViewMode, RefreshSpeed, ResourceDisplayMode, StartupPage, ThemePreference,
    TrayMiniGraphMode,
};
use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// Current persisted configuration schema version written to `settings.toml`.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Maximum number of recent commands retained in [`AppSettings::run_task_history`].
pub const MAX_RUN_TASK_HISTORY: usize = 16;

/// Persisted main-window bounds and maximize state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowGeometry {
    /// Horizontal screen coordinate of the top-left corner in logical pixels.
    pub x: i32,
    /// Vertical screen coordinate of the top-left corner in logical pixels.
    pub y: i32,
    /// Window width in logical pixels.
    pub width: u32,
    /// Window height in logical pixels.
    pub height: u32,
    /// Whether the window was maximized when last persisted.
    #[serde(default)]
    pub maximized: bool,
}

#[inline]
const fn default_true() -> bool {
    true
}

/// Persisted order, width, and visibility configuration for a single table column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableColumnSetting {
    /// Stable lowercase column identifier (e.g., `"name"`, `"pid"`, `"cpu"`).
    pub id: String,
    /// Saved column width in rounded logical pixels.
    pub width: u32,
    /// Whether this column is currently visible in the table.
    #[serde(default = "default_true")]
    pub visible: bool,
}

/// Top-level persisted user settings (`settings.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Configuration schema version for forward migrations.
    pub schema_version: u32,
    /// Default navigation page opened at startup.
    pub startup_page: StartupPage,
    /// Real-time sampling cadence.
    pub refresh_speed: RefreshSpeed,
    /// Background performance-only sampling cadence while minimized/closed to tray.
    #[serde(default)]
    pub background_perf_sampling: BackgroundPerfSampling,
    /// Visual theme preference.
    pub theme: ThemePreference,
    /// Theme accent color preference (defaults to following the OS accent color).
    #[serde(default)]
    pub accent_color: AccentColorPreference,
    /// Performance page chart rendering mode (`Classic` vs. `Smooth`).
    #[serde(default)]
    pub performance_chart_mode: PerformanceChartMode,
    /// UI language preference.
    pub language: LanguagePreference,
    /// Default view mode on the Processes page.
    pub process_view_mode: ProcessViewMode,
    /// Legacy/global value vs. percentage formatting for resource columns.
    pub resource_display_mode: ResourceDisplayMode,
    /// Keep the Loom main window always on top.
    pub always_on_top: bool,
    /// Hide the main window to the system tray when minimized.
    pub minimize_to_tray: bool,
    /// Hide the main window to the system tray when closing instead of exiting.
    pub close_to_tray: bool,
    /// Whether the left navigation sidebar starts collapsed.
    pub sidebar_collapsed: bool,
    /// Value vs. percentage formatting for the Memory column.
    pub memory_display_mode: ResourceDisplayMode,
    /// Value vs. percentage formatting for the Disk column.
    pub disk_display_mode: ResourceDisplayMode,
    /// Value vs. percentage formatting for the Network column.
    pub network_display_mode: ResourceDisplayMode,
    /// Last persisted main-window position, size, and maximize state.
    pub window_geometry: Option<WindowGeometry>,
    /// Most-recently-used commands launched via the "Run new task" dialog.
    pub run_task_history: Vec<String>,
    /// Persisted column layout (order, width, visibility) for the Processes table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processes_columns: Vec<TableColumnSetting>,
    /// Persisted column layout (order, width, visibility) for the Details table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details_columns: Vec<TableColumnSetting>,
    /// Optional global system wakeup hotkey string (e.g., `"Ctrl+Shift+L"`), or `None` when disabled.
    #[serde(default)]
    pub global_hotkey: Option<String>,
    /// Group `msedgewebview2.exe` subprocesses under their hosting application in Grouped view.
    #[serde(default = "default_true")]
    pub webview2_host_grouping: bool,
    /// Display advisory resource-leak warnings on processes showing sustained handle/child growth.
    #[serde(default = "default_true")]
    pub show_leak_warnings: bool,
    /// Executable paths or image names excluded from resource-leak warnings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leak_ignored_paths: Vec<String>,
    /// Hide core Windows system processes in the Processes view when enabled.
    #[serde(default)]
    pub hide_windows_system_processes: bool,
    /// Automatically check GitHub Releases for newer versions on desktop startup.
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    /// Semantic version string the user chose to skip during automatic update checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_update_version: Option<String>,
    /// Highlight newly spawned processes in green and briefly retain exited processes in red.
    #[serde(default = "default_true")]
    pub highlight_process_lifecycle: bool,
    /// Persistent per-process policy rules (priority, I/O, page priority, affinity, EcoQoS, notes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub process_rules: Vec<ProcessRule>,
    /// Dynamic CPU/memory mini-graph rendering mode for the system tray icon (`Off` by default).
    #[serde(default)]
    pub tray_mini_graph: TrayMiniGraphMode,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            startup_page: StartupPage::default(),
            refresh_speed: RefreshSpeed::default(),
            background_perf_sampling: BackgroundPerfSampling::default(),
            theme: ThemePreference::default(),
            accent_color: AccentColorPreference::default(),
            performance_chart_mode: PerformanceChartMode::default(),
            language: LanguagePreference::default(),
            process_view_mode: ProcessViewMode::default(),
            resource_display_mode: ResourceDisplayMode::default(),
            always_on_top: false,
            minimize_to_tray: false,
            close_to_tray: false,
            sidebar_collapsed: false,
            memory_display_mode: ResourceDisplayMode::default(),
            disk_display_mode: ResourceDisplayMode::default(),
            network_display_mode: ResourceDisplayMode::default(),
            window_geometry: None,
            run_task_history: Vec::new(),
            processes_columns: Vec::new(),
            details_columns: Vec::new(),
            global_hotkey: None,
            webview2_host_grouping: true,
            show_leak_warnings: true,
            leak_ignored_paths: Vec::new(),
            hide_windows_system_processes: false,
            auto_check_updates: true,
            skipped_update_version: None,
            highlight_process_lifecycle: true,
            process_rules: Vec::new(),
            tray_mini_graph: TrayMiniGraphMode::default(),
        }
    }
}

impl AppSettings {
    /// Records a command in the most-recently-used "Run new task" history.
    ///
    /// Leading and trailing whitespace is trimmed, blank commands are ignored,
    /// existing duplicates are moved to the front, and the history is capped
    /// at [`MAX_RUN_TASK_HISTORY`] entries.
    pub fn push_run_task_history(&mut self, cmd: String) {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return;
        }
        let normalized = if trimmed.len() == cmd.len() {
            cmd
        } else {
            trimmed.to_owned()
        };
        self.run_task_history.retain(|entry| entry != &normalized);
        self.run_task_history.insert(0, normalized);
        self.run_task_history.truncate(MAX_RUN_TASK_HISTORY);
    }

    /// Normalizes all persisted string lists and optional strings in-place.
    pub(crate) fn sanitize_all(&mut self) {
        sanitize_string_list(&mut self.run_task_history, Some(MAX_RUN_TASK_HISTORY));
        self.sanitize_global_hotkey();
        sanitize_string_list(&mut self.leak_ignored_paths, None);
        sanitize_optional_string(&mut self.skipped_update_version);
        sanitize_process_rules(&mut self.process_rules);
    }

    /// Normalizes `global_hotkey` by trimming whitespace and collapsing blank strings to `None`.
    fn sanitize_global_hotkey(&mut self) {
        sanitize_optional_string(&mut self.global_hotkey);
    }
}

fn sanitize_optional_string(slot: &mut Option<String>) {
    *slot = slot.take().and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == raw.len() {
            Some(raw)
        } else {
            Some(trimmed.to_owned())
        }
    });
}

/// Trims whitespace, removes empty/duplicate entries, and optionally caps list length.
fn sanitize_string_list(entries: &mut Vec<String>, max_len: Option<usize>) {
    let cap = max_len.map_or(entries.len(), |limit| entries.len().min(limit));
    let mut cleaned = Vec::with_capacity(cap);
    for entry in entries.drain(..) {
        let trimmed = entry.trim();
        if trimmed.is_empty() || cleaned.iter().any(|existing: &String| existing == trimmed) {
            continue;
        }
        if trimmed.len() == entry.len() {
            cleaned.push(entry);
        } else {
            cleaned.push(trimmed.to_owned());
        }
        if max_len.is_some_and(|limit| cleaned.len() == limit) {
            break;
        }
    }
    *entries = cleaned;
}

/// Trims rule target names/notes, drops blank targets, and deduplicates case-insensitively.
fn sanitize_process_rules(rules: &mut Vec<ProcessRule>) {
    let mut cleaned: Vec<ProcessRule> = Vec::with_capacity(rules.len());
    for mut rule in rules.drain(..) {
        let trimmed = rule.exe_name_or_path.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() != rule.exe_name_or_path.len() {
            rule.exe_name_or_path = trimmed.to_owned();
        }
        sanitize_optional_string(&mut rule.note);
        if cleaned.iter().any(|existing| {
            existing
                .exe_name_or_path
                .eq_ignore_ascii_case(&rule.exe_name_or_path)
        }) {
            continue;
        }
        cleaned.push(rule);
    }
    *rules = cleaned;
}

/// Parses raw TOML text and applies forward schema migrations up to [`CURRENT_SCHEMA_VERSION`].
///
/// - A leading UTF-8 BOM (`\u{feff}`), common when edited by Windows tools, is stripped cleanly.
/// - Missing `schema_version` or `schema_version = 0` is migrated forward to
///   [`CURRENT_SCHEMA_VERSION`].
/// - If legacy `resource_display_mode` is set while any of `memory_display_mode`,
///   `disk_display_mode`, or `network_display_mode` are absent, those omitted
///   per-column display modes inherit `resource_display_mode`.
/// - Unknown keys are ignored so older/partial configs preserve known fields cleanly.
/// - Schema versions greater than [`CURRENT_SCHEMA_VERSION`] return
///   [`ConfigError::UnsupportedSchemaVersion`].
pub fn migrate_toml_value(raw: &str) -> Result<AppSettings, ConfigError> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut table: toml::Table = toml::from_str(raw)?;

    let found_version = match table.get("schema_version") {
        None => 0_u32,
        Some(toml::Value::Integer(raw_ver)) => u32::try_from(*raw_ver).map_err(|_| {
            ConfigError::InvalidSchema(format!(
                "`schema_version` must be a non-negative 32-bit integer, found {raw_ver}"
            ))
        })?,
        Some(other) => {
            return Err(ConfigError::InvalidSchema(format!(
                "`schema_version` must be an integer, found {}",
                other.type_str()
            )));
        }
    };

    if found_version > CURRENT_SCHEMA_VERSION {
        return Err(ConfigError::UnsupportedSchemaVersion {
            found: found_version,
            max_supported: CURRENT_SCHEMA_VERSION,
        });
    }

    // Migrate v0 / missing schema_version forward to v1.
    if found_version < CURRENT_SCHEMA_VERSION {
        table.insert(
            "schema_version".to_owned(),
            toml::Value::Integer(i64::from(CURRENT_SCHEMA_VERSION)),
        );
    }

    // Inherit legacy `resource_display_mode` for any per-column display modes omitted
    // from older configs (both v0 and early v1 scaffolds). Avoid cloning when all three
    // per-column keys are already present.
    const COLUMN_DISPLAY_KEYS: [&str; 3] = [
        "memory_display_mode",
        "disk_display_mode",
        "network_display_mode",
    ];
    if COLUMN_DISPLAY_KEYS.iter().any(|k| !table.contains_key(*k))
        && let Some(legacy_mode) = table.get("resource_display_mode").cloned()
    {
        for key in COLUMN_DISPLAY_KEYS {
            if !table.contains_key(key) {
                table.insert(key.to_owned(), legacy_mode.clone());
            }
        }
    }

    let mut settings: AppSettings = toml::Value::Table(table).try_into()?;
    settings.schema_version = CURRENT_SCHEMA_VERSION;
    settings.sanitize_all();
    Ok(settings)
}
