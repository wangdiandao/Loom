//! General & Security tab for the on-demand Process Inspector.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, ClipboardItem, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, div, prelude::FluentBuilder as _, px,
};
use loom_types::{AppSnapshot, ProcessKey, ProcessRowKind};
use loom_ui_kit::LoomSemanticColors;

use crate::features::table_columns::{
    dispatch_search_virustotal, find_matching_process_rule, integrity_level_label,
    io_priority_label, open_process_rule_dialog, page_priority_label, ppl_protection_pill,
    signature_pill,
};
use crate::i18n;

use super::{ProcessInspectorView, render_section_state_placeholder};

/// Live process metadata resolved from the current [`AppSnapshot`] for the inspector header
/// and General tab.
#[derive(Debug, Clone, Default)]
pub(super) struct ProcessLiveMetadata {
    pub(super) name: Option<Arc<str>>,
    pub(super) exe_path: Option<Arc<str>>,
    pub(super) command_line: Option<Arc<str>>,
    pub(super) parent_key: Option<ProcessKey>,
}

/// Looks up `key`'s image name, exe path, command line, and verified parent key from
/// whichever table slice (`details` or `processes`) currently holds it.
pub(super) fn resolve_live_process_metadata(
    snapshot: &AppSnapshot,
    key: ProcessKey,
) -> ProcessLiveMetadata {
    if let Some(row) = snapshot.details.rows.iter().find(|r| r.key == key) {
        return ProcessLiveMetadata {
            name: Some(Arc::clone(&row.name)),
            exe_path: row.exe_path.clone(),
            command_line: row.command_line.clone(),
            parent_key: row.parent_key,
        };
    }
    if let Some(row) = snapshot
        .processes
        .rows
        .iter()
        .find(|r| r.kind == ProcessRowKind::Process && r.key == key)
    {
        return ProcessLiveMetadata {
            name: Some(Arc::clone(&row.name)),
            exe_path: row.exe_path.clone(),
            command_line: row.command_line.clone(),
            parent_key: row.parent_key,
        };
    }
    ProcessLiveMetadata::default()
}

