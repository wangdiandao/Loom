//! Shared process-control eligibility predicates, security/priority formatters,
//! PPL protection guards, and reusable context-menu builders across Processes and Details.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{Icon, IconName, WindowExt as _};
use gpui_kit::{App, Entity, Window};
use loom_engine::slow_lane::is_windows_style_path;
use loom_engine::{EngineCommand, normalize_exe_path_key};
use loom_types::{
    CapabilityFlags, IntegrityLevel, IoPriority, PagePriority, PlatformKind, ProcessKey,
    ProcessLifecycleState, ProcessProtectionLevel, ProcessRule, ProcessStatusFlags,
    SignatureStatus,
};
use loom_ui_kit::format_protection_badge;

use crate::bridge::{UiCommands, UiStore};
use crate::i18n;
use crate::shell::ShellHandle;

use super::rule_dialog::open_process_rule_dialog;

/// Ordered I/O priority hints shown in the `Set I/O priority >` submenu.
pub(crate) const IO_PRIORITY_MENU_ORDER: [IoPriority; 4] = [
    IoPriority::VeryLow,
    IoPriority::Low,
    IoPriority::Normal,
    IoPriority::High,
];

/// Ordered memory page priorities shown in the `Set page priority >` submenu.
pub(crate) const PAGE_PRIORITY_MENU_ORDER: [PagePriority; 6] = [
    PagePriority::Lowest,
    PagePriority::VeryLow,
    PagePriority::Low,
    PagePriority::Medium,
    PagePriority::BelowNormal,
    PagePriority::Normal,
];

/// Returns `true` when `lifecycle` represents a recently exited ghost row that
/// cannot be acted upon.
#[inline]
pub(crate) const fn is_terminated_row(lifecycle: ProcessLifecycleState) -> bool {
    matches!(lifecycle, ProcessLifecycleState::Terminated)
}

/// Returns `true` when this process is protected by the OS kernel (PPL or full Protected Process).
#[inline]
pub(crate) const fn is_ppl_protected(protection: ProcessProtectionLevel) -> bool {
    protection.is_protected()
}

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

/// Lifecycle- and PPL-aware suspend/resume eligibility check.
#[inline]
pub(crate) fn can_suspend_or_resume_live_process(
    pid: u32,
    status: ProcessStatusFlags,
    lifecycle: ProcessLifecycleState,
    protection: ProcessProtectionLevel,
    capabilities: CapabilityFlags,
) -> bool {
    !is_terminated_row(lifecycle)
        && !protection.is_protected()
        && can_suspend_or_resume_process(pid, status, capabilities)
}

/// Returns `true` when `Close window` can be dispatched for a process row.
#[inline]
pub(crate) fn can_close_process_window(
    status: ProcessStatusFlags,
    lifecycle: ProcessLifecycleState,
    protection: ProcessProtectionLevel,
) -> bool {
    !is_terminated_row(lifecycle)
        && !protection.is_protected()
        && !status.intersects(
            ProcessStatusFlags::SYSTEM_IDLE
                | ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED
                | ProcessStatusFlags::CRITICAL,
        )
}

/// Returns `true` when `Restart process` can be dispatched for a process row.
#[inline]
pub(crate) fn can_restart_process(
    status: ProcessStatusFlags,
    lifecycle: ProcessLifecycleState,
    protection: ProcessProtectionLevel,
    has_exe_path: bool,
) -> bool {
    has_exe_path
        && !is_terminated_row(lifecycle)
        && !protection.is_protected()
        && !status.intersects(
            ProcessStatusFlags::SYSTEM_IDLE
                | ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED
                | ProcessStatusFlags::CRITICAL,
        )
}

/// Returns `true` when I/O priority or memory page priority can be modified for a process row.
#[inline]
pub(crate) fn can_set_io_or_page_priority(
    status: ProcessStatusFlags,
    lifecycle: ProcessLifecycleState,
    protection: ProcessProtectionLevel,
    capabilities: CapabilityFlags,
) -> bool {
    capabilities.contains(CapabilityFlags::IO_PAGE_PRIORITY)
        && !is_terminated_row(lifecycle)
        && !protection.is_protected()
        && !status.intersects(
            ProcessStatusFlags::SYSTEM_IDLE
                | ProcessStatusFlags::KERNEL
                | ProcessStatusFlags::PROTECTED,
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

/// Returns the preferred rule match target (full normalized path if known, else image name).
pub(crate) fn rule_target_for_process(exe_path: Option<&str>, image_name: &str) -> Option<String> {
    leak_ignore_target(exe_path, image_name)
}

/// Finds an existing [`ProcessRule`] matching `exe_path` (preferred) or `image_name`
/// (case-insensitively), regardless of whether the rule is currently enabled.
pub(crate) fn find_matching_process_rule<'a>(
    rules: &'a [ProcessRule],
    exe_path: Option<&str>,
    image_name: &str,
) -> Option<&'a ProcessRule> {
    if let Some(path) = exe_path.map(str::trim).filter(|s| !s.is_empty())
        && let Some(rule) = rules
            .iter()
            .find(|r| r.exe_name_or_path.trim().eq_ignore_ascii_case(path))
    {
        return Some(rule);
    }
    let name = image_name.trim();
    if !name.is_empty() {
        return rules
            .iter()
            .find(|r| r.exe_name_or_path.trim().eq_ignore_ascii_case(name));
    }
    None
}

