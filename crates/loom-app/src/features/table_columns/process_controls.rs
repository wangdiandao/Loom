//! Shared process-control eligibility predicates and command dispatchers
//! used across Processes and Details views.

use gpui_kit::{App, Entity};
use loom_engine::slow_lane::is_windows_style_path;
use loom_engine::{EngineCommand, normalize_exe_path_key};
use loom_types::{CapabilityFlags, PlatformKind, ProcessKey, ProcessStatusFlags};

use crate::bridge::UiStore;

/// Returns `true` when this process represents the platform's restartable desktop shell
/// and the active backend advertises [`CapabilityFlags::SHELL_RESTART`].
#[inline]
pub(crate) fn can_restart_desktop_shell(
    status: ProcessStatusFlags,
    capabilities: CapabilityFlags,
) -> bool {
    capabilities.contains(CapabilityFlags::SHELL_RESTART)
        && status.contains(ProcessStatusFlags::DESKTOP_SHELL)
}

/// Returns `true` when a process can safely be suspended or resumed.
#[inline]
pub(crate) fn can_suspend_or_resume_process(
    pid: u32,
    status: ProcessStatusFlags,
    capabilities: CapabilityFlags,
) -> bool {
    capabilities.contains(CapabilityFlags::SUSPEND_RESUME)
        && pid != 0
        && pid != std::process::id()
        && !status.intersects(
            ProcessStatusFlags::SYSTEM_IDLE
                | ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED
                | ProcessStatusFlags::CRITICAL,
        )
}

/// Returns the best path/name identifier for `EngineCommand::IgnoreLeakPath`.
pub(crate) fn leak_ignore_target(exe_path: Option<&str>, image_name: &str) -> Option<String> {
    if let Some(path) = exe_path.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(path.to_owned());
    }
    let name = image_name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Dispatches `EngineCommand::SuspendProcess` or `EngineCommand::ResumeProcess`.
pub(crate) fn dispatch_suspend_or_resume(
    store: &Entity<UiStore>,
    key: ProcessKey,
    currently_suspended: bool,
    cx: &mut App,
) {
    let cmd = if currently_suspended {
        EngineCommand::ResumeProcess(key)
    } else {
        EngineCommand::SuspendProcess(key)
    };
    let _ = store.read(cx).dispatch_command(cmd);
}

/// Dispatches `EngineCommand::RestartExplorer`.
pub(crate) fn dispatch_restart_explorer(store: &Entity<UiStore>, cx: &mut App) {
    let _ = store
        .read(cx)
        .dispatch_command(EngineCommand::RestartExplorer);
}

/// Dispatches `EngineCommand::IgnoreLeakPath` and persists the ignored path in `settings.toml`.
pub(crate) fn dispatch_ignore_leak_path(store: &Entity<UiStore>, target: String, cx: &mut App) {
    let trimmed = target.trim().to_owned();
    if trimmed.is_empty() {
        return;
    }
    store.update(cx, |s, cx| {
        let is_windows = s.snapshot().platform.kind == PlatformKind::Windows;
        let case_insensitive = is_windows || is_windows_style_path(&trimmed);
        let target_norm = normalize_exe_path_key(&trimmed);
        let _ = s.dispatch_command(EngineCommand::IgnoreLeakPath(trimmed.clone()));
        let _ = s.update_settings(
            |cfg| {
                if !cfg.leak_ignored_paths.iter().any(|p| {
                    let norm = normalize_exe_path_key(p);
                    if case_insensitive {
                        norm.eq_ignore_ascii_case(&target_norm)
                    } else {
                        norm.as_ref() == target_norm.as_ref()
                    }
                }) {
                    cfg.leak_ignored_paths.push(trimmed.clone());
                }
            },
            cx,
        );
    });
}

/// Dispatches `EngineCommand::SetHideSystemProcesses` and persists it in `settings.toml`.
pub(crate) fn dispatch_hide_system_processes(store: &Entity<UiStore>, hidden: bool, cx: &mut App) {
    store.update(cx, |s, cx| {
        let _ = s.dispatch_command(EngineCommand::SetHideSystemProcesses(hidden));
        let _ = s.update_settings(|cfg| cfg.hide_windows_system_processes = hidden, cx);
    });
}
