//! Shared GPUI table chrome, isolated reactive entities, cell renderers, and badges
//! used across Processes, Details, and sibling table feature slices.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as AssetIconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_kit::component::table::{DataTable, TableDelegate, TableState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, Size, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, Entity, Hsla, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Pixels, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use loom_types::{LeakWarning, ProcessKey, ProcessProtectionLevel, SignatureStatus};
use loom_ui_kit::{
    DEFAULT_CELL_PREVIEW_CHARS, LoomSemanticColors, MetricDisplay, RowTextCache,
    format_protection_badge,
};

use crate::i18n;

use super::process_controls::{
    protection_tooltip_text, signature_status_label, signature_status_short_label,
};

/// Thin GPUI entity isolating [`DataTable`] (`RenderOnce`) from parent page toolbars.
///
/// `DataTable::render` calls `TableState::update` to apply visual options and query row/column
/// counts. Hosting it inside its own `Entity` keeps that dependency out of the parent page's
/// own `Render` pass so sibling entities (such as isolated toolbars and action buttons) stay
/// retained by `gpui-fast` on live metric updates.
pub(crate) struct DataTablePane<D: TableDelegate> {
    state: Entity<TableState<D>>,
    size: Size,
    header_row_height: Pixels,
    bordered: bool,
    accessibility_label: SharedString,
}

impl<D: TableDelegate> DataTablePane<D> {
    /// Creates a new [`DataTablePane`] hosting `state`.
    pub(crate) fn new(
        state: Entity<TableState<D>>,
        size: Size,
        header_row_height: Pixels,
        bordered: bool,
        accessibility_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            state,
            size,
            header_row_height,
            bordered,
            accessibility_label: accessibility_label.into(),
        }
    }

    /// Updates the localized accessibility label (e.g. after a live language switch).
    pub(crate) fn set_accessibility_label(
        &mut self,
        label: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.accessibility_label = label.into();
        cx.notify();
    }
}

impl<D: TableDelegate> Render for DataTablePane<D> {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        DataTable::new(&self.state)
            .with_size(self.size)
            .header_row_height(self.header_row_height)
            .bordered(self.bordered)
            .accessibility_label(self.accessibility_label.clone())
    }
}

/// Visual styling mode for an isolated [`ToolbarActionButton`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolbarActionStyle {
    /// Solid danger button when enabled, outline when disabled (Processes toolbar).
    DangerWhenEnabled,
    /// Outlined danger button in both states (Details toolbar).
    DangerOutline,
}

/// Callback triggered when an isolated [`ToolbarActionButton`] is clicked.
pub(crate) type ToolbarActionClick = Rc<dyn Fn(&mut Window, &mut App)>;

/// Isolated GPUI Entity rendering a single selection-sensitive toolbar button
/// (such as **End task** in `ProcessesView` and `DetailsView`).
///
/// Hosting selection-dependent enablement in its own small entity mirrors Zed's
/// fine-grained status/action views: moving selection up/down or clicking a row
/// notifies only this button instead of re-rendering the enclosing page toolbar.
pub(crate) struct ToolbarActionButton {
    id: SharedString,
    icon: IconName,
    label: SharedString,
    style: ToolbarActionStyle,
    enabled: bool,
    on_click: ToolbarActionClick,
}

impl ToolbarActionButton {
    /// Creates a new [`ToolbarActionButton`] with initial enablement and click handler.
    pub(crate) fn new(
        id: impl Into<SharedString>,
        icon: IconName,
        label: impl Into<SharedString>,
        style: ToolbarActionStyle,
        enabled: bool,
        on_click: ToolbarActionClick,
    ) -> Self {
        Self {
            id: id.into(),
            icon,
            label: label.into(),
            style,
            enabled,
            on_click,
        }
    }

    /// Updates enablement, notifying GPUI only when state actually changes.
    pub(crate) fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.enabled != enabled {
            self.enabled = enabled;
            cx.notify();
        }
    }

    /// Updates the localized button label (e.g. after a live language switch).
    pub(crate) fn set_label(&mut self, label: impl Into<SharedString>, cx: &mut Context<Self>) {
        let next = label.into();
        if self.label != next {
            self.label = next;
            cx.notify();
        }
    }

    /// Returns whether this action button is currently enabled.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn is_enabled(&self) -> bool {
        self.enabled
    }
}

impl Render for ToolbarActionButton {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let on_click = Rc::clone(&self.on_click);
        let button = Button::new(self.id.clone()).small();
        let styled = match self.style {
            ToolbarActionStyle::DangerWhenEnabled => {
                if self.enabled {
                    button.danger()
                } else {
                    button.outline()
                }
            }
            ToolbarActionStyle::DangerOutline => button.danger().outline(),
        };
        styled
            .icon(self.icon.clone())
            .label(self.label.clone())
            .disabled(!self.enabled)
            .on_click(move |_, window, cx| {
                on_click(window, cx);
            })
    }
}