// ---------------------------------------------------------------------------
// Localized security, priority, integrity, and PPL formatting helpers
// ---------------------------------------------------------------------------

/// Returns the localized display label for an [`IoPriority`].
pub(crate) fn io_priority_label(priority: IoPriority) -> String {
    match priority {
        IoPriority::VeryLow => i18n::tr("security.io_very_low"),
        IoPriority::Low => i18n::tr("security.io_low"),
        IoPriority::Normal => i18n::tr("security.io_normal"),
        IoPriority::High => i18n::tr("security.io_high"),
    }
}

/// Returns the localized display label for a [`PagePriority`].
pub(crate) fn page_priority_label(priority: PagePriority) -> String {
    match priority {
        PagePriority::Lowest => i18n::tr("security.page_lowest"),
        PagePriority::VeryLow => i18n::tr("security.page_very_low"),
        PagePriority::Low => i18n::tr("security.page_low"),
        PagePriority::Medium => i18n::tr("security.page_medium"),
        PagePriority::BelowNormal => i18n::tr("security.page_below_normal"),
        PagePriority::Normal => i18n::tr("security.page_normal"),
    }
}

/// Returns the localized display label for a [`SignatureStatus`] (optionally including signer CN).
pub(crate) fn signature_status_label(status: SignatureStatus, signer: Option<&str>) -> String {
    match status {
        SignatureStatus::Verified => {
            if let Some(cn) = signer.map(str::trim).filter(|s| !s.is_empty()) {
                rust_i18n::t!("security.sig_verified_by", signer = cn).into_owned()
            } else {
                i18n::tr("security.sig_verified")
            }
        }
        SignatureStatus::Unsigned => i18n::tr("security.sig_unsigned"),
        SignatureStatus::Invalid => i18n::tr("security.sig_invalid"),
        SignatureStatus::Distrusted => i18n::tr("security.sig_distrusted"),
        SignatureStatus::Unknown => i18n::tr("security.sig_unknown"),
    }
}

/// Returns the compact localized cell label for a [`SignatureStatus`] (without repeating signer CN).
pub(crate) fn signature_status_short_label(status: SignatureStatus) -> String {
    match status {
        SignatureStatus::Verified => i18n::tr("security.sig_verified"),
        SignatureStatus::Unsigned => i18n::tr("security.sig_unsigned"),
        SignatureStatus::Invalid => i18n::tr("security.sig_invalid"),
        SignatureStatus::Distrusted => i18n::tr("security.sig_distrusted"),
        SignatureStatus::Unknown => i18n::tr("security.sig_unknown"),
    }
}

/// Returns the localized display label for an [`IntegrityLevel`].
pub(crate) fn integrity_level_label(level: IntegrityLevel) -> String {
    match level {
        IntegrityLevel::Untrusted => i18n::tr("security.integrity_untrusted"),
        IntegrityLevel::Low => i18n::tr("security.integrity_low"),
        IntegrityLevel::Medium => i18n::tr("security.integrity_medium"),
        IntegrityLevel::MediumPlus => i18n::tr("security.integrity_medium_plus"),
        IntegrityLevel::High => i18n::tr("security.integrity_high"),
        IntegrityLevel::System => i18n::tr("security.integrity_system"),
        IntegrityLevel::Protected => i18n::tr("security.integrity_protected"),
        IntegrityLevel::Unknown => i18n::tr("security.integrity_unknown"),
    }
}

/// Returns the localized hover tooltip explaining kernel PPL protection for `protection`.
pub(crate) fn protection_tooltip_text(protection: ProcessProtectionLevel) -> Option<String> {
    let badge = format_protection_badge(protection)?;
    Some(rust_i18n::t!("security.ppl_tooltip", level = badge.as_str()).into_owned())
}

