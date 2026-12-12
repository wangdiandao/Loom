//! Threads tab for the on-demand Process Inspector with sortable columns and
//! per-thread Suspend (confirmed) / Resume controls.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use loom_types::{CapabilityFlags, ProcessThreadInfo, SortDirection, ThreadState};
use loom_ui_kit::{format_cpu_time, format_hex_address, format_permille};

use crate::bridge::{UiCommands, UiStore};
use crate::i18n;

use super::{ProcessInspectorView, render_section_state_placeholder};

/// Sortable columns inside the Process Inspector Threads tab.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadSortColumn {
    Tid,
    State,
    Priority,
    #[default]
    Cpu,
    CpuTime,
}

/// Formats a [`ThreadState`] and optional kernel wait reason code concisely.
pub(super) fn format_thread_state(state: ThreadState, wait_reason: u32) -> String {
    let base = match state {
        ThreadState::Initialized => "Initialized",
        ThreadState::Ready => "Ready",
        ThreadState::Running => "Running",
        ThreadState::Standby => "Standby",
        ThreadState::Terminated => "Terminated",
        ThreadState::Waiting => "Waiting",
        ThreadState::Transition => "Transition",
        ThreadState::DeferredReady => "DeferredReady",
        ThreadState::GateWait => "GateWait",
        ThreadState::Unknown => "Unknown",
    };
    if state == ThreadState::Waiting && wait_reason != 0 {
        format!("{base} ({wait_reason})")
    } else {
        base.to_owned()
    }
}

/// Sorts a mutable slice of [`ProcessThreadInfo`] deterministically by `col` and `dir`.
pub(super) fn sort_threads(
    threads: &mut [ProcessThreadInfo],
    col: ThreadSortColumn,
    dir: SortDirection,
) {
    threads.sort_by(|a, b| {
        let ord = match col {
            ThreadSortColumn::Tid => a.tid.cmp(&b.tid),
            ThreadSortColumn::State => (a.state as u8)
                .cmp(&(b.state as u8))
                .then_with(|| a.wait_reason.cmp(&b.wait_reason)),
            ThreadSortColumn::Priority => a.priority.cmp(&b.priority),
            ThreadSortColumn::Cpu => a.cpu_permille.cmp(&b.cpu_permille),
            ThreadSortColumn::CpuTime => a.cpu_time_100ns.cmp(&b.cpu_time_100ns),
        };
        let directed = match dir {
            SortDirection::Ascending => ord,
            SortDirection::Descending => ord.reverse(),
        };
        directed.then_with(|| a.tid.cmp(&b.tid))
    });
}

