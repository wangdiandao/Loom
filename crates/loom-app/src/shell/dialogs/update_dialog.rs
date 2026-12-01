//! Shell-scoped **Update Available** CHANGELOG, progress, verification, and install dialog.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::link::Link;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, RenderImage, Styled as _, Subscription, Window, div, img,
    prelude::FluentBuilder as _, px, relative,
};
use loom_types::{InstallKind, UpdateInfo, UpdateState};
use loom_ui_kit::{format_bytes, format_rate_bytes_per_sec};

use crate::bridge::{UiCommands, UiStore, UiStoreEvent, UpdateController, UpdateControllerEvent};
use crate::i18n;
use crate::shell::brand_icon;

/// Parsed line block from a GitHub Release Markdown changelog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChangelogBlock {
    /// Section heading (`#`, `##`, `###`, `####`).
    Heading(String),
    /// Unordered list item (`- ...` or `* ...`).
    Bullet(String),
    /// Standard body text paragraph line.
    Paragraph(String),
    /// Collapsed vertical spacing between sections.
    Spacer,
}

/// Parses lightweight Markdown release notes into clean structured blocks without raw `#` / `-` markers.
pub(super) fn parse_changelog_lines(markdown: &str) -> Vec<ChangelogBlock> {
    let mut blocks = Vec::new();
    let mut last_was_spacer = true;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !last_was_spacer {
                blocks.push(ChangelogBlock::Spacer);
                last_was_spacer = true;
            }
            continue;
        }

        last_was_spacer = false;

        if let Some(heading) = strip_markdown_heading(trimmed) {
            if !heading.is_empty() {
                blocks.push(ChangelogBlock::Heading(strip_inline_emphasis(heading)));
            }
        } else if let Some(bullet) = strip_markdown_bullet(trimmed) {
            if !bullet.is_empty() {
                blocks.push(ChangelogBlock::Bullet(strip_inline_emphasis(bullet)));
            }
        } else {
            blocks.push(ChangelogBlock::Paragraph(strip_inline_emphasis(trimmed)));
        }
    }

    if matches!(blocks.last(), Some(ChangelogBlock::Spacer)) {
        blocks.pop();
    }

    blocks
}

fn strip_markdown_heading(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    if rest.starts_with(' ') || rest.starts_with('\t') {
        Some(rest.trim())
    } else {
        None
    }
}

fn strip_markdown_bullet(line: &str) -> Option<&str> {
    line.strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("• "))
        .map(str::trim)
}

/// Removes simple Markdown inline wrappers (`**text**`, `` `code` ``) so changelog prose stays clean.
fn strip_inline_emphasis(raw: &str) -> String {
    raw.replace("**", "").replace('`', "")
}

/// Resolved semantic theme tokens for [`UpdateDialogBody`].
struct UpdateDialogPalette {
    fg: Hsla,
    muted_fg: Hsla,
    muted_bg: Hsla,
    border: Hsla,
    primary: Hsla,
    accent_fg: Hsla,
    success: Hsla,
    warning: Hsla,
    danger: Hsla,
    radius: gpui_kit::Pixels,
    mono_font: gpui_kit::SharedString,
}

impl UpdateDialogPalette {
    fn from_cx(cx: &Context<UpdateDialogBody>) -> Self {
        let theme = cx.theme();
        Self {
            fg: theme.foreground,
            muted_fg: theme.muted_foreground,
            muted_bg: theme.muted,
            border: theme.border,
            primary: theme.primary,
            accent_fg: theme.list_highlight_foreground,
            success: theme.success,
            warning: theme.warning,
            danger: theme.danger,
            radius: theme.radius,
            mono_font: theme.mono_font_family.clone(),
        }
    }
}

/// Stateful dialog body subscribed to [`UpdateController`] and [`UiStore`].
pub(super) struct UpdateDialogBody {
    store: Entity<UiStore>,
    updater: Entity<UpdateController>,
    dialog_open_flag: Arc<AtomicBool>,
    brand_icon: Option<Arc<RenderImage>>,
    _subscriptions: Vec<Subscription>,
}