/// Returns the localized warning notice explaining that Windows kernel PPL protection blocks control ops.
pub(crate) fn protection_notice_text(protection: ProcessProtectionLevel) -> Option<String> {
    let badge = format_protection_badge(protection)?;
    Some(rust_i18n::t!("security.ppl_notice", level = badge.as_str()).into_owned())
}

/// Surfaces a non-fatal warning toast explaining why control actions are blocked on a PPL process
/// instead of misleading the user into a futile UAC elevation prompt.
pub(crate) fn notify_ppl_protected(
    protection: ProcessProtectionLevel,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(notice) = protection_notice_text(protection) {
        window.push_notification(Notification::warning(notice), cx);
    }
}

// ---------------------------------------------------------------------------
// Command dispatchers
// ---------------------------------------------------------------------------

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

/// Dispatches local SHA-256 computation on the slow lane and shows an unobtrusive progress toast.
///
/// Completion is handled centrally by `AppShell` (auto-copying the hex digest + success toast).
pub(crate) fn dispatch_copy_sha256(
    store: &Entity<UiStore>,
    path: PathBuf,
    display_name: &str,
    window: &mut Window,
    cx: &mut App,
) -> u64 {
    let req_id = UiCommands::compute_file_sha256(store, path, cx);
    let msg = rust_i18n::t!("processes.sha256_computing", name = display_name).into_owned();
    window.push_notification(Notification::info(msg), cx);
    req_id
}

