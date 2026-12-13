//! Persistent per-process policy rules matching, slow-lane application, and diagnostics.

use std::sync::atomic::{AtomicU64, Ordering};

use loom_pal_api::{PalError, SystemOperator};
use loom_types::{
    CpuAffinityMask, IoPriority, PagePriority, ProcessKey, ProcessPriority, ProcessRule,
};

use crate::slow_lane::normalize_exe_path_key;

/// Snapshot of process policy rule enforcement counters for diagnostics and tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessRuleDiagnostics {
    /// Total number of process instances matched against an active policy rule.
    pub rules_matched: u64,
    /// Total number of individual rule actions applied successfully.
    pub actions_applied: u64,
    /// Number of rule actions silently ignored due to [`PalError::Unsupported`].
    pub unsupported_errors: u64,
    /// Number of rule actions silently ignored due to [`PalError::ElevationRequired`].
    pub elevation_errors: u64,
    /// Number of rule actions that failed for other reasons (e.g. process exited, OS error).
    pub other_errors: u64,
}

/// Lock-free atomic backing counters for [`ProcessRuleDiagnostics`].
#[derive(Debug, Default)]
pub(crate) struct RuleDiagnosticsCounters {
    rules_matched: AtomicU64,
    actions_applied: AtomicU64,
    unsupported_errors: AtomicU64,
    elevation_errors: AtomicU64,
    other_errors: AtomicU64,
}

