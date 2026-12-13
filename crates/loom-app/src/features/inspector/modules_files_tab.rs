//! Modules & Open Files tab for the on-demand Process Inspector with
//! high-risk confirmed remote handle Unlock actions.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use loom_types::CapabilityFlags;
use loom_ui_kit::{format_bytes, format_handle_value, format_hex_address};

use crate::bridge::{UiCommands, UiStore};
use crate::i18n;

use super::{ProcessInspectorView, render_section_state_placeholder};

/// Active sub-view inside the Modules & Open Files tab.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModulesFilesSubView {
    #[default]
    Modules,
    OpenFiles,
}

fn open_force_unlock_confirm(
    store: Entity<UiStore>,
    pid: u32,
    proc_name: String,
    handle_value: usize,
    window: &mut Window,
    cx: &mut App,
) {
    let handle_hex = format_handle_value(handle_value);
    let confirmed = Rc::new(Cell::new(false));

    window.open_dialog(cx, move |dialog, _window, cx| {
        let store_ok = store.clone();
        let store_btn = store.clone();
        let confirmed_ok = Rc::clone(&confirmed);
        let confirmed_btn = Rc::clone(&confirmed);
        let theme = cx.theme();
        let fg = theme.foreground;
        let warning = theme.warning;
        let danger = theme.danger;
        let radius = theme.radius;
        let msg = rust_i18n::t!(
            "file_locks.force_unlock_confirm_message",
            handle = handle_hex.as_str(),
            name = proc_name.as_str(),
            pid = pid
        )
        .into_owned();

        dialog
            .w(px(460.))
            .centered()
            .title(i18n::tr("file_locks.force_unlock_confirm_title"))
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2p5()
                    .p_2p5()
                    .rounded(radius)
                    .bg(warning.opacity(0.14))
                    .border_1()
                    .border_color(warning.opacity(0.4))
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(danger),
                    )
                    .child(div().flex_1().min_w_0().text_xs().text_color(fg).child(msg)),
            )
            .on_ok(move |_, _, cx| {
                if !confirmed_ok.replace(true) {
                    UiCommands::force_close_handle(&store_ok, pid, handle_value, cx);
                }
                true
            })
            .footer(
                DialogFooter::new()
                    .gap_2()
                    .child(
                        Button::new("inspector-unlock-cancel")
                            .outline()
                            .label(i18n::tr("common.cancel"))
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("inspector-unlock-ok")
                            .danger()
                            .label(i18n::tr("file_locks.force_unlock_confirm_action"))
                            .on_click(move |_, window, cx| {
                                if !confirmed_btn.replace(true) {
                                    UiCommands::force_close_handle(
                                        &store_btn,
                                        pid,
                                        handle_value,
                                        cx,
                                    );
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

pub(super) fn render_modules_files_tab(
    view: &ProcessInspectorView,
    proc_name: &str,
    cx: &mut Context<ProcessInspectorView>,
) -> AnyElement {
    let slice = &view.slice;
    let sub_view = view.modules_sub_view;
    let modules_count = slice.data.modules.len();
    let files_count = slice.data.open_files.len();

    let modules_btn_label =
        rust_i18n::t!("inspector.modules_heading", count = modules_count).into_owned();
    let files_btn_label =
        rust_i18n::t!("inspector.files_heading", count = files_count).into_owned();

    let toggle_bar = h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .child(
            Button::new("inspector-sub-modules")
                .xsmall()
                .icon(IconName::File)
                .label(modules_btn_label)
                .map(|b| {
                    if sub_view == ModulesFilesSubView::Modules {
                        b.primary()
                    } else {
                        b.outline()
                    }
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_modules_sub_view(ModulesFilesSubView::Modules, cx);
                })),
        )
        .child(
            Button::new("inspector-sub-files")
                .xsmall()
                .icon(Icon::new(AssetIconName::FileLock))
                .label(files_btn_label)
                .map(|b| {
                    if sub_view == ModulesFilesSubView::OpenFiles {
                        b.primary()
                    } else {
                        b.outline()
                    }
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_modules_sub_view(ModulesFilesSubView::OpenFiles, cx);
                })),
        );

    let body = match sub_view {
        ModulesFilesSubView::Modules => render_modules_list(view, cx),
        ModulesFilesSubView::OpenFiles => render_open_files_list(view, proc_name, cx),
    };

    v_flex()
        .size_full()
        .min_h_0()
        .gap_2()
        .child(toggle_bar)
        .child(div().flex_1().min_h_0().w_full().child(body))
        .into_any_element()
}

fn render_modules_list(
    view: &ProcessInspectorView,
    cx: &mut Context<ProcessInspectorView>,
) -> AnyElement {
    let slice = &view.slice;
    if let Some(placeholder) =
        render_section_state_placeholder(slice.modules_state, &view.store, cx)
    {
        return placeholder;
    }

    let theme = cx.theme();
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let border = theme.border;
    let header_bg = theme.secondary.opacity(0.45);
    let mono_font = theme.mono_font_family.clone();

    if slice.data.modules.is_empty() {
        return v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .text_sm()
                    .text_color(muted_fg)
                    .child(i18n::tr("inspector.modules_empty")),
            )
            .into_any_element();
    }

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
                .w(px(148.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.modules_col_name")),
        )
        .child(
            div()
                .w(px(128.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.modules_col_base")),
        )
        .child(
            div()
                .w(px(76.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.modules_col_size")),
        )
        .child(
            div()
                .w(px(136.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.modules_col_publisher")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(i18n::tr("inspector.modules_col_path")),
        );

    let rows = slice.data.modules.iter().enumerate().map(|(ix, m)| {
        let base_hex = format_hex_address(m.base_address);
        let size_text = format_bytes(m.size_bytes);
        let pub_or_desc = m
            .publisher
            .as_deref()
            .or(m.description.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("—")
            .to_owned();

        h_flex()
            .id(("inspector-module-row", ix))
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
                    .w(px(148.))
                    .flex_shrink_0()
                    .truncate()
                    .font_medium()
                    .text_color(fg)
                    .child(m.name.to_string()),
            )
            .child(
                div()
                    .w(px(128.))
                    .flex_shrink_0()
                    .truncate()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(base_hex),
            )
            .child(
                div()
                    .w(px(76.))
                    .flex_shrink_0()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(size_text),
            )
            .child(
                div()
                    .w(px(136.))
                    .flex_shrink_0()
                    .truncate()
                    .text_color(muted_fg)
                    .child(pub_or_desc),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(m.path.to_string()),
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
                .id("inspector-modules-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scrollbar()
                .children(rows),
        )
        .into_any_element()
}

fn render_open_files_list(
    view: &ProcessInspectorView,
    proc_name: &str,
    cx: &mut Context<ProcessInspectorView>,
) -> AnyElement {
    let slice = &view.slice;
    if let Some(placeholder) =
        render_section_state_placeholder(slice.open_files_state, &view.store, cx)
    {
        return placeholder;
    }

    let theme = cx.theme();
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let border = theme.border;
    let header_bg = theme.secondary.opacity(0.45);
    let mono_font = theme.mono_font_family.clone();

    if slice.data.open_files.is_empty() {
        return v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .text_sm()
                    .text_color(muted_fg)
                    .child(i18n::tr("inspector.files_empty")),
            )
            .into_any_element();
    }

    let force_close_supported = !slice.target_exited
        && !slice.data.security.protection.is_protected()
        && view
            .store
            .read(cx)
            .capabilities()
            .contains(CapabilityFlags::FORCE_CLOSE_HANDLE);
    let unlock_label = i18n::tr("inspector.files_unlock");
    let store = view.store.clone();
    let proc_name_owned = proc_name.to_owned();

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
                .w(px(96.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.files_col_handle")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(i18n::tr("inspector.files_col_path")),
        )
        .child(
            div()
                .w(px(96.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.files_col_actions")),
        );

    let rows = slice.data.open_files.iter().enumerate().map(|(ix, file)| {
        let handle_text = file
            .handle_value
            .map(format_handle_value)
            .unwrap_or_else(|| "—".to_owned());
        let can_unlock =
            force_close_supported && file.can_force_close && file.handle_value.is_some();
        let pid = file.pid;
        let handle_val = file.handle_value.unwrap_or(0);
        let store_unlock = store.clone();
        let p_name = proc_name_owned.clone();
        let u_label = unlock_label.clone();

        h_flex()
            .id(("inspector-file-row", ix))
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
                    .w(px(96.))
                    .flex_shrink_0()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(handle_text),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font.clone())
                    .text_color(fg)
                    .child(file.app_name.to_string()),
            )
            .child(
                div().w(px(96.)).flex_shrink_0().child(
                    Button::new(("insp-file-unlock", ix))
                        .xsmall()
                        .danger()
                        .outline()
                        .icon(Icon::new(AssetIconName::FileLock))
                        .label(u_label)
                        .disabled(!can_unlock)
                        .on_click(move |_, window, cx| {
                            open_force_unlock_confirm(
                                store_unlock.clone(),
                                pid,
                                p_name.clone(),
                                handle_val,
                                window,
                                cx,
                            );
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
                .id("inspector-files-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scrollbar()
                .children(rows),
        )
        .into_any_element()
}