/// Launches the user's default browser to VirusTotal's search page for `query` (zero uploads).
pub(crate) fn dispatch_search_virustotal(query: &str, window: &mut Window, cx: &mut App) {
    if let Err(err) = UiCommands::search_virustotal(query) {
        window.push_notification(Notification::error(err.to_string()), cx);
    }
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

// ---------------------------------------------------------------------------
// Shared context-menu target & item builders (Processes & Details)
// ---------------------------------------------------------------------------

/// Row metadata snapshot required by shared context-menu item builders.
#[derive(Debug, Clone)]
pub(crate) struct SharedProcessMenuTarget {
    /// Composite process key.
    pub(crate) key: ProcessKey,
    /// Image name (e.g., `"notepad.exe"`).
    pub(crate) name: Arc<str>,
    /// Resolved executable path, when known.
    pub(crate) exe_path: Option<Arc<str>>,
    /// Dynamic process status flags.
    pub(crate) status: ProcessStatusFlags,
    /// Transient process lifecycle state (`Normal` / `New` / `Terminated`).
    pub(crate) lifecycle: ProcessLifecycleState,
    /// Kernel protection level (None / PPL / Protected).
    pub(crate) protection: ProcessProtectionLevel,
    /// Current I/O priority, when known.
    pub(crate) io_priority: Option<IoPriority>,
    /// Current page priority, when known.
    pub(crate) page_priority: Option<PagePriority>,
}

/// Appends the **Inspect process...** item to `menu`.
pub(crate) fn append_inspect_process_item(
    menu: PopupMenu,
    shell: &ShellHandle,
    key: ProcessKey,
    lifecycle: ProcessLifecycleState,
) -> PopupMenu {
    let shell_inspect = shell.clone();
    let is_terminated = is_terminated_row(lifecycle);
    menu.item(
        PopupMenuItem::new(i18n::tr("processes.menu_inspect"))
            .icon(Icon::new(AssetIconName::Activity))
            .disabled(is_terminated)
            .on_click(move |_, window, cx| {
                shell_inspect.open_process_inspector(key, window, cx);
            }),
    )
}

/// Appends **Close window** and **Restart process** items to `menu`.
pub(crate) fn append_close_and_restart_items(
    menu: PopupMenu,
    store: &Entity<UiStore>,
    target: &SharedProcessMenuTarget,
) -> PopupMenu {
    let key = target.key;
    let can_close = can_close_process_window(target.status, target.lifecycle, target.protection);
    let can_restart = can_restart_process(
        target.status,
        target.lifecycle,
        target.protection,
        target.exe_path.is_some(),
    );

    let store_close = store.clone();
    let store_restart = store.clone();

    menu.item(
        PopupMenuItem::new(i18n::tr("processes.menu_close_window"))
            .icon(IconName::Close)
            .disabled(!can_close)
            .on_click(move |_, _, cx| {
                UiCommands::close_process_window(&store_close, key, cx);
            }),
    )
    .item(
        PopupMenuItem::new(i18n::tr("processes.menu_restart_process"))
            .icon(Icon::new(AssetIconName::RotateCw))
            .disabled(!can_restart)
            .on_click(move |_, _, cx| {
                UiCommands::restart_process(&store_restart, key, cx);
            }),
    )
}

/// Appends `Set I/O priority >` and `Set page priority >` submenus when
/// [`CapabilityFlags::IO_PAGE_PRIORITY`] is advertised.
pub(crate) fn append_io_page_priority_submenus(
    mut menu: PopupMenu,
    store: &Entity<UiStore>,
    target: &SharedProcessMenuTarget,
    capabilities: CapabilityFlags,
    window: &mut Window,
    cx: &mut App,
) -> PopupMenu {
    if !capabilities.contains(CapabilityFlags::IO_PAGE_PRIORITY) {
        return menu;
    }

    let key = target.key;
    let allowed = can_set_io_or_page_priority(
        target.status,
        target.lifecycle,
        target.protection,
        capabilities,
    );
    let current_io = target.io_priority;
    let current_page = target.page_priority;

    let store_io = store.clone();
    let io_submenu = PopupMenu::build(window, cx, move |mut sub, _window, _cx| {
        for level in IO_PRIORITY_MENU_ORDER {
            let store_level = store_io.clone();
            sub = sub.item(
                PopupMenuItem::new(io_priority_label(level))
                    .checked(current_io == Some(level))
                    .disabled(!allowed)
                    .on_click(move |_, _, cx| {
                        UiCommands::set_io_priority(&store_level, key, level, cx);
                    }),
            );
        }
        sub
    });

    let store_page = store.clone();
    let page_submenu = PopupMenu::build(window, cx, move |mut sub, _window, _cx| {
        for level in PAGE_PRIORITY_MENU_ORDER {
            let store_level = store_page.clone();
            sub = sub.item(
                PopupMenuItem::new(page_priority_label(level))
                    .checked(current_page == Some(level))
                    .disabled(!allowed)
                    .on_click(move |_, _, cx| {
                        UiCommands::set_page_priority(&store_level, key, level, cx);
                    }),
            );
        }
        sub
    });

    menu = menu
        .item(
            PopupMenuItem::submenu(i18n::tr("processes.menu_io_priority"), io_submenu)
                .icon(IconName::ChevronsUpDown),
        )
        .item(
            PopupMenuItem::submenu(i18n::tr("processes.menu_page_priority"), page_submenu)
                .icon(IconName::ChevronsUpDown),
        );
    menu
}

/// Appends **Copy SHA-256**, **Search on VirusTotal**, and **Save / Edit policy rule...**
/// items to `menu`.
pub(crate) fn append_security_and_rule_items(
    menu: PopupMenu,
    store: &Entity<UiStore>,
    target: &SharedProcessMenuTarget,
    cx: &App,
) -> PopupMenu {
    let is_terminated = is_terminated_row(target.lifecycle);
    let has_exe_path = target
        .exe_path
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());

    let has_existing_rule = {
        let rules = &store.read(cx).settings().process_rules;
        find_matching_process_rule(rules, target.exe_path.as_deref(), &target.name).is_some()
    };
    let rule_label = if has_existing_rule {
        i18n::tr("processes.menu_edit_rule")
    } else {
        i18n::tr("processes.menu_save_rule")
    };
    let can_save_rule = !is_terminated
        && rule_target_for_process(target.exe_path.as_deref(), &target.name).is_some();

    let store_sha = store.clone();
    let sha_path = target.exe_path.clone();
    let sha_name = target.name.to_string();

    let vt_query = target.name.trim().to_owned();
    let can_vt = !is_terminated && !vt_query.is_empty();

    let store_rule = store.clone();
    let rule_path = target.exe_path.clone();
    let rule_name = target.name.to_string();

    menu.item(
        PopupMenuItem::new(i18n::tr("processes.menu_copy_sha256"))
            .icon(Icon::new(AssetIconName::Copy))
            .disabled(is_terminated || !has_exe_path)
            .on_click(move |_, window, cx| {
                if let Some(ref p) = sha_path {
                    dispatch_copy_sha256(
                        &store_sha,
                        PathBuf::from(p.as_ref()),
                        &sha_name,
                        window,
                        cx,
                    );
                }
            }),
    )
    .item(
        PopupMenuItem::new(i18n::tr("processes.menu_search_virustotal"))
            .icon(Icon::new(AssetIconName::ExternalLink))
            .disabled(!can_vt)
            .on_click(move |_, window, cx| {
                dispatch_search_virustotal(&vt_query, window, cx);
            }),
    )
    .item(
        PopupMenuItem::new(rule_label)
            .icon(IconName::Settings2)
            .disabled(!can_save_rule)
            .on_click(move |_, window, cx| {
                open_process_rule_dialog(
                    store_rule.clone(),
                    rule_path.as_deref(),
                    &rule_name,
                    window,
                    cx,
                );
            }),
    )
}