impl UpdateDialogBody {
    fn new(
        store: Entity<UiStore>,
        updater: Entity<UpdateController>,
        dialog_open_flag: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updater_sub = cx.subscribe_in(
            &updater,
            window,
            |_this, _updater, event: &UpdateControllerEvent, _window, cx| {
                if matches!(event, UpdateControllerEvent::StateChanged) {
                    cx.notify();
                }
            },
        );
        let store_sub = cx.subscribe_in(
            &store,
            window,
            |_this, _store, event: &UiStoreEvent, _window, cx| {
                if matches!(event, UiStoreEvent::SettingsChanged) {
                    cx.notify();
                }
            },
        );

        Self {
            store,
            updater,
            dialog_open_flag,
            brand_icon: brand_icon::brand_about_render_image(),
            _subscriptions: vec![updater_sub, store_sub],
        }
    }

    fn toggle_auto_check(&self, enabled: bool, cx: &mut Context<Self>) {
        UiCommands::set_auto_check_updates(&self.store, enabled, cx);
    }

    fn skip_version(&self, version: String, window: &mut Window, cx: &mut Context<Self>) {
        self.updater.update(cx, |u, cx| {
            u.skip_version(version, cx);
        });
        window.close_dialog(cx);
    }

    fn render_header(
        &self,
        info: Option<&UpdateInfo>,
        current_version: &str,
        palette: &UpdateDialogPalette,
    ) -> AnyElement {
        let brand = self.brand_icon.clone();
        let current_ver = info
            .map(|i| i.current_version.as_str())
            .unwrap_or(current_version);
        let latest_ver = info.map(|i| i.latest_version.as_str());
        let published_at = info
            .map(|i| i.published_at.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let release_url = info
            .map(|i| i.release_url.clone())
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| format!("{}/releases", loom_pal::updater::REPOSITORY_URL));

        h_flex()
            .w_full()
            .items_center()
            .gap_3()
            .when_some(brand, |this, icon| {
                this.child(img(icon).size(px(40.)).flex_shrink_0())
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(palette.fg)
                                    .child(i18n::tr("app.window_title")),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(palette.radius)
                                            .bg(palette.muted_bg.opacity(0.75))
                                            .text_xs()
                                            .font_family(palette.mono_font.clone())
                                            .text_color(palette.muted_fg)
                                            .child(format!("v{current_ver}")),
                                    )
                                    .when_some(latest_ver, |row, latest| {
                                        row.child(
                                            div().text_xs().text_color(palette.muted_fg).child("→"),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(palette.radius)
                                                .bg(palette.primary.opacity(0.16))
                                                .text_xs()
                                                .font_medium()
                                                .font_family(palette.mono_font.clone())
                                                .text_color(palette.accent_fg)
                                                .child(format!("v{latest}")),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .when_some(published_at, |row, date| {
                                row.child(div().text_xs().text_color(palette.muted_fg).child(date))
                            })
                            .child(
                                Link::new("update-dialog-github-release-link")
                                    .text_xs()
                                    .on_click(move |_, window, cx| {
                                        if let Err(err) =
                                            loom_pal::updater::open_external_url(&release_url)
                                        {
                                            let msg = rust_i18n::t!(
                                                "settings.about_open_url_failed",
                                                error = err.to_string()
                                            )
                                            .into_owned();
                                            window.push_notification(Notification::error(msg), cx);
                                        }
                                    })
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(i18n::tr("update.view_on_github"))
                                            .child(
                                                Icon::new(gpui_kit::assets::IconName::ExternalLink)
                                                    .xsmall(),
                                            ),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_changelog(notes: &str, palette: &UpdateDialogPalette) -> AnyElement {
        let blocks = parse_changelog_lines(notes);

        let content: Vec<AnyElement> = if blocks.is_empty() {
            vec![
                div()
                    .text_sm()
                    .text_color(palette.muted_fg)
                    .child(i18n::tr("update.changelog_empty"))
                    .into_any_element(),
            ]
        } else {
            blocks
                .into_iter()
                .map(|block| match block {
                    ChangelogBlock::Heading(text) => div()
                        .w_full()
                        .pt_1()
                        .text_sm()
                        .font_semibold()
                        .text_color(palette.fg)
                        .child(text)
                        .into_any_element(),
                    ChangelogBlock::Bullet(text) => h_flex()
                        .w_full()
                        .items_start()
                        .gap_2()
                        .pl_1()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(palette.muted_fg)
                                .child("•"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_xs()
                                .text_color(palette.fg)
                                .child(text),
                        )
                        .into_any_element(),
                    ChangelogBlock::Paragraph(text) => div()
                        .w_full()
                        .whitespace_normal()
                        .text_xs()
                        .text_color(palette.fg)
                        .child(text)
                        .into_any_element(),
                    ChangelogBlock::Spacer => div().h_1().into_any_element(),
                })
                .collect()
        };

        div()
            .w_full()
            .rounded(palette.radius)
            .bg(palette.muted_bg.opacity(0.45))
            .border_1()
            .border_color(palette.border)
            .child(
                v_flex()
                    .id("update-dialog-changelog-scroll")
                    .w_full()
                    .max_h(px(260.))
                    .overflow_y_scrollbar()
                    .gap_1p5()
                    .p_3()
                    .children(content),
            )
            .into_any_element()
    }

    fn render_status_panel(
        state: &UpdateState,
        palette: &UpdateDialogPalette,
    ) -> Option<AnyElement> {
        match state {
            UpdateState::Downloading { progress, .. } => {
                let percent = progress.percent();
                let percent_text = percent.map(|p| format!("{}%", p.round() as u32));
                let fill_ratio = percent.map(|p| (p / 100.0).clamp(0.0, 1.0)).unwrap_or(0.25);

                let bytes_text = match progress.total_bytes.filter(|&t| t > 0) {
                    Some(total) => format!(
                        "{} / {}",
                        format_bytes(progress.downloaded_bytes),
                        format_bytes(total)
                    ),
                    None => format_bytes(progress.downloaded_bytes),
                };
                let speed_text = (progress.speed_bytes_per_sec > 0)
                    .then(|| format_rate_bytes_per_sec(progress.speed_bytes_per_sec));

                Some(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .p_3()
                        .rounded(palette.radius)
                        .bg(palette.muted_bg.opacity(0.55))
                        .border_1()
                        .border_color(palette.border)
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(Spinner::new().small().color(palette.primary))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_medium()
                                                .text_color(palette.fg)
                                                .child(i18n::tr("update.downloading_title")),
                                        ),
                                )
                                .when_some(percent_text, |row, pct| {
                                    row.child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .font_family(palette.mono_font.clone())
                                            .text_color(palette.fg)
                                            .child(pct),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(6.))
                                .rounded_full()
                                .bg(palette.muted_bg)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(fill_ratio))
                                        .rounded_full()
                                        .bg(palette.primary),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(palette.mono_font.clone())
                                        .text_color(palette.muted_fg)
                                        .child(bytes_text),
                                )
                                .when_some(speed_text, |row, speed| {
                                    row.child(
                                        div()
                                            .text_xs()
                                            .font_family(palette.mono_font.clone())
                                            .text_color(palette.muted_fg)
                                            .child(speed),
                                    )
                                }),
                        )
                        .into_any_element(),
                )
            }
            UpdateState::Verifying { .. } => Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2p5()
                    .p_3()
                    .rounded(palette.radius)
                    .bg(palette.muted_bg.opacity(0.55))
                    .border_1()
                    .border_color(palette.border)
                    .child(Spinner::new().small().color(palette.primary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(palette.fg)
                            .child(i18n::tr("update.verifying_desc")),
                    )
                    .into_any_element(),
            ),
            UpdateState::ReadyToInstall { info, .. } => {
                let is_dev = info.install_kind == InstallKind::DevBuild;
                let (tint, icon_name, text) = if is_dev {
                    (
                        palette.warning,
                        IconName::Info,
                        i18n::tr("update.ready_dev_desc"),
                    )
                } else {
                    (
                        palette.success,
                        IconName::CircleCheck,
                        i18n::tr("update.ready_desc"),
                    )
                };
                Some(
                    h_flex()
                        .w_full()
                        .items_start()
                        .gap_2p5()
                        .p_3()
                        .rounded(palette.radius)
                        .bg(tint.opacity(0.12))
                        .border_1()
                        .border_color(tint.opacity(0.35))
                        .child(Icon::new(icon_name).small().text_color(tint))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_xs()
                                .text_color(palette.fg)
                                .child(text),
                        )
                        .into_any_element(),
                )
            }
            UpdateState::Applying { .. } => Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2p5()
                    .p_3()
                    .rounded(palette.radius)
                    .bg(palette.muted_bg.opacity(0.55))
                    .border_1()
                    .border_color(palette.border)
                    .child(Spinner::new().small().color(palette.primary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(palette.fg)
                            .child(i18n::tr("update.applying_desc")),
                    )
                    .into_any_element(),
            ),
            UpdateState::Error { message, .. } => Some(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2p5()
                    .p_3()
                    .rounded(palette.radius)
                    .bg(palette.danger.opacity(0.12))
                    .border_1()
                    .border_color(palette.danger.opacity(0.35))
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .small()
                            .text_color(palette.danger),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_xs()
                            .text_color(palette.danger)
                            .child(message.clone()),
                    )
                    .into_any_element(),
            ),
            UpdateState::Idle
            | UpdateState::Checking
            | UpdateState::UpToDate { .. }
            | UpdateState::Available(_) => None,
        }
    }

