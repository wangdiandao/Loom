//! On-demand 4-tab Process Inspector vertical feature slice gated strictly by an
//! RAII [`ScopedMonitorLease`] on [`MonitorDomain::ProcessInspector`].
//!
//! Acquires the inspector lease and dispatches `SetInspectedProcess(Some(key))` on open,
//! and drops the lease + clears `SetInspectedProcess(None)` immediately on close so
//! closing the inspector incurs zero background polling or handle probing.

mod general_tab;
mod modules_files_tab;
mod network_tab;
mod threads_tab;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use loom_engine::{EngineCommand, EngineCoordinator};
use loom_pal::NativeBackend;
use loom_types::{
    CapabilityFlags, InspectorSectionState, MonitorDomain, ProcessInspectorSlice, ProcessKey,
    SortDirection,
};
use loom_ui_kit::CachedSemanticColors;

use crate::bridge::{ScopedMonitorLease, UiCommandResultEvent, UiCommands, UiStore, UiStoreEvent};
use crate::features::table_columns::dispatch_copy_sha256;
use crate::i18n;
use crate::shell::ShellHandle;

use self::general_tab::{render_general_tab, resolve_live_process_metadata};
use self::modules_files_tab::{ModulesFilesSubView, render_modules_files_tab};
use self::network_tab::render_network_tab;
use self::threads_tab::{ThreadSortColumn, render_threads_tab};

/// Active tab inside [`ProcessInspectorView`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InspectorTab {
    #[default]
    General,
    Threads,
    Network,
    ModulesFiles,
}

impl InspectorTab {
    #[inline]
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::General => 0,
            Self::Threads => 1,
            Self::Network => 2,
            Self::ModulesFiles => 3,
        }
    }

    #[inline]
    pub(crate) const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::General,
            1 => Self::Threads,
            2 => Self::Network,
            _ => Self::ModulesFiles,
        }
    }
}

/// Renders a clean state placeholder for `NotLoaded`, `Unsupported`, `AccessDenied`,
/// and `Failed` inspector sections, returning `None` when [`InspectorSectionState::Loaded`].
pub(super) fn render_section_state_placeholder(
    state: InspectorSectionState,
    store: &Entity<UiStore>,
    cx: &App,
) -> Option<AnyElement> {
    let theme = cx.theme();
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let warning = theme.warning;
    let danger = theme.danger;
    let radius = theme.radius;

    match state {
        InspectorSectionState::Loaded => None,
        InspectorSectionState::NotLoaded => Some(
            h_flex()
                .w_full()
                .py_8()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Spinner::new().small().color(muted_fg))
                .child(
                    div()
                        .text_sm()
                        .text_color(muted_fg)
                        .child(i18n::tr("inspector.loading")),
                )
                .into_any_element(),
        ),
        InspectorSectionState::Unsupported => Some(
            h_flex()
                .w_full()
                .p_3()
                .items_center()
                .gap_2()
                .rounded(radius)
                .bg(theme.muted.opacity(0.45))
                .child(Icon::new(IconName::Info).small().text_color(muted_fg))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .child(i18n::tr("inspector.unsupported")),
                )
                .into_any_element(),
        ),
        InspectorSectionState::AccessDenied => {
            let store_elev = store.clone();
            let can_elevate = store
                .read(cx)
                .capabilities()
                .contains(CapabilityFlags::ELEVATION_RELAUNCH);
            Some(
                h_flex()
                    .w_full()
                    .p_3()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .rounded(radius)
                    .bg(warning.opacity(0.14))
                    .border_1()
                    .border_color(warning.opacity(0.35))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .small()
                                    .text_color(warning),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(fg)
                                    .child(i18n::tr("inspector.access_denied")),
                            ),
                    )
                    .when(can_elevate, |el| {
                        el.child(
                            Button::new("inspector-section-relaunch-admin")
                                .xsmall()
                                .primary()
                                .label(i18n::tr("uac.action"))
                                .on_click(move |_, window, cx| {
                                    UiCommands::relaunch_elevated(&store_elev, "processes", cx);
                                    window.close_dialog(cx);
                                }),
                        )
                    })
                    .into_any_element(),
            )
        }
        InspectorSectionState::Failed => Some(
            h_flex()
                .w_full()
                .p_3()
                .items_center()
                .gap_2()
                .rounded(radius)
                .bg(danger.opacity(0.12))
                .border_1()
                .border_color(danger.opacity(0.35))
                .child(Icon::new(IconName::CircleAlert).small().text_color(danger))
                .child(
                    div()
                        .text_xs()
                        .text_color(danger)
                        .child(i18n::tr("inspector.load_failed")),
                )
                .into_any_element(),
        ),
    }
}

