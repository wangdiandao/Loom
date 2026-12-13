//! Feature-local **Save / Edit process policy rule** modal dialog shared by
//! Processes, Details, and the Process Inspector.
//!
//! Composed strictly from `gpui-kit` standard components (`Dialog`, `Input`,
//! `Select`, `Switch`, `Button`, `DialogFooter`, `Notification`).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use loom_types::{IoPriority, PagePriority, ProcessPriority, ProcessRule};

use crate::bridge::{UiCommands, UiStore};
use crate::i18n;

use super::process_controls::{
    IO_PRIORITY_MENU_ORDER, PAGE_PRIORITY_MENU_ORDER, find_matching_process_rule,
    io_priority_label, page_priority_label, rule_target_for_process,
};

const CPU_PRIORITY_ORDER: [ProcessPriority; 6] = [
    ProcessPriority::Realtime,
    ProcessPriority::High,
    ProcessPriority::AboveNormal,
    ProcessPriority::Normal,
    ProcessPriority::BelowNormal,
    ProcessPriority::Idle,
];

/// Pure draft state for the **Save / Edit process policy rule** dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessRuleDraft {
    /// Target executable name or full path being edited.
    pub(crate) target: String,
    /// Original target key when editing an existing rule (used for delete / rename).
    pub(crate) existing_target: Option<String>,
    /// Optional CPU scheduling priority override.
    pub(crate) priority: Option<ProcessPriority>,
    /// Optional I/O priority override.
    pub(crate) io_priority: Option<IoPriority>,
    /// Optional memory page priority override.
    pub(crate) page_priority: Option<PagePriority>,
    /// Optional Efficiency Mode (`EcoQoS`) override.
    pub(crate) efficiency_mode: Option<bool>,
    /// Preserved CPU affinity mask from an existing rule, if any.
    pub(crate) affinity_mask: Option<u64>,
    /// Optional free-form user note.
    pub(crate) note: String,
    /// Whether this rule is actively enforced on process launch.
    pub(crate) enabled: bool,
}

impl ProcessRuleDraft {
    /// Builds a draft prefilled from a matching persisted [`ProcessRule`], or from the
    /// target executable path / image name when creating a new rule.
    pub(crate) fn from_rules_and_target(
        rules: &[ProcessRule],
        exe_path: Option<&str>,
        image_name: &str,
    ) -> Self {
        if let Some(existing) = find_matching_process_rule(rules, exe_path, image_name) {
            return Self {
                target: existing.exe_name_or_path.clone(),
                existing_target: Some(existing.exe_name_or_path.clone()),
                priority: existing.priority,
                io_priority: existing.io_priority,
                page_priority: existing.page_priority,
                efficiency_mode: existing.efficiency_mode,
                affinity_mask: existing.affinity_mask,
                note: existing.note.clone().unwrap_or_default(),
                enabled: existing.enabled,
            };
        }

        let target = rule_target_for_process(exe_path, image_name).unwrap_or_default();
        Self {
            target,
            existing_target: None,
            priority: None,
            io_priority: None,
            page_priority: None,
            efficiency_mode: None,
            affinity_mask: None,
            note: String::new(),
            enabled: true,
        }
    }

    /// Returns `true` when editing an existing persisted rule.
    #[inline]
    pub(crate) const fn is_editing(&self) -> bool {
        self.existing_target.is_some()
    }

    /// Returns `true` when the target field is non-blank and eligible to save.
    #[inline]
    pub(crate) fn can_save(&self) -> bool {
        !self.target.trim().is_empty()
    }

    /// Materializes a sanitized [`ProcessRule`] from the current draft fields.
    pub(crate) fn to_process_rule(&self) -> Option<ProcessRule> {
        let trimmed_target = self.target.trim();
        if trimmed_target.is_empty() {
            return None;
        }
        let trimmed_note = self.note.trim();
        let note = (!trimmed_note.is_empty()).then(|| trimmed_note.to_owned());

        Some(ProcessRule {
            exe_name_or_path: trimmed_target.to_owned(),
            priority: self.priority,
            io_priority: self.io_priority,
            page_priority: self.page_priority,
            efficiency_mode: self.efficiency_mode,
            affinity_mask: self.affinity_mask,
            note,
            enabled: self.enabled,
        })
    }
}

#[derive(Debug, Clone)]
struct RuleSelectOption<V: Clone + PartialEq + 'static> {
    value: V,
    label: SharedString,
}

impl<V: Clone + PartialEq + 'static> SelectItem for RuleSelectOption<V> {
    type Value = V;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

fn find_option_index<V: Clone + PartialEq + 'static>(
    options: &[RuleSelectOption<V>],
    value: &V,
) -> Option<IndexPath> {
    options
        .iter()
        .position(|opt| &opt.value == value)
        .map(IndexPath::new)
}