    fn render_footer(
        &self,
        state: &UpdateState,
        auto_check_updates: bool,
        border: Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let checkbox_row = h_flex().w_full().items_center().child(
            Checkbox::new("update-dialog-auto-check")
                .checked(auto_check_updates)
                .label(i18n::tr("update.auto_check_label"))
                .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                    this.toggle_auto_check(*checked, cx);
                })),
        );

        let (left_action, right_actions): (AnyElement, AnyElement) = match state {
            UpdateState::Available(info) => {
                let skip_ver = info.latest_version.clone();
                let info_for_dl = info.clone();
                let left = Button::new("update-dialog-skip-version")
                    .outline()
                    .label(i18n::tr("update.skip_version"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.skip_version(skip_ver.clone(), window, cx);
                    }))
                    .into_any_element();

                let right = h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-dialog-remind-later")
                            .outline()
                            .label(i18n::tr("update.remind_later"))
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("update-dialog-download")
                            .primary()
                            .label(i18n::tr("update.download_update"))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.updater.update(cx, |u, cx| {
                                    u.start_download(info_for_dl.clone(), cx);
                                });
                            })),
                    )
                    .into_any_element();

                (left, right)
            }
            UpdateState::Downloading { .. } => {
                let left = div().into_any_element();
                let right = h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-dialog-cancel-download")
                            .outline()
                            .label(i18n::tr("update.cancel_download"))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.updater.update(cx, |u, cx| {
                                    u.cancel_download(cx);
                                });
                            })),
                    )
                    .into_any_element();
                (left, right)
            }
            UpdateState::Verifying { .. } => {
                let left = div().into_any_element();
                let right = h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-dialog-verifying")
                            .primary()
                            .disabled(true)
                            .label(i18n::tr("update.verifying_btn")),
                    )
                    .into_any_element();
                (left, right)
            }
            UpdateState::Applying { .. } => {
                let left = div().into_any_element();
                let right = h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-dialog-applying")
                            .primary()
                            .disabled(true)
                            .label(i18n::tr("update.applying_btn")),
                    )
                    .into_any_element();
                (left, right)
            }
            UpdateState::ReadyToInstall { info, prepared } => {
                let is_dev = info.install_kind == InstallKind::DevBuild;
                let release_url = info.release_url.clone();
                let artifact_path = prepared.artifact_path.clone();

                let left = if is_dev {
                    Button::new("update-dialog-dev-release-page")
                        .outline()
                        .label(i18n::tr("update.view_release_page"))
                        .on_click(move |_, window, cx| {
                            if let Err(err) = loom_pal::updater::open_external_url(&release_url) {
                                let msg = rust_i18n::t!(
                                    "settings.about_open_url_failed",
                                    error = err.to_string()
                                )
                                .into_owned();
                                window.push_notification(Notification::error(msg), cx);
                            }
                        })
                        .into_any_element()
                } else {
                    div().into_any_element()
                };

                let right = h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-dialog-install-later")
                            .outline()
                            .label(i18n::tr("update.install_later"))
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(if is_dev {
                        Button::new("update-dialog-open-folder")
                            .primary()
                            .icon(IconName::FolderOpen)
                            .label(i18n::tr("update.open_download_folder"))
                            .on_click(move |_, window, cx| {
                                if let Err(err) =
                                    loom_pal::updater::reveal_in_file_manager(&artifact_path)
                                {
                                    window.push_notification(
                                        Notification::error(err.to_string()),
                                        cx,
                                    );
                                }
                            })
                    } else {
                        Button::new("update-dialog-install-restart")
                            .primary()
                            .label(i18n::tr("update.install_and_restart"))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.updater.update(cx, |u, cx| {
                                    u.apply_update(cx);
                                });
                            }))
                    })
                    .into_any_element();

                (left, right)
            }
            UpdateState::Error { info, .. } => {
                let release_url = info
                    .as_ref()
                    .map(|i| i.release_url.clone())
                    .filter(|u| !u.trim().is_empty())
                    .unwrap_or_else(|| format!("{}/releases", loom_pal::updater::REPOSITORY_URL));
                let retry_info = info.clone();

                let left = Button::new("update-dialog-error-release-page")
                    .outline()
                    .label(i18n::tr("update.view_release_page"))
                    .on_click(move |_, window, cx| {
                        if let Err(err) = loom_pal::updater::open_external_url(&release_url) {
                            let msg = rust_i18n::t!(
                                "settings.about_open_url_failed",
                                error = err.to_string()
                            )
                            .into_owned();
                            window.push_notification(Notification::error(msg), cx);
                        }
                    })
                    .into_any_element();

                let right = h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-dialog-error-close")
                            .outline()
                            .label(i18n::tr("common.close"))
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("update-dialog-retry")
                            .primary()
                            .label(i18n::tr("update.retry"))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.updater.update(cx, |u, cx| {
                                    if let Some(info) = retry_info.clone() {
                                        u.start_download(info, cx);
                                    } else {
                                        u.check_for_updates(true, cx);
                                    }
                                });
                            })),
                    )
                    .into_any_element();

                (left, right)
            }
            UpdateState::Idle | UpdateState::Checking | UpdateState::UpToDate { .. } => {
                let left = div().into_any_element();
                let right = Button::new("update-dialog-close")
                    .outline()
                    .label(i18n::tr("common.close"))
                    .on_click(|_, window, cx| {
                        window.close_dialog(cx);
                    })
                    .into_any_element();
                (left, right)
            }
        };

        v_flex()
            .w_full()
            .gap_3()
            .pt_3()
            .border_t_1()
            .border_color(border.opacity(0.6))
            .child(checkbox_row)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(left_action)
                    .child(right_actions),
            )
            .into_any_element()
    }
}