fn open_suspend_thread_confirm(
    store: Entity<UiStore>,
    tid: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let confirmed = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, _window, cx| {
        let store_ok = store.clone();
        let store_btn = store.clone();
        let confirmed_ok = Rc::clone(&confirmed);
        let confirmed_btn = Rc::clone(&confirmed);
        let fg = cx.theme().foreground;
        let msg = rust_i18n::t!("inspector.thread_suspend_confirm_message", tid = tid).into_owned();

        dialog
            .w(px(420.))
            .centered()
            .title(i18n::tr("inspector.thread_suspend_confirm_title"))
            .child(div().text_sm().text_color(fg).child(msg))
            .on_ok(move |_, _, cx| {
                if !confirmed_ok.replace(true) {
                    UiCommands::suspend_thread(&store_ok, tid, cx);
                }
                true
            })
            .footer(
                DialogFooter::new()
                    .gap_2()
                    .child(
                        Button::new("inspector-thread-suspend-cancel")
                            .outline()
                            .label(i18n::tr("common.cancel"))
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("inspector-thread-suspend-ok")
                            .danger()
                            .label(i18n::tr("inspector.thread_suspend"))
                            .on_click(move |_, window, cx| {
                                if !confirmed_btn.replace(true) {
                                    UiCommands::suspend_thread(&store_btn, tid, cx);
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

pub(super) fn render_threads_tab(
    view: &ProcessInspectorView,
    cx: &mut Context<ProcessInspectorView>,
) -> AnyElement {
    let slice = &view.slice;
    if let Some(placeholder) =
        render_section_state_placeholder(slice.threads_state, &view.store, cx)
    {
        return placeholder;
    }

    let theme = cx.theme();
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let border = theme.border;
    let header_bg = theme.secondary.opacity(0.45);
    let mono_font = theme.mono_font_family.clone();

    if slice.data.threads.is_empty() {
        return v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .text_sm()
                    .text_color(muted_fg)
                    .child(i18n::tr("inspector.threads_empty")),
            )
            .into_any_element();
    }

    let mut threads = slice.data.threads.clone();
    sort_threads(&mut threads, view.thread_sort_col, view.thread_sort_dir);

    let can_control_threads = !slice.target_exited
        && !slice.data.security.protection.is_protected()
        && view
            .store
            .read(cx)
            .capabilities()
            .contains(CapabilityFlags::SUSPEND_RESUME);

    let sort_col = view.thread_sort_col;
    let sort_dir = view.thread_sort_dir;
    let sort_indicator = |col: ThreadSortColumn| -> &'static str {
        if sort_col != col {
            ""
        } else if sort_dir == SortDirection::Ascending {
            " ▲"
        } else {
            " ▼"
        }
    };

    let header = h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .bg(header_bg)
        .border_b_1()
        .border_color(border)
        .text_xs()
        .font_medium()
        .text_color(muted_fg)
        .child(
            div()
                .id("insp-th-tid")
                .w(px(64.))
                .flex_shrink_0()
                .cursor_pointer()
                .when(sort_col == ThreadSortColumn::Tid, |d| {
                    d.text_color(fg).font_semibold()
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_thread_sort(ThreadSortColumn::Tid, cx);
                }))
                .child(format!(
                    "{}{}",
                    i18n::tr("inspector.threads_col_tid"),
                    sort_indicator(ThreadSortColumn::Tid)
                )),
        )
        .child(
            div()
                .id("insp-th-state")
                .w(px(124.))
                .flex_shrink_0()
                .cursor_pointer()
                .when(sort_col == ThreadSortColumn::State, |d| {
                    d.text_color(fg).font_semibold()
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_thread_sort(ThreadSortColumn::State, cx);
                }))
                .child(format!(
                    "{}{}",
                    i18n::tr("inspector.threads_col_state"),
                    sort_indicator(ThreadSortColumn::State)
                )),
        )
        .child(
            div()
                .id("insp-th-prio")
                .w(px(68.))
                .flex_shrink_0()
                .cursor_pointer()
                .when(sort_col == ThreadSortColumn::Priority, |d| {
                    d.text_color(fg).font_semibold()
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_thread_sort(ThreadSortColumn::Priority, cx);
                }))
                .child(format!(
                    "{}{}",
                    i18n::tr("inspector.threads_col_priority"),
                    sort_indicator(ThreadSortColumn::Priority)
                )),
        )
        .child(
            div()
                .id("insp-th-cpu")
                .w(px(64.))
                .flex_shrink_0()
                .cursor_pointer()
                .when(sort_col == ThreadSortColumn::Cpu, |d| {
                    d.text_color(fg).font_semibold()
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_thread_sort(ThreadSortColumn::Cpu, cx);
                }))
                .child(format!(
                    "{}{}",
                    i18n::tr("inspector.threads_col_cpu"),
                    sort_indicator(ThreadSortColumn::Cpu)
                )),
        )
        .child(
            div()
                .id("insp-th-cputime")
                .w(px(84.))
                .flex_shrink_0()
                .cursor_pointer()
                .when(sort_col == ThreadSortColumn::CpuTime, |d| {
                    d.text_color(fg).font_semibold()
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_thread_sort(ThreadSortColumn::CpuTime, cx);
                }))
                .child(format!(
                    "{}{}",
                    i18n::tr("inspector.threads_col_cpu_time"),
                    sort_indicator(ThreadSortColumn::CpuTime)
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(i18n::tr("inspector.threads_col_start_addr")),
        )
        .child(
            div()
                .w(px(148.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.threads_col_actions")),
        );

    let suspend_label = i18n::tr("inspector.thread_suspend");
    let resume_label = i18n::tr("inspector.thread_resume");
    let store = view.store.clone();

    let rows = threads.into_iter().map(|t| {
        let tid = t.tid;
        let state_text = format_thread_state(t.state, t.wait_reason);
        let prio_text = format!("{} / {}", t.priority, t.base_priority);
        let cpu_text = format_permille(t.cpu_permille);
        let cpu_time_text = format_cpu_time(t.cpu_time_100ns);
        let addr_text = format_hex_address(t.start_address);
        let store_suspend = store.clone();
        let store_resume = store.clone();
        let s_label = suspend_label.clone();
        let r_label = resume_label.clone();

        h_flex()
            .id(("inspector-thread-row", tid as usize))
            .w_full()
            .items_center()
            .gap_2()
            .px_2p5()
            .py_1()
            .border_b_1()
            .border_color(border.opacity(0.35))
            .text_xs()
            .child(
                div()
                    .w(px(64.))
                    .flex_shrink_0()
                    .font_family(mono_font.clone())
                    .text_color(fg)
                    .child(tid.to_string()),
            )
            .child(
                div()
                    .w(px(124.))
                    .flex_shrink_0()
                    .truncate()
                    .text_color(muted_fg)
                    .child(state_text),
            )
            .child(
                div()
                    .w(px(68.))
                    .flex_shrink_0()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(prio_text),
            )
            .child(
                div()
                    .w(px(64.))
                    .flex_shrink_0()
                    .font_family(mono_font.clone())
                    .text_color(fg)
                    .child(cpu_text),
            )
            .child(
                div()
                    .w(px(84.))
                    .flex_shrink_0()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(cpu_time_text),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(addr_text),
            )
            .child(
                h_flex()
                    .w(px(148.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(("insp-thread-suspend", tid as usize))
                            .xsmall()
                            .outline()
                            .icon(IconName::Pause)
                            .label(s_label)
                            .disabled(!can_control_threads)
                            .on_click(move |_, window, cx| {
                                open_suspend_thread_confirm(store_suspend.clone(), tid, window, cx);
                            }),
                    )
                    .child(
                        Button::new(("insp-thread-resume", tid as usize))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Play)
                            .label(r_label)
                            .disabled(!can_control_threads)
                            .on_click(move |_, _, cx| {
                                UiCommands::resume_thread(&store_resume, tid, cx);
                            }),
                    ),
            )
    });

    v_flex()
        .size_full()
        .min_h_0()
        .border_1()
        .border_color(border)
        .rounded(theme.radius)
        .overflow_hidden()
        .child(header)
        .child(
            v_flex()
                .id("inspector-threads-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scrollbar()
                .children(rows),
        )
        .into_any_element()
}