/// Interactive 4-tab Process Inspector entity hosted inside a `gpui-kit` `Dialog`.
pub(crate) struct ProcessInspectorView {
    store: Entity<UiStore>,
    coordinator: Arc<EngineCoordinator<NativeBackend>>,
    shell: ShellHandle,
    target_key: ProcessKey,
    inspector_lease: Option<ScopedMonitorLease>,
    active_tab: InspectorTab,
    modules_sub_view: ModulesFilesSubView,
    thread_sort_col: ThreadSortColumn,
    thread_sort_dir: SortDirection,
    slice: Arc<ProcessInspectorSlice>,
    last_rev: u64,
    computed_sha256: Option<String>,
    pending_sha256_req_id: Option<u64>,
    semantic_colors: CachedSemanticColors,
    _subscriptions: Vec<Subscription>,
}

impl Drop for ProcessInspectorView {
    fn drop(&mut self) {
        if self.inspector_lease.take().is_some() {
            let _ = self
                .coordinator
                .send_command(EngineCommand::SetInspectedProcess(None));
        }
    }
}

impl ProcessInspectorView {
    /// Creates a new [`ProcessInspectorView`], acquiring `MonitorDomain::ProcessInspector`
    /// and setting the inspected target on the engine.
    pub(crate) fn new(
        key: ProcessKey,
        store: Entity<UiStore>,
        shell: ShellHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let (lease, coordinator, slice) = {
            let s = store.read(cx);
            (
                s.acquire_lease(MonitorDomain::ProcessInspector),
                Arc::clone(s.coordinator()),
                s.process_inspector(),
            )
        };
        let last_rev = slice.revision;
        UiCommands::set_inspected_process(&store, Some(key), cx);

        let mut subscriptions = Vec::with_capacity(2);
        subscriptions.push(cx.subscribe(
            &store,
            |this, store, event: &UiStoreEvent, cx| match event {
                UiStoreEvent::SnapshotUpdated(revs) => {
                    if revs.process_inspector != this.last_rev {
                        this.last_rev = revs.process_inspector;
                        this.slice = store.read(cx).process_inspector();
                        cx.notify();
                    }
                }
                UiStoreEvent::SettingsChanged => {
                    cx.notify();
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe(
            &store,
            |this, _store, event: &UiCommandResultEvent, cx| {
                if let UiCommandResultEvent::FileSha256Computed {
                    request_id, sha256, ..
                } = event
                    && this.pending_sha256_req_id == Some(*request_id)
                {
                    this.computed_sha256 = Some(sha256.clone());
                    this.pending_sha256_req_id = None;
                    cx.notify();
                }
            },
        ));

        Self {
            store,
            coordinator,
            shell,
            target_key: key,
            inspector_lease: Some(lease),
            active_tab: InspectorTab::General,
            modules_sub_view: ModulesFilesSubView::Modules,
            thread_sort_col: ThreadSortColumn::Cpu,
            thread_sort_dir: SortDirection::Descending,
            slice,
            last_rev,
            computed_sha256: None,
            pending_sha256_req_id: None,
            semantic_colors: CachedSemanticColors::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Explicitly drops the RAII `ProcessInspector` lease and clears the engine target.
    pub(crate) fn release_lease(&mut self, cx: &mut Context<Self>) {
        if self.inspector_lease.take().is_some() {
            UiCommands::set_inspected_process(&self.store, None, cx);
        }
    }

    /// Switches the active inspector tab.
    pub(crate) fn select_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.active_tab != tab {
            self.active_tab = tab;
            cx.notify();
        }
    }

    /// Returns the currently selected inspector tab.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn active_tab(&self) -> InspectorTab {
        self.active_tab
    }

    /// Returns `true` while this inspector holds an active `ProcessInspector` lease.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn has_active_lease(&self) -> bool {
        self.inspector_lease.is_some()
    }

    fn set_modules_sub_view(&mut self, sub_view: ModulesFilesSubView, cx: &mut Context<Self>) {
        if self.modules_sub_view != sub_view {
            self.modules_sub_view = sub_view;
            cx.notify();
        }
    }

    fn toggle_thread_sort(&mut self, col: ThreadSortColumn, cx: &mut Context<Self>) {
        if self.thread_sort_col == col {
            self.thread_sort_dir = self.thread_sort_dir.toggle();
        } else {
            self.thread_sort_col = col;
            self.thread_sort_dir = match col {
                ThreadSortColumn::Cpu | ThreadSortColumn::CpuTime | ThreadSortColumn::Priority => {
                    SortDirection::Descending
                }
                ThreadSortColumn::Tid | ThreadSortColumn::State => SortDirection::Ascending,
            };
        }
        cx.notify();
    }

    fn trigger_compute_sha256(
        &mut self,
        path: PathBuf,
        display_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let req_id = dispatch_copy_sha256(&self.store, path, display_name, window, cx);
        self.pending_sha256_req_id = Some(req_id);
        cx.notify();
    }

    fn trigger_refresh(&self, cx: &mut Context<Self>) {
        UiCommands::refresh_process_inspector(&self.store, true, cx);
    }
}

impl Render for ProcessInspectorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live_meta = {
            let snap = self.store.read(cx).snapshot();
            resolve_live_process_metadata(snap, self.target_key)
        };
        let proc_name = live_meta
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("PID {}", self.target_key.pid));