impl Drop for UpdateDialogBody {
    fn drop(&mut self) {
        self.dialog_open_flag.store(false, Ordering::Release);
    }
}

impl Render for UpdateDialogBody {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let auto_check_updates = self.store.read(cx).settings().auto_check_updates;
        let (state, current_version) = {
            let u = self.updater.read(cx);
            (u.state().clone(), u.current_version().to_owned())
        };
        let info = state.update_info();
        let palette = UpdateDialogPalette::from_cx(cx);

        let header = self.render_header(info, &current_version, &palette);
        let changelog = info.map(|i| Self::render_changelog(&i.notes, &palette));
        let status_panel = Self::render_status_panel(&state, &palette);
        let footer = self.render_footer(&state, auto_check_updates, palette.border, cx);

        v_flex()
            .w_full()
            .gap_3()
            .child(header)
            .when_some(changelog, |this, log| this.child(log))
            .when_some(status_panel, |this, panel| this.child(panel))
            .child(footer)
    }
}

/// Opens the shell-scoped **Update Available** CHANGELOG & download dialog, preventing
/// duplicate stacked dialogs if one is already open.
pub(crate) fn open_update_dialog(
    store: Entity<UiStore>,
    updater: Entity<UpdateController>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(dialog_open_flag) = updater.read(cx).try_acquire_dialog_slot() else {
        return;
    };

    let close_flag = Arc::clone(&dialog_open_flag);
    let dialog_view =
        cx.new(|cx| UpdateDialogBody::new(store, updater, dialog_open_flag, window, cx));

    window.open_dialog(cx, move |dialog, _window, _cx| {
        let flag = Arc::clone(&close_flag);
        dialog
            .w(px(520.))
            .centered()
            .title(i18n::tr("update.dialog_title"))
            .on_close(move |_, _, _| {
                flag.store(false, Ordering::Release);
            })
            .child(dialog_view.clone())
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext};
    use loom_config::{AppSettings, ConfigStore};
    use loom_engine::EngineCoordinator;
    use loom_pal::{NativeBackend, PlatformBackend as _};
    use loom_types::{InstallKind, UpdateInfo, UpdateState};

    use crate::bridge::{UiStore, UpdateController};

    use super::{ChangelogBlock, UpdateDialogBody, open_update_dialog, parse_changelog_lines};

    #[test]
    fn parse_changelog_lines_extracts_headings_bullets_paragraphs_and_collapses_blanks() {
        let md = "\n\n### 新增功能\n- 支持 **自动检查更新**\n* 新增 `关于` 卡片\n\n\n## 修复\n修复了某问题。\n\n";
        let blocks = parse_changelog_lines(md);
        assert_eq!(
            blocks,
            vec![
                ChangelogBlock::Heading("新增功能".to_owned()),
                ChangelogBlock::Bullet("支持 自动检查更新".to_owned()),
                ChangelogBlock::Bullet("新增 关于 卡片".to_owned()),
                ChangelogBlock::Spacer,
                ChangelogBlock::Heading("修复".to_owned()),
                ChangelogBlock::Paragraph("修复了某问题。".to_owned()),
            ]
        );

        assert!(parse_changelog_lines("   \n\n  ").is_empty());
    }

    #[gpui_kit::test]
    fn update_dialog_checkbox_and_skip_version_persist_and_deduplicate_open(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);

        let dir = tempfile::tempdir().expect("create temp dir");
        let config_path = dir.path().join("settings.toml");
        let config_store = ConfigStore::new(config_path.clone());
        let settings = AppSettings::default();
        assert!(settings.auto_check_updates);
        assert_eq!(settings.skipped_update_version, None);

        let backend = NativeBackend::initialize().expect("init native backend");
        let coordinator =
            Arc::new(EngineCoordinator::new(backend, settings.clone()).expect("start coordinator"));
        let store = cx.new(|cx| UiStore::new(Arc::clone(&coordinator), config_store, settings, cx));
        let updater = cx.new(|_| UpdateController::new_for_test(store.clone()));

        let info = UpdateInfo {
            current_version: "0.1.0".to_owned(),
            latest_version: "0.2.0".to_owned(),
            published_at: "2026-12-10".to_owned(),
            release_url: "https://github.com/wangdiandao/Loom/releases/tag/v0.2.0".to_owned(),
            notes: "### Added\n- Auto-update support\n- About section".to_owned(),
            artifact: None,
            install_kind: InstallKind::Portable,
        };
        updater.update(cx, |u, cx| {
            u.inject_state_for_test(UpdateState::Available(info.clone()), cx);
        });

        let mut body_handle = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let flag = updater
                    .read(cx)
                    .try_acquire_dialog_slot()
                    .expect("acquire first dialog slot");
                let body = cx.new(|cx| {
                    UpdateDialogBody::new(store.clone(), updater.clone(), flag, window, cx)
                });
                body_handle = Some(body.clone());
                cx.new(|cx| gpui_kit::base::Root::new(body, window, cx))
            })
            .expect("open update dialog test window")
        });
        let body = body_handle.expect("UpdateDialogBody constructed");
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| window.draw(cx).clear(cx));

        // While dialog slot is held, open_update_dialog must be a no-op (no stacked duplicate).
        vcx.update(|window, cx| {
            open_update_dialog(store.clone(), updater.clone(), window, cx);
            assert!(!window.has_active_dialog(cx));
        });

        // Toggling the footer auto-check checkbox persists to settings.toml in sync with Settings.
        vcx.update(|window, cx| {
            body.update(cx, |view, cx| {
                view.toggle_auto_check(false, cx);
            });
            window.draw(cx).clear(cx);
            assert!(!store.read(cx).settings().auto_check_updates);
        });
        let reloaded_auto = ConfigStore::new(config_path.clone())
            .load()
            .expect("reload after auto-check toggle");
        assert!(!reloaded_auto.auto_check_updates);

        // Clicking "Skip this version" persists `skipped_update_version = Some("0.2.0")`.
        vcx.update(|window, cx| {
            body.update(cx, |view, cx| {
                view.skip_version("0.2.0".to_owned(), window, cx);
            });
            assert_eq!(
                store.read(cx).settings().skipped_update_version.as_deref(),
                Some("0.2.0")
            );
        });
        let reloaded_skip = ConfigStore::new(config_path)
            .load()
            .expect("reload after skip version");
        assert_eq!(
            reloaded_skip.skipped_update_version.as_deref(),
            Some("0.2.0")
        );

        drop(body);
        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        coordinator.shutdown();
    }
}