pub(super) fn render_general_tab(
    view: &ProcessInspectorView,
    live_meta: &ProcessLiveMetadata,
    semantic: &LoomSemanticColors,
    cx: &mut Context<ProcessInspectorView>,
) -> AnyElement {
    let slice = &view.slice;
    let theme = cx.theme();
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let border = theme.border;
    let radius = theme.radius;
    let mono_font = theme.mono_font_family.clone();
    let unavailable = SharedString::from(i18n::tr("perf.unavailable"));

    let sec = &slice.data.security;
    let image_name = live_meta.name.as_deref().unwrap_or("").to_owned();
    let exe_path = live_meta.exe_path.clone();
    let cmdline = live_meta.command_line.clone();
    let parent_key = live_meta.parent_key;

    let has_rule = {
        let rules = &view.store.read(cx).settings().process_rules;
        find_matching_process_rule(rules, exe_path.as_deref(), &image_name).is_some()
    };
    let rule_btn_label = if has_rule {
        i18n::tr("processes.menu_edit_rule")
    } else {
        i18n::tr("processes.menu_save_rule")
    };

    let kv_row = |label: String, value: AnyElement| {
        h_flex()
            .w_full()
            .items_start()
            .gap_3()
            .py_1p5()
            .border_b_1()
            .border_color(border.opacity(0.45))
            .child(
                div()
                    .w(px(176.))
                    .flex_shrink_0()
                    .text_xs()
                    .font_medium()
                    .text_color(muted_fg)
                    .child(label),
            )
            .child(div().flex_1().min_w_0().child(value))
    };

    let text_val = |text: SharedString, is_mono: bool| {
        div()
            .w_full()
            .min_w_0()
            .text_xs()
            .text_color(fg)
            .when(is_mono, |d| d.font_family(mono_font.clone()))
            .child(text)
            .into_any_element()
    };

    let exe_path_val = match exe_path.as_ref().filter(|s| !s.trim().is_empty()) {
        Some(path) => {
            let copy_path = path.to_string();
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_family(mono_font.clone())
                        .text_color(fg)
                        .child(SharedString::from(Arc::clone(path))),
                )
                .child(
                    Button::new("inspector-copy-exe-path")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(AssetIconName::Copy))
                        .tooltip(i18n::tr("common.copy"))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_path.clone()));
                        }),
                )
                .into_any_element()
        }
        None => text_val(unavailable.clone(), true),
    };

    let cmdline_val = match cmdline.as_ref().filter(|s| !s.trim().is_empty()) {
        Some(cmd) => text_val(SharedString::from(Arc::clone(cmd)), true),
        None => text_val(unavailable.clone(), true),
    };

    let security_section: AnyElement = if let Some(placeholder) =
        render_section_state_placeholder(slice.security_state, &view.store, cx)
    {
        placeholder
    } else {
        let integrity_val = text_val(integrity_level_label(sec.integrity_level).into(), false);
        let protection_val = ppl_protection_pill(
            ("inspector-ppl-pill", view.target_key.pid as usize),
            sec.protection,
            semantic,
            radius,
        )
        .unwrap_or_else(|| text_val(unavailable.clone(), false));
        let elevated_val = match sec.is_elevated {
            Some(true) => text_val(i18n::tr("details.elevated_yes").into(), false),
            Some(false) => text_val(i18n::tr("details.elevated_no").into(), false),
            None => text_val(unavailable.clone(), false),
        };
        let app_container_val = text_val(
            if sec.is_app_container {
                i18n::tr("details.elevated_yes").into()
            } else {
                i18n::tr("details.elevated_no").into()
            },
            false,
        );
        let io_val = sec
            .io_priority
            .map(|p| text_val(io_priority_label(p).into(), false))
            .unwrap_or_else(|| text_val(unavailable.clone(), false));
        let page_val = sec
            .page_priority
            .map(|p| text_val(page_priority_label(p).into(), false))
            .unwrap_or_else(|| text_val(unavailable.clone(), false));
        let sig_val = signature_pill(
            ("inspector-sig-pill", view.target_key.pid as usize),
            sec.signature_status,
            sec.signer_name.as_deref(),
            semantic,
            radius,
        )
        .unwrap_or_else(|| text_val(i18n::tr("security.sig_unknown").into(), false));

        let mut sec_rows = v_flex()
            .w_full()
            .child(kv_row(i18n::tr("inspector.field_integrity"), integrity_val))
            .child(kv_row(
                i18n::tr("inspector.field_protection"),
                protection_val,
            ))
            .child(kv_row(i18n::tr("inspector.field_elevated"), elevated_val))
            .child(kv_row(
                i18n::tr("inspector.field_app_container"),
                app_container_val,
            ));

        if let Some(ref pfn) = sec.package_family_name {
            sec_rows = sec_rows.child(kv_row(
                i18n::tr("inspector.field_package_family"),
                text_val(SharedString::from(Arc::clone(pfn)), true),
            ));
        }

        sec_rows = sec_rows
            .child(kv_row(i18n::tr("inspector.field_io_priority"), io_val))
            .child(kv_row(i18n::tr("inspector.field_page_priority"), page_val))
            .child(kv_row(i18n::tr("inspector.field_signature"), sig_val));

        if let Some(ref signer) = sec.signer_name {
            sec_rows = sec_rows.child(kv_row(
                i18n::tr("inspector.field_signer"),
                text_val(SharedString::from(Arc::clone(signer)), false),
            ));
        }

        sec_rows.into_any_element()
    };

    let sha_val: AnyElement = match view.computed_sha256.as_ref() {
        Some(digest) => {
            let copy_digest = digest.clone();
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_family(mono_font.clone())
                        .text_color(fg)
                        .child(digest.clone()),
                )
                .child(
                    Button::new("inspector-copy-sha256-value")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(AssetIconName::Copy))
                        .tooltip(i18n::tr("common.copy"))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_digest.clone()));
                        }),
                )
                .into_any_element()
        }
        None => text_val(unavailable.clone(), true),
    };

    let can_hash = exe_path.as_deref().is_some_and(|p| !p.trim().is_empty());
    let exe_path_for_hash = exe_path.clone();
    let name_for_hash = image_name.clone();

    let vt_query = view
        .computed_sha256
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| image_name.clone());
    let can_vt = !vt_query.trim().is_empty();

    let store_rule = view.store.clone();
    let exe_path_for_rule = exe_path.clone();
    let name_for_rule = image_name.clone();
    let can_rule = can_hash || !image_name.trim().is_empty();

    let mut content = v_flex()
        .id("inspector-general-scroll")
        .w_full()
        .h_full()
        .overflow_y_scrollbar()
        .pr_2()
        .gap_2()
        .child(kv_row(i18n::tr("inspector.field_image_path"), exe_path_val))
        .child(kv_row(
            i18n::tr("inspector.field_command_line"),
            cmdline_val,
        ));

    if let Some(parent) = parent_key {
        let shell_proc = view.shell.clone();
        let shell_details = view.shell.clone();
        content = content.child(kv_row(
            i18n::tr("processes.col_pid"),
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_family(mono_font.clone())
                        .text_color(fg)
                        .child(format!("Parent PID {}", parent.pid)),
                )
                .child(
                    Button::new("inspector-jump-parent-proc")
                        .xsmall()
                        .outline()
                        .icon(IconName::ArrowRight)
                        .label(i18n::tr("nav.processes"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.release_lease(cx);
                            window.close_dialog(cx);
                            shell_proc.jump_to_process(parent, window, cx);
                        })),
                )
                .child(
                    Button::new("inspector-jump-parent-details")
                        .xsmall()
                        .outline()
                        .icon(IconName::ArrowRight)
                        .label(i18n::tr("processes.jump_to_details"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.release_lease(cx);
                            window.close_dialog(cx);
                            shell_details.jump_to_details(parent, window, cx);
                        })),
                )
                .into_any_element(),
        ));
    }

    content = content
        .child(security_section)
        .child(kv_row(i18n::tr("inspector.field_sha256"), sha_val))
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .items_center()
                .gap_2()
                .pt_2()
                .child(
                    Button::new("inspector-compute-sha256")
                        .small()
                        .outline()
                        .icon(Icon::new(AssetIconName::Copy))
                        .label(i18n::tr("inspector.action_compute_sha256"))
                        .disabled(!can_hash)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(ref p) = exe_path_for_hash {
                                this.trigger_compute_sha256(
                                    PathBuf::from(p.as_ref()),
                                    &name_for_hash,
                                    window,
                                    cx,
                                );
                            }
                        })),
                )
                .child(
                    Button::new("inspector-search-virustotal")
                        .small()
                        .outline()
                        .icon(Icon::new(AssetIconName::ExternalLink))
                        .label(i18n::tr("inspector.action_search_virustotal"))
                        .disabled(!can_vt)
                        .on_click(move |_, window, cx| {
                            dispatch_search_virustotal(&vt_query, window, cx);
                        }),
                )
                .child(
                    Button::new("inspector-save-rule")
                        .small()
                        .outline()
                        .icon(IconName::Settings2)
                        .label(rule_btn_label)
                        .disabled(!can_rule)
                        .on_click(move |_, window, cx| {
                            open_process_rule_dialog(
                                store_rule.clone(),
                                exe_path_for_rule.as_deref(),
                                &name_for_rule,
                                window,
                                cx,
                            );
                        }),
                ),
        );

    content.into_any_element()
}