/// Estimates whether a single-line monospace `text_xs` cell string (`CommandLine` / `ExePath`)
/// may overflow `col_width_px` or exceed [`DEFAULT_CELL_PREVIEW_CHARS`], warranting a
/// stateful hover [`Tooltip`].
///
/// Short strings that comfortably fit inside the column skip `.id(...)` and `.tooltip(...)`
/// registration on every visible row.
#[inline]
pub(crate) fn should_attach_cell_tooltip(text: &str, col_width_px: f32) -> bool {
    if text.len() > DEFAULT_CELL_PREVIEW_CHARS {
        return true;
    }
    let usable_px = (col_width_px - 20.0).max(0.0);
    // Conservative monospace `text_xs` glyph width (~7.2 px per ASCII cell).
    const CHAR_WIDTH_PX: f32 = 7.2;
    if text.is_ascii() {
        return (text.len() as f32) * CHAR_WIDTH_PX > usable_px;
    }
    let mut cols = 0usize;
    for ch in text.chars() {
        cols += if ch.is_ascii() { 1 } else { 2 };
    }
    (cols as f32) * CHAR_WIDTH_PX > usable_px
}

/// Lightweight interactive expand/collapse chevron replacing the full `Button` widget
/// inside high-density tree table rows.
pub(crate) fn expand_chevron_button(
    id: (&'static str, usize),
    is_expanded: bool,
    hover_bg: Hsla,
    muted_fg: Hsla,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .size(px(20.0))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_sm()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(on_click)
        .child(
            Icon::new(if is_expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .xsmall()
            .text_color(muted_fg),
        )
}

/// Renders an amber resource-leak warning icon badge with an informative hover tooltip.
#[allow(dead_code)]
pub(crate) fn leak_warning_badge(
    id: (&'static str, usize),
    warning: &LeakWarning,
    leak_color: Hsla,
) -> impl IntoElement + use<> {
    let prefix = i18n::tr("leak_warning_badge_prefix");
    leak_warning_badge_with_prefix(id, &prefix, warning, leak_color)
}

/// Hot-path variant of [`leak_warning_badge`] accepting a pre-cached localized prefix
/// so `TableDelegate::render_td` avoids per-frame `i18n::tr` lookups.
pub(crate) fn leak_warning_badge_with_prefix(
    id: (&'static str, usize),
    prefix: &str,
    warning: &LeakWarning,
    leak_color: Hsla,
) -> impl IntoElement + use<> {
    let tooltip_text = SharedString::from(format!("{prefix}: {}", warning.summary));
    h_flex()
        .id(id)
        .size(px(22.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(leak_color.opacity(0.16))
        .aria_label(tooltip_text.clone())
        .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        .child(
            Icon::new(IconName::TriangleAlert)
                .xsmall()
                .text_color(leak_color),
        )
}

// ---------------------------------------------------------------------------
// Shared table header, cell, empty-state, and toolbar badge helpers
// ---------------------------------------------------------------------------

/// Builds the shared table header container with an empty-space right-click header context menu.
pub(crate) fn render_table_header_row<D: TableDelegate>(
    header_id: &'static str,
    bg_menu_id: &'static str,
    cx: &mut Context<TableState<D>>,
    build_menu: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
) -> Stateful<Div> {
    let bg = cx.theme().secondary.opacity(0.45);
    div()
        .id(header_id)
        .relative()
        .bg(bg)
        .text_xs()
        .font_medium()
        .child(
            div()
                .id(bg_menu_id)
                .absolute()
                .inset_0()
                .context_menu(build_menu),
        )
}

/// Builds a shared sortable column header cell (`render_th`) with active-sort emphasis,
/// click-to-sort, and column header context menu.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_table_th_cell<D: TableDelegate>(
    id_prefix: &'static str,
    col_ix: usize,
    label: SharedString,
    is_active_sort: bool,
    is_heatmap: bool,
    right_aligned: bool,
    cx: &mut Context<TableState<D>>,
    on_click_sort: impl Fn(&mut TableState<D>, &mut Context<TableState<D>>) + 'static,
    build_menu: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
) -> AnyElement {
    render_table_th_cell_with_tooltip(
        id_prefix,
        col_ix,
        label,
        None,
        is_active_sort,
        is_heatmap,
        right_aligned,
        cx,
        on_click_sort,
        build_menu,
    )
}

/// Renders a table column header cell with an optional hover tooltip explaining metric semantics.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_table_th_cell_with_tooltip<D: TableDelegate>(
    id_prefix: &'static str,
    col_ix: usize,
    label: SharedString,
    tooltip: Option<SharedString>,
    is_active_sort: bool,
    is_heatmap: bool,
    right_aligned: bool,
    cx: &mut Context<TableState<D>>,
    on_click_sort: impl Fn(&mut TableState<D>, &mut Context<TableState<D>>) + 'static,
    build_menu: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
) -> AnyElement {
    let theme = cx.theme();
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;

    h_flex()
        .id((id_prefix, col_ix))
        .flex_1()
        .min_w_0()
        .h_full()
        .items_center()
        .gap_1()
        .when(is_heatmap, |d| d.px_2())
        .when(right_aligned, |d| d.justify_end())
        .text_xs()
        .text_color(if is_active_sort { fg } else { muted_fg })
        .when(is_active_sort, |d| d.font_semibold())
        .when_some(tooltip, |d, tip| {
            d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        })
        .on_click(cx.listener(move |table, _, _, cx| {
            on_click_sort(table, cx);
        }))
        .child(div().min_w_0().truncate().child(label))
        .context_menu(build_menu)
        .into_any_element()
}

/// Renders a standard left-aligned truncating text table cell.
#[inline]
pub(crate) fn render_text_cell(text: SharedString, text_color: Hsla) -> AnyElement {
    h_flex()
        .size_full()
        .items_center()
        .overflow_hidden()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(text_color)
                .child(text),
        )
        .into_any_element()
}

/// Renders a left-aligned truncating monospace text table cell.
#[inline]
pub(crate) fn render_mono_text_cell(
    text: SharedString,
    mono_font: SharedString,
    text_color: Hsla,
) -> AnyElement {
    h_flex()
        .size_full()
        .items_center()
        .overflow_hidden()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_xs()
                .font_family(mono_font)
                .text_color(text_color)
                .child(text),
        )
        .into_any_element()
}

/// Renders a right-aligned monospace numeric table cell.
#[inline]
pub(crate) fn render_mono_numeric_cell(
    text: SharedString,
    mono_font: SharedString,
    text_color: Hsla,
) -> AnyElement {
    h_flex()
        .size_full()
        .items_center()
        .justify_end()
        .text_xs()
        .font_family(mono_font)
        .text_color(text_color)
        .child(text)
        .into_any_element()
}

/// Renders a right-aligned monospace numeric cell from a split [`MetricDisplay`] so
/// `metric.value` hits `gpui-fast::NumberShaping` and `metric.unit` hits `LineLayoutCache`.
#[inline]
pub(crate) fn render_metric_cell(
    metric: MetricDisplay,
    mono_font: SharedString,
    text_color: Hsla,
) -> AnyElement {
    let mut cell = h_flex()
        .size_full()
        .items_center()
        .justify_end()
        .text_xs()
        .font_family(mono_font)
        .text_color(text_color)
        .child(metric.value);
    if !metric.unit.is_empty() {
        cell = cell.child(SharedString::new_static(metric.unit));
    }
    cell.into_any_element()
}

/// Renders a potentially multi-kilobyte monospace cell (`CommandLine` / `ExePath`) capped via
/// [`RowTextCache::preview_slot`], attaching a stateful [`Tooltip`] only when the full string
/// can overflow `col_width_px`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_mono_preview_cell(
    id_prefix: &'static str,
    row_id: usize,
    key: ProcessKey,
    preview_slot: u8,
    value: Option<&Arc<str>>,
    col_width_px: f32,
    row_cache: &mut RowTextCache,
    mono_font: SharedString,
    muted_fg: Hsla,
) -> AnyElement {
    let Some(arc) = value.filter(|s| !s.is_empty()) else {
        return h_flex()
            .size_full()
            .items_center()
            .overflow_hidden()
            .text_xs()
            .font_family(mono_font)
            .text_color(muted_fg)
            .child(SharedString::new_static("—"))
            .into_any_element();
    };

    let preview = row_cache.preview_slot(key, preview_slot, arc, DEFAULT_CELL_PREVIEW_CHARS);
    if should_attach_cell_tooltip(arc, col_width_px) {
        let tip = SharedString::from(Arc::clone(arc));
        h_flex()
            .id((id_prefix, row_id))
            .size_full()
            .items_center()
            .overflow_hidden()
            .text_xs()
            .font_family(mono_font)
            .text_color(muted_fg)
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .child(div().min_w_0().truncate().child(preview))
            .into_any_element()
    } else {
        h_flex()
            .size_full()
            .items_center()
            .overflow_hidden()
            .text_xs()
            .font_family(mono_font)
            .text_color(muted_fg)
            .child(div().min_w_0().truncate().child(preview))
            .into_any_element()
    }
}

/// Renders the standard centered empty/no-search-matches state inside a `DataTable`.
pub(crate) fn render_table_empty_state(message: SharedString, muted_fg: Hsla) -> impl IntoElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .p_8()
        .child(
            Icon::new(IconName::Search)
                .size(px(24.))
                .text_color(muted_fg),
        )
        .child(div().text_sm().text_color(muted_fg).child(message))
}

