//! Network tab for the on-demand Process Inspector displaying TCP/UDP sockets
//! with confirmed Disconnect actions for active TCP connections.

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
    Styled as _, Window, div, px,
};
use loom_types::{CapabilityFlags, SocketProtocol};

use crate::bridge::{UiCommands, UiStore};
use crate::i18n;

use super::{ProcessInspectorView, render_section_state_placeholder};

/// Formats a [`SocketProtocol`] as a concise uppercase protocol label.
pub(super) const fn format_socket_protocol(proto: SocketProtocol) -> &'static str {
    match proto {
        SocketProtocol::Tcp => "TCP",
        SocketProtocol::Tcp6 => "TCPv6",
        SocketProtocol::Udp => "UDP",
        SocketProtocol::Udp6 => "UDPv6",
    }
}

/// Formats an IPv4/IPv6 endpoint as `addr:port` (bracketing IPv6 addresses).
pub(super) fn format_endpoint(addr: &str, port: u16) -> String {
    if addr.contains(':') {
        format!("[{addr}]:{port}")
    } else {
        format!("{addr}:{port}")
    }
}

#[allow(clippy::too_many_arguments)]
fn open_disconnect_confirm(
    store: Entity<UiStore>,
    local_addr: String,
    local_port: u16,
    remote_addr: String,
    remote_port: u16,
    window: &mut Window,
    cx: &mut App,
) {
    let local_display = format_endpoint(&local_addr, local_port);
    let remote_display = format_endpoint(&remote_addr, remote_port);
    let confirmed = Rc::new(Cell::new(false));

    window.open_dialog(cx, move |dialog, _window, cx| {
        let store_ok = store.clone();
        let store_btn = store.clone();
        let confirmed_ok = Rc::clone(&confirmed);
        let confirmed_btn = Rc::clone(&confirmed);
        let la_ok = local_addr.clone();
        let ra_ok = remote_addr.clone();
        let la_btn = local_addr.clone();
        let ra_btn = remote_addr.clone();
        let fg = cx.theme().foreground;
        let msg = rust_i18n::t!(
            "inspector.net_disconnect_confirm_message",
            local = local_display.as_str(),
            remote = remote_display.as_str()
        )
        .into_owned();

        dialog
            .w(px(440.))
            .centered()
            .title(i18n::tr("inspector.net_disconnect_confirm_title"))
            .child(div().text_sm().text_color(fg).child(msg))
            .on_ok(move |_, _, cx| {
                if !confirmed_ok.replace(true) {
                    UiCommands::close_tcp_connection(
                        &store_ok,
                        la_ok.clone(),
                        local_port,
                        ra_ok.clone(),
                        remote_port,
                        cx,
                    );
                }
                true
            })
            .footer(
                DialogFooter::new()
                    .gap_2()
                    .child(
                        Button::new("inspector-net-disconnect-cancel")
                            .outline()
                            .label(i18n::tr("common.cancel"))
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("inspector-net-disconnect-ok")
                            .danger()
                            .label(i18n::tr("inspector.net_disconnect_confirm_action"))
                            .on_click(move |_, window, cx| {
                                if !confirmed_btn.replace(true) {
                                    UiCommands::close_tcp_connection(
                                        &store_btn,
                                        la_btn.clone(),
                                        local_port,
                                        ra_btn.clone(),
                                        remote_port,
                                        cx,
                                    );
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

pub(super) fn render_network_tab(
    view: &ProcessInspectorView,
    cx: &mut Context<ProcessInspectorView>,
) -> AnyElement {
    let slice = &view.slice;
    if let Some(placeholder) =
        render_section_state_placeholder(slice.connections_state, &view.store, cx)
    {
        return placeholder;
    }

    let theme = cx.theme();
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let border = theme.border;
    let header_bg = theme.secondary.opacity(0.45);
    let mono_font = theme.mono_font_family.clone();

    if slice.data.connections.is_empty() {
        return v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .text_sm()
                    .text_color(muted_fg)
                    .child(i18n::tr("inspector.net_empty")),
            )
            .into_any_element();
    }

    let disconnect_supported = !slice.target_exited
        && view
            .store
            .read(cx)
            .capabilities()
            .contains(CapabilityFlags::TCP_DISCONNECT);
    let disconnect_label = i18n::tr("inspector.net_disconnect");
    let store = view.store.clone();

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
                .w(px(64.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.net_col_protocol")),
        )
        .child(
            div()
                .w(px(108.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.net_col_state")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(i18n::tr("inspector.net_col_local")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(i18n::tr("inspector.net_col_remote")),
        )
        .child(
            div()
                .w(px(108.))
                .flex_shrink_0()
                .child(i18n::tr("inspector.net_col_actions")),
        );

    let rows = slice.data.connections.iter().enumerate().map(|(ix, rec)| {
        let local_text = format_endpoint(&rec.local_addr, rec.local_port);
        let remote_text = match (rec.remote_addr.as_deref(), rec.remote_port) {
            (Some(addr), Some(port)) => format_endpoint(addr, port),
            _ => "—".to_owned(),
        };
        let can_disc = disconnect_supported && rec.can_disconnect();
        let store_disc = store.clone();
        let la = rec.local_addr.to_string();
        let lp = rec.local_port;
        let ra = rec.remote_addr.as_deref().unwrap_or("").to_owned();
        let rp = rec.remote_port.unwrap_or(0);
        let d_label = disconnect_label.clone();

        h_flex()
            .id(("inspector-net-row", ix))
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
                    .child(format_socket_protocol(rec.protocol)),
            )
            .child(
                div()
                    .w(px(108.))
                    .flex_shrink_0()
                    .truncate()
                    .text_color(muted_fg)
                    .child(rec.state.to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font.clone())
                    .text_color(fg)
                    .child(local_text),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font.clone())
                    .text_color(muted_fg)
                    .child(remote_text),
            )
            .child(
                div().w(px(108.)).flex_shrink_0().child(
                    Button::new(("insp-net-disconnect", ix))
                        .xsmall()
                        .danger()
                        .outline()
                        .icon(IconName::CircleX)
                        .label(d_label)
                        .disabled(!can_disc)
                        .on_click(move |_, window, cx| {
                            open_disconnect_confirm(
                                store_disc.clone(),
                                la.clone(),
                                lp,
                                ra.clone(),
                                rp,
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
                .id("inspector-network-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scrollbar()
                .children(rows),
        )
        .into_any_element()
}