fn cpu_priority_options() -> Vec<RuleSelectOption<Option<ProcessPriority>>> {
    let mut opts = Vec::with_capacity(CPU_PRIORITY_ORDER.len() + 1);
    opts.push(RuleSelectOption {
        value: None,
        label: i18n::tr("rule_dialog.unchanged").into(),
    });
    for level in CPU_PRIORITY_ORDER {
        opts.push(RuleSelectOption {
            value: Some(level),
            label: i18n::process_priority_label(level).into(),
        });
    }
    opts
}

fn io_priority_options() -> Vec<RuleSelectOption<Option<IoPriority>>> {
    let mut opts = Vec::with_capacity(IO_PRIORITY_MENU_ORDER.len() + 1);
    opts.push(RuleSelectOption {
        value: None,
        label: i18n::tr("rule_dialog.unchanged").into(),
    });
    for level in IO_PRIORITY_MENU_ORDER {
        opts.push(RuleSelectOption {
            value: Some(level),
            label: io_priority_label(level).into(),
        });
    }
    opts
}

fn page_priority_options() -> Vec<RuleSelectOption<Option<PagePriority>>> {
    let mut opts = Vec::with_capacity(PAGE_PRIORITY_MENU_ORDER.len() + 1);
    opts.push(RuleSelectOption {
        value: None,
        label: i18n::tr("rule_dialog.unchanged").into(),
    });
    for level in PAGE_PRIORITY_MENU_ORDER {
        opts.push(RuleSelectOption {
            value: Some(level),
            label: page_priority_label(level).into(),
        });
    }
    opts
}

fn efficiency_mode_options() -> Vec<RuleSelectOption<Option<bool>>> {
    vec![
        RuleSelectOption {
            value: None,
            label: i18n::tr("rule_dialog.unchanged").into(),
        },
        RuleSelectOption {
            value: Some(true),
            label: i18n::tr("perf.enabled").into(),
        },
        RuleSelectOption {
            value: Some(false),
            label: i18n::tr("perf.disabled").into(),
        },
    ]
}

struct ProcessRuleDialogView {
    store: Entity<UiStore>,
    draft: ProcessRuleDraft,
    target_input: Entity<InputState>,
    note_input: Entity<InputState>,
    priority_select: Entity<SelectState<Vec<RuleSelectOption<Option<ProcessPriority>>>>>,
    io_priority_select: Entity<SelectState<Vec<RuleSelectOption<Option<IoPriority>>>>>,
    page_priority_select: Entity<SelectState<Vec<RuleSelectOption<Option<PagePriority>>>>>,
    eco_select: Entity<SelectState<Vec<RuleSelectOption<Option<bool>>>>>,
    saved: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProcessRuleDialogView {
    fn new(
        store: Entity<UiStore>,
        draft: ProcessRuleDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_target = draft.target.clone();
        let initial_note = draft.note.clone();
        let target_input = cx.new(|cx| InputState::new(window, cx).default_value(initial_target));
        let note_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_note)
                .placeholder(i18n::tr("rule_dialog.note_placeholder"))
        });

        let cpu_opts = cpu_priority_options();
        let cpu_idx = find_option_index(&cpu_opts, &draft.priority);
        let priority_select = cx.new(|cx| SelectState::new(cpu_opts, cpu_idx, window, cx));

        let io_opts = io_priority_options();
        let io_idx = find_option_index(&io_opts, &draft.io_priority);
        let io_priority_select = cx.new(|cx| SelectState::new(io_opts, io_idx, window, cx));

        let page_opts = page_priority_options();
        let page_idx = find_option_index(&page_opts, &draft.page_priority);
        let page_priority_select = cx.new(|cx| SelectState::new(page_opts, page_idx, window, cx));

        let eco_opts = efficiency_mode_options();
        let eco_idx = find_option_index(&eco_opts, &draft.efficiency_mode);
        let eco_select = cx.new(|cx| SelectState::new(eco_opts, eco_idx, window, cx));

        let mut subscriptions = Vec::with_capacity(6);
        subscriptions.push(
            cx.subscribe(&target_input, |this, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.draft.target = state.read(cx).value().to_string();
                    cx.notify();
                }
            }),
        );
        subscriptions.push(
            cx.subscribe(&note_input, |this, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.draft.note = state.read(cx).value().to_string();
                }
            }),
        );
        subscriptions.push(cx.subscribe(
            &priority_select,
            |this,
             _state,
             event: &SelectEvent<Vec<RuleSelectOption<Option<ProcessPriority>>>>,
             cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.draft.priority = *value;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &io_priority_select,
            |this, _state, event: &SelectEvent<Vec<RuleSelectOption<Option<IoPriority>>>>, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.draft.io_priority = *value;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &page_priority_select,
            |this, _state, event: &SelectEvent<Vec<RuleSelectOption<Option<PagePriority>>>>, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.draft.page_priority = *value;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &eco_select,
            |this, _state, event: &SelectEvent<Vec<RuleSelectOption<Option<bool>>>>, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.draft.efficiency_mode = *value;
                    cx.notify();
                }
            },
        ));

        Self {
            store,
            draft,
            target_input,
            note_input,
            priority_select,
            io_priority_select,
            page_priority_select,
            eco_select,
            saved: false,
            _subscriptions: subscriptions,
        }
    }

    fn try_save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.saved {
            return true;
        }
        self.draft.target = self.target_input.read(cx).value().to_string();
        self.draft.note = self.note_input.read(cx).value().to_string();

        let Some(rule) = self.draft.to_process_rule() else {
            return false;
        };
        let target_label = rule.exe_name_or_path.clone();
        if let Some(ref prev_target) = self.draft.existing_target
            && !prev_target.eq_ignore_ascii_case(&rule.exe_name_or_path)
        {
            UiCommands::remove_process_rule(&self.store, prev_target, cx);
        }
        UiCommands::upsert_process_rule(&self.store, rule, cx);
        self.saved = true;

        let toast =
            rust_i18n::t!("rule_dialog.saved_toast", target = target_label.as_str()).into_owned();
        window.push_notification(Notification::success(toast), cx);
        true
    }

    fn delete_existing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ref existing) = self.draft.existing_target {
            UiCommands::remove_process_rule(&self.store, existing, cx);
        }
        window.close_dialog(cx);
    }
}