        let (fg, muted_fg, muted_bg, warning, border, radius, mono_font, semantic) = {
            let theme = cx.theme();
            (
                theme.foreground,
                theme.muted_foreground,
                theme.muted,
                theme.warning,
                theme.border,
                theme.radius,
                theme.mono_font_family.clone(),
                self.semantic_colors.get_copy(theme),
            )
        };
        let target_exited = self.slice.target_exited;
        let active_tab = self.active_tab;

        let tab_body = match active_tab {
            InspectorTab::General => render_general_tab(self, &live_meta, &semantic, cx),
            InspectorTab::Threads => render_threads_tab(self, cx),
            InspectorTab::Network => render_network_tab(self, cx),
            InspectorTab::ModulesFiles => render_modules_files_tab(self, &proc_name, cx),
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(fg)
                                    .child(proc_name),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(radius)
                                    .bg(muted_bg.opacity(0.65))
                                    .text_xs()
                                    .font_family(mono_font)
                                    .text_color(muted_fg)
                                    .child(format!("PID {}", self.target_key.pid)),
                            ),
                    )
                    .child(
                        Button::new("inspector-refresh")
                            .xsmall()
                            .outline()
                            .icon(Icon::new(AssetIconName::RotateCw))
                            .label(i18n::tr("inspector.refresh"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_refresh(cx);
                            })),
                    ),
            )
            .when(target_exited, |col| {
                col.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded(radius)
                        .bg(warning.opacity(0.14))
                        .border_1()
                        .border_color(warning.opacity(0.4))
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .small()
                                .text_color(warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(fg)
                                .child(i18n::tr("inspector.target_exited")),
                        ),
                )
            })
            .child(
                div().w_full().border_b_1().border_color(border).child(
                    TabBar::new("process-inspector-tabs")
                        .underline()
                        .selected_index(active_tab.index())
                        .on_click(cx.listener(|this, idx: &usize, _, cx| {
                            this.select_tab(InspectorTab::from_index(*idx), cx);
                        }))
                        .child(Tab::new().label(i18n::tr("inspector.tab_general")))
                        .child(Tab::new().label(i18n::tr("inspector.tab_threads")))
                        .child(Tab::new().label(i18n::tr("inspector.tab_network")))
                        .child(Tab::new().label(i18n::tr("inspector.tab_modules_files"))),
                ),
            )
            .child(div().w_full().h(px(380.)).min_h_0().child(tab_body))
            .child(
                DialogFooter::new().child(
                    Button::new("inspector-close")
                        .primary()
                        .label(i18n::tr("common.close"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.release_lease(cx);
                            window.close_dialog(cx);
                        })),
                ),
            )
    }
}

/// Opens the on-demand 4-tab Process Inspector modal dialog inside `gpui-kit`'s `Root` dialog layer.
///
/// Acquires an RAII [`MonitorDomain::ProcessInspector`] lease on open and releases it immediately
/// on close (via Close button, Escape, backdrop click, or entity drop).
#[allow(dead_code)]
pub(crate) fn open_process_inspector_dialog(
    key: ProcessKey,
    store: Entity<UiStore>,
    shell: ShellHandle,
    window: &mut Window,
    cx: &mut App,
) {
    let dialog_title = {
        let snap = store.read(cx).snapshot();
        let meta = resolve_live_process_metadata(snap, key);
        match meta.name.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(name) => {
                rust_i18n::t!("inspector.title_with_proc", name = name, pid = key.pid).into_owned()
            }
            None => i18n::tr("inspector.title"),
        }
    };

    let inspector_view = cx.new(|cx| ProcessInspectorView::new(key, store, shell, cx));
    let view_on_close = inspector_view.clone();

    window.open_dialog(cx, move |dialog, _window, _cx| {
        let close_view = view_on_close.clone();
        dialog
            .w(px(760.))
            .centered()
            .title(dialog_title.clone())
            .on_close(move |_, _, cx| {
                close_view.update(cx, |this, cx| {
                    this.release_lease(cx);
                });
            })
            .child(inspector_view.clone())
    });
}