impl RuleDiagnosticsCounters {
    #[inline]
    pub(crate) fn inc_matched(&self) {
        self.rules_matched.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn inc_applied(&self) {
        self.actions_applied.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_error(&self, err: &PalError) {
        match err {
            PalError::Unsupported(_) => {
                self.unsupported_errors.fetch_add(1, Ordering::Relaxed);
            }
            PalError::ElevationRequired => {
                self.elevation_errors.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.other_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub(crate) fn snapshot(&self) -> ProcessRuleDiagnostics {
        ProcessRuleDiagnostics {
            rules_matched: self.rules_matched.load(Ordering::Relaxed),
            actions_applied: self.actions_applied.load(Ordering::Relaxed),
            unsupported_errors: self.unsupported_errors.load(Ordering::Relaxed),
            elevation_errors: self.elevation_errors.load(Ordering::Relaxed),
            other_errors: self.other_errors.load(Ordering::Relaxed),
        }
    }
}

/// Summary of rule actions that succeeded on the slow lane so the fast lane can
/// immediately mirror cached overrides without waiting for a re-probe.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AppliedRuleChanges {
    pub(crate) priority: Option<ProcessPriority>,
    pub(crate) io_priority: Option<IoPriority>,
    pub(crate) page_priority: Option<PagePriority>,
    pub(crate) efficiency_mode: Option<bool>,
}

impl AppliedRuleChanges {
    #[inline]
    pub(crate) const fn any_cached_cold_change(self) -> bool {
        self.io_priority.is_some() || self.page_priority.is_some() || self.efficiency_mode.is_some()
    }
}

/// Extracts the final path component (file name) across both Windows (`\`) and POSIX (`/`) paths.
#[inline]
pub(crate) fn exe_file_name(path: &str) -> &str {
    let trimmed = path.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    stripped.rsplit(['\\', '/']).next().unwrap_or(stripped)
}

/// Returns `true` if `target` contains a path separator and should be matched as a full path.
#[inline]
fn is_full_path_target(target: &str) -> bool {
    target.contains('\\') || target.contains('/')
}

/// Matches an executable path case-insensitively against `rules`.
///
/// Only rules where `rule.enabled && rule.has_actions()` are considered. Full-path
/// rules are preferred over file-name-only rules; ties preserve rule list order.
pub fn match_process_rule<'a>(rules: &'a [ProcessRule], exe_path: &str) -> Option<&'a ProcessRule> {
    let trimmed_exe = exe_path.trim();
    if trimmed_exe.is_empty() || rules.is_empty() {
        return None;
    }

    let file_name = exe_file_name(trimmed_exe);
    let mut normalized_exe: Option<std::sync::Arc<str>> = None;
    let mut filename_match: Option<&'a ProcessRule> = None;

    for rule in rules {
        if !rule.enabled || !rule.has_actions() {
            continue;
        }
        let target = rule.exe_name_or_path.trim();
        if target.is_empty() {
            continue;
        }
        if is_full_path_target(target) {
            let norm_exe =
                normalized_exe.get_or_insert_with(|| normalize_exe_path_key(trimmed_exe));
            let norm_target = normalize_exe_path_key(target);
            if norm_exe.eq_ignore_ascii_case(&norm_target) {
                return Some(rule);
            }
        } else if filename_match.is_none() && file_name.eq_ignore_ascii_case(target) {
            filename_match = Some(rule);
        }
    }

    filename_match
}

/// Executes all configured actions in `rule` against `key` on the slow lane.
///
/// `PalError::Unsupported` and `PalError::ElevationRequired` are ignored silently
/// and counted in `diag`.
pub(crate) fn apply_rule_on_operator<O: SystemOperator>(
    operator: &O,
    key: ProcessKey,
    rule: &ProcessRule,
    logical_cpu_count: u32,
    diag: &RuleDiagnosticsCounters,
) -> AppliedRuleChanges {
    let mut applied = AppliedRuleChanges::default();

    if let Some(priority) = rule.priority {
        match operator.set_priority(key, priority) {
            Ok(()) => {
                diag.inc_applied();
                applied.priority = Some(priority);
            }
            Err(err) => {
                log_rule_error(key, "priority", &err);
                diag.record_error(&err);
            }
        }
    }

    if let Some(io_priority) = rule.io_priority {
        match operator.set_io_priority(key, io_priority) {
            Ok(()) => {
                diag.inc_applied();
                applied.io_priority = Some(io_priority);
            }
            Err(err) => {
                log_rule_error(key, "io_priority", &err);
                diag.record_error(&err);
            }
        }
    }

    if let Some(page_priority) = rule.page_priority {
        match operator.set_page_priority(key, page_priority) {
            Ok(()) => {
                diag.inc_applied();
                applied.page_priority = Some(page_priority);
            }
            Err(err) => {
                log_rule_error(key, "page_priority", &err);
                diag.record_error(&err);
            }
        }
    }

    if let Some(enabled) = rule.efficiency_mode {
        match operator.set_efficiency_mode(key, enabled) {
            Ok(()) => {
                diag.inc_applied();
                applied.efficiency_mode = Some(enabled);
            }
            Err(err) => {
                log_rule_error(key, "efficiency_mode", &err);
                diag.record_error(&err);
            }
        }
    }

    if let Some(raw_mask) = rule.affinity_mask
        && raw_mask != 0
    {
        let cpus = logical_cpu_count.max(1);
        let mut affinity = CpuAffinityMask::empty(cpus);
        if let Some(group0) = affinity.groups.first_mut() {
            let valid_bits = if cpus >= 64 {
                u64::MAX
            } else {
                (1u64 << cpus) - 1
            };
            let masked = raw_mask & valid_bits;
            if masked != 0 {
                *group0 = masked;
                match operator.set_affinity(key, &affinity) {
                    Ok(()) => {
                        diag.inc_applied();
                    }
                    Err(err) => {
                        log_rule_error(key, "affinity", &err);
                        diag.record_error(&err);
                    }
                }
            }
        }
    }

    applied
}

#[inline]
fn log_rule_error(key: ProcessKey, action: &'static str, err: &PalError) {
    if !matches!(err, PalError::Unsupported(_) | PalError::ElevationRequired) {
        tracing::debug!(%key, action, %err, "process policy rule action did not apply");
    }
}

#[cfg(test)]
mod tests {
    use loom_types::{IoPriority, PagePriority, ProcessPriority, ProcessRule};

    use super::*;

    #[test]
    fn match_process_rule_prefers_full_path_over_filename_case_insensitively() {
        let rules = vec![
            ProcessRule {
                exe_name_or_path: "ffmpeg.exe".to_owned(),
                priority: Some(ProcessPriority::BelowNormal),
                ..ProcessRule::default()
            },
            ProcessRule {
                exe_name_or_path: r"C:/Tools/FFMPEG.EXE".to_owned(),
                priority: Some(ProcessPriority::Idle),
                ..ProcessRule::default()
            },
            ProcessRule {
                exe_name_or_path: "disabled.exe".to_owned(),
                priority: Some(ProcessPriority::High),
                enabled: false,
                ..ProcessRule::default()
            },
            ProcessRule {
                exe_name_or_path: "note-only.exe".to_owned(),
                note: Some("just a note".to_owned()),
                ..ProcessRule::default()
            },
        ];

        // Full path rule takes precedence over filename-only rule.
        let m1 = match_process_rule(&rules, r"\\?\c:\tools\ffmpeg.exe").expect("full path match");
        assert_eq!(m1.priority, Some(ProcessPriority::Idle));

        // Different directory falls back to filename rule.
        let m2 = match_process_rule(&rules, r"D:\Other\FFmpeg.exe").expect("filename match");
        assert_eq!(m2.priority, Some(ProcessPriority::BelowNormal));

        // Disabled and note-only (no actions) rules are skipped.
        assert!(match_process_rule(&rules, r"C:\Apps\disabled.exe").is_none());
        assert!(match_process_rule(&rules, r"C:\Apps\note-only.exe").is_none());
        assert!(match_process_rule(&rules, "").is_none());

        // Linux-style POSIX paths also match case-insensitively.
        let linux_rules = vec![ProcessRule {
            exe_name_or_path: "worker".to_owned(),
            io_priority: Some(IoPriority::Low),
            page_priority: Some(PagePriority::Low),
            ..ProcessRule::default()
        }];
        let m3 = match_process_rule(&linux_rules, "/usr/bin/Worker").expect("posix filename match");
        assert_eq!(m3.io_priority, Some(IoPriority::Low));
    }
}