/// Renders the compact IME composition preedit pill displayed in the page toolbar while
/// direct type-to-search has active CJK preedit text.
pub(crate) fn render_ime_preedit_badge(
    text: String,
    primary: Hsla,
    radius: Pixels,
) -> impl IntoElement {
    div()
        .px_2()
        .py_0p5()
        .rounded(radius)
        .bg(primary.opacity(0.14))
        .text_xs()
        .text_color(primary)
        .child(text)
}

/// Renders a compact shield icon badge for kernel-protected (PPL / PP) processes
/// with a hover tooltip explaining the protection tier.
pub(crate) fn ppl_protection_icon_badge(
    id: (&'static str, usize),
    protection: ProcessProtectionLevel,
    semantic: &LoomSemanticColors,
) -> Option<AnyElement> {
    let tooltip_text = SharedString::from(protection_tooltip_text(protection)?);
    Some(
        h_flex()
            .id(id)
            .size(px(20.0))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(semantic.protection_bg)
            .aria_label(tooltip_text.clone())
            .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
            .child(
                Icon::new(AssetIconName::Shield)
                    .xsmall()
                    .text_color(semantic.protection_fg),
            )
            .into_any_element(),
    )
}

/// Renders a labeled pill badge (`PPL-WinTcb`, `PP-Windows`, etc.) for Details and Inspector views.
pub(crate) fn ppl_protection_pill(
    id: (&'static str, usize),
    protection: ProcessProtectionLevel,
    semantic: &LoomSemanticColors,
    radius: Pixels,
) -> Option<AnyElement> {
    let label = SharedString::from(format_protection_badge(protection)?);
    let tooltip_text = SharedString::from(protection_tooltip_text(protection)?);
    Some(
        h_flex()
            .id(id)
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .px_1p5()
            .py_0p5()
            .rounded(radius)
            .bg(semantic.protection_bg)
            .text_xs()
            .font_medium()
            .text_color(semantic.protection_fg)
            .aria_label(tooltip_text.clone())
            .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
            .child(
                Icon::new(AssetIconName::Shield)
                    .size(px(11.0))
                    .flex_shrink_0()
                    .text_color(semantic.protection_fg),
            )
            .child(label)
            .into_any_element(),
    )
}

/// Renders a compact Verified / Untrusted Authenticode signature icon indicator for Processes rows.
pub(crate) fn signature_icon_badge(
    id: (&'static str, usize),
    status: SignatureStatus,
    signer: Option<&str>,
    semantic: &LoomSemanticColors,
) -> Option<AnyElement> {
    let (bg, fg, icon) = match status {
        SignatureStatus::Verified => (
            semantic.sig_verified_bg,
            semantic.sig_verified_fg,
            IconName::CircleCheck,
        ),
        SignatureStatus::Invalid | SignatureStatus::Distrusted => (
            semantic.sig_untrusted_bg,
            semantic.sig_untrusted_fg,
            IconName::TriangleAlert,
        ),
        SignatureStatus::Unsigned | SignatureStatus::Unknown => return None,
    };
    let tooltip_text = SharedString::from(signature_status_label(status, signer));
    Some(
        h_flex()
            .id(id)
            .size(px(20.0))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(bg)
            .aria_label(tooltip_text.clone())
            .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
            .child(Icon::new(icon).xsmall().text_color(fg))
            .into_any_element(),
    )
}

/// Renders a labeled Authenticode signature pill for Details and Process Inspector views.
pub(crate) fn signature_pill(
    id: (&'static str, usize),
    status: SignatureStatus,
    signer: Option<&str>,
    semantic: &LoomSemanticColors,
    radius: Pixels,
) -> Option<AnyElement> {
    let (bg, fg, icon) = match status {
        SignatureStatus::Verified => (
            semantic.sig_verified_bg,
            semantic.sig_verified_fg,
            IconName::CircleCheck,
        ),
        SignatureStatus::Unsigned | SignatureStatus::Invalid | SignatureStatus::Distrusted => (
            semantic.sig_untrusted_bg,
            semantic.sig_untrusted_fg,
            IconName::TriangleAlert,
        ),
        SignatureStatus::Unknown => return None,
    };
    let label = SharedString::from(signature_status_short_label(status));
    let tooltip_text = SharedString::from(signature_status_label(status, signer));
    Some(
        h_flex()
            .id(id)
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .px_1p5()
            .py_0p5()
            .rounded(radius)
            .bg(bg)
            .text_xs()
            .font_medium()
            .text_color(fg)
            .aria_label(tooltip_text.clone())
            .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
            .child(
                Icon::new(icon)
                    .size(px(11.0))
                    .flex_shrink_0()
                    .text_color(fg),
            )
            .child(label)
            .into_any_element(),
    )
}