impl Render for ProcessRuleDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let can_save = self.draft.can_save();
        let is_editing = self.draft.is_editing();
        let enabled = self.draft.enabled;

        let labeled_row = |label: String, control: gpui_kit::AnyElement| {
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .w(px(172.))
                        .flex_shrink_0()
                        .text_xs()
                        .font_medium()
                        .text_color(muted_fg)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(control))
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(muted_fg)
                            .child(i18n::tr("rule_dialog.target_label")),
                    )
                    .child(Input::new(&self.target_input).small()),
            )
            .child(labeled_row(
                i18n::tr("rule_dialog.priority_label"),
                Select::new(&self.priority_select)
                    .small()
                    .into_any_element(),
            ))
            .child(labeled_row(
                i18n::tr("rule_dialog.io_priority_label"),
                Select::new(&self.io_priority_select)
                    .small()
                    .into_any_element(),
            ))
            .child(labeled_row(
                i18n::tr("rule_dialog.page_priority_label"),
                Select::new(&self.page_priority_select)
                    .small()
                    .into_any_element(),
            ))
            .child(labeled_row(
                i18n::tr("rule_dialog.efficiency_label"),
                Select::new(&self.eco_select).small().into_any_element(),
            ))
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(muted_fg)
                            .child(i18n::tr("rule_dialog.note_label")),
                    )
                    .child(Input::new(&self.note_input).small()),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .pt_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(fg)
                            .child(i18n::tr("rule_dialog.enabled_label")),
                    )
                    .child(
                        Switch::new("process-rule-enabled-switch")
                            .checked(enabled)
                            .on_change(cx.listener(|this, next: &bool, _, cx| {
                                this.draft.enabled = *next;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                DialogFooter::new()
                    .pt_2()
                    .justify_between()
                    .child(div().when(is_editing, |el| {
                        el.child(
                            Button::new("process-rule-delete")
                                .danger()
                                .outline()
                                .label(i18n::tr("rule_dialog.delete"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.delete_existing(window, cx);
                                })),
                        )
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("process-rule-cancel")
                                    .outline()
                                    .label(i18n::tr("common.cancel"))
                                    .on_click(|_, window, cx| {
                                        window.close_dialog(cx);
                                    }),
                            )
                            .child(
                                Button::new("process-rule-save")
                                    .primary()
                                    .disabled(!can_save)
                                    .label(i18n::tr("rule_dialog.save"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if this.try_save(window, cx) {
                                            window.close_dialog(cx);
                                        }
                                    })),
                            ),
                    ),
            )
    }
}

/// Opens the feature-local **Save / Edit process policy rule** modal dialog prefilled
/// for `(exe_path, image_name)` (loading any matching saved rule from `store`).
pub(crate) fn open_process_rule_dialog(
    store: Entity<UiStore>,
    exe_path: Option<&str>,
    image_name: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let draft = {
        let rules = &store.read(cx).settings().process_rules;
        ProcessRuleDraft::from_rules_and_target(rules, exe_path, image_name)
    };
    let title = if draft.is_editing() {
        i18n::tr("rule_dialog.title_edit")
    } else {
        i18n::tr("rule_dialog.title_save")
    };
    let dialog_view = cx.new(|cx| ProcessRuleDialogView::new(store, draft, window, cx));
    let dialog_for_ok = dialog_view.clone();

    window.open_dialog(cx, move |dialog, _window, _cx| {
        let ok_view = dialog_for_ok.clone();
        dialog
            .w(px(480.))
            .centered()
            .title(title.clone())
            .on_ok(move |_, window, cx| ok_view.update(cx, |view, cx| view.try_save(window, cx)))
            .child(dialog_view.clone())
    });
}
