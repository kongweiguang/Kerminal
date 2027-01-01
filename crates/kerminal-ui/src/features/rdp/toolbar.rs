//! Compact remote desktop toolbar and connection status feedback.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, IntoElement, SharedString, Window,
    base::{StyledExt as _, TestSupportExt as _},
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        spinner::Spinner,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    rems,
};
use kerminal_application::connections::rdp_session::RdpSessionPhase;

use super::{
    toolbar_controls::{
        capture_button, detach_button, display_button, fullscreen_button, shortcuts_button,
        toolbar_visibility_button,
    },
    view::{RdpSessionView, RdpViewPhase},
};

/// Session state corresponds to the real connection phase; TCP establishment must not show as connected early.
///
/// @author kongweiguang
pub(crate) fn phase_label(phase: RdpViewPhase) -> SharedString {
    match phase {
        RdpViewPhase::Idle => crate::locale::text("准备连接", "Ready to connect"),
        RdpViewPhase::Session(RdpSessionPhase::ConnectingTcp) => {
            crate::locale::text("正在连接", "Connecting")
        }
        RdpViewPhase::Session(RdpSessionPhase::NegotiatingTls) => {
            crate::locale::text("正在协商安全连接", "Negotiating security")
        }
        RdpViewPhase::Session(RdpSessionPhase::Authenticating) => {
            crate::locale::text("正在认证", "Authenticating")
        }
        RdpViewPhase::Session(RdpSessionPhase::WaitingFirstFrame) => {
            crate::locale::text("正在等待桌面", "Waiting for desktop")
        }
        RdpViewPhase::Session(RdpSessionPhase::Connected) => {
            crate::locale::text("已连接", "Connected")
        }
        RdpViewPhase::Session(RdpSessionPhase::Reconnecting) => {
            crate::locale::text("正在重连", "Reconnecting")
        }
        RdpViewPhase::Session(RdpSessionPhase::Disconnected) => {
            crate::locale::text("已断开", "Disconnected")
        }
        RdpViewPhase::Session(RdpSessionPhase::Failed) => {
            crate::locale::text("连接失败", "Connection failed")
        }
    }
}

/// The status hint only aggregates public information already reported; the full fingerprint remains visible in the Context panel.
pub(super) fn status_summary(view: &RdpSessionView) -> SharedString {
    let mut summary = format!("{} · {}", view.host_name, phase_label(view.phase));
    if !view.endpoint.is_empty() {
        summary.push_str(&format!("\n{}", view.endpoint));
    }
    if let Some(subject) = &view.metadata.cert_subject {
        summary.push_str(&format!("\n{subject}"));
    }
    if let Some(fingerprint) = &view.metadata.cert_sha256 {
        summary.push_str(&format!("\nSHA-256: {fingerprint}"));
    }
    summary.into()
}

/// The toolbar only offers connection operations for the active session; the fullscreen entry shares the narrow-window layout with other controls.
pub(super) fn render(
    view: &mut RdpSessionView,
    window: &mut Window,
    cx: &mut Context<RdpSessionView>,
) -> AnyElement {
    let width = view
        .canvas_bounds
        .map_or(window.viewport_size().width, |bounds| bounds.size.width)
        .min(window.viewport_size().width);
    let compact = width < window.rem_size() * 36.0;
    let connected = view.phase == RdpViewPhase::Session(RdpSessionPhase::Connected);
    let reconnecting = view.phase == RdpViewPhase::Session(RdpSessionPhase::Reconnecting);
    let connecting = matches!(
        view.phase,
        RdpViewPhase::Session(
            RdpSessionPhase::ConnectingTcp
                | RdpSessionPhase::NegotiatingTls
                | RdpSessionPhase::Authenticating
                | RdpSessionPhase::WaitingFirstFrame
        )
    );
    let dot = if connected {
        cx.theme().success
    } else if matches!(view.phase, RdpViewPhase::Session(RdpSessionPhase::Failed)) {
        cx.theme().danger
    } else {
        cx.theme().muted_foreground
    };
    let summary = status_summary(view);
    let mut info = div()
        .id("rdp-host-status")
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .overflow_hidden()
        .tooltip(move |window, cx| Tooltip::new(summary.clone()).build(window, cx))
        .child(div().size_2().flex_shrink_0().rounded_full().bg(dot))
        .child(div().min_w_0().truncate().child(view.host_name.clone()))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(cx.theme().muted_foreground)
                .text_sm()
                .child(view.endpoint.clone()),
        );
    let resolution = view.metadata.resolution;
    if resolution.0 > 0 && resolution.1 > 0 {
        info = info.child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(format!("{} × {}", resolution.0, resolution.1)),
        );
    }
    if let Some(rtt) = view.metadata.rtt_ms {
        info = info.child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(format!("{rtt} ms")),
        );
    }
    if reconnecting {
        info = info.child(Spinner::new().small());
    }
    let mut bar = div()
        .h(rems(2.25))
        .min_w_0()
        .overflow_hidden()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .border_b_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
        .text_color(cx.theme().foreground)
        .child(info);
    if connected || reconnecting {
        bar = bar
            .child(display_button(view, cx))
            .child(shortcuts_button(view, compact, cx))
            .child(capture_button(view, compact, cx))
            .child(fullscreen_button(view, compact, cx))
            .child(detach_button(view, cx))
            .child(toolbar_visibility_button(false, cx));
    } else if connecting {
        let label = crate::locale::text("取消", "Cancel");
        bar = bar.child(
            Button::new("rdp-connect")
                .small()
                .ghost()
                .accessibility_label(label.clone())
                .tooltip(label.clone())
                .when(compact, |button| button.icon(gpui_kit::assets::IconName::X))
                .when(!compact, |button| button.label(label))
                .disabled(view.is_closing())
                .on_click(cx.listener(|view, _, _, cx| view.disconnect(false, cx))),
        );
    }
    if view.detached && !connected && !reconnecting {
        // Disconnected and authentication states must still allow returning to the original tab; connection state must not block restoring window ownership.
        bar = bar.child(detach_button(view, cx));
    }
    bar.into_any_element()
}

/// When hidden, the entry is absolutely positioned above the canvas; hovering expands quick actions without changing the canvas size.
pub(super) fn render_hidden(view: &RdpSessionView, cx: &mut Context<RdpSessionView>) -> AnyElement {
    let mut handle = div()
        .id("rdp-hidden-toolbar-handle")
        .test_support()
        .flex()
        .items_center()
        .justify_center()
        .rounded_b_md()
        .border_1()
        .border_t_0()
        .border_color(cx.theme().border)
        .bg(cx.theme().popover)
        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
            if view.hidden_toolbar_hovered != *hovered {
                view.hidden_toolbar_hovered = *hovered;
                cx.notify();
            }
        }));
    if view.hidden_toolbar_hovered {
        // The expand button stays centered, so after hover the user's original click never lands on a different action.
        handle = handle
            .child(fullscreen_button(view, true, cx))
            .child(toolbar_visibility_button(true, cx))
            .child(detach_button(view, cx));
    } else {
        handle = handle.child(
            toolbar_visibility_button(true, cx)
                .xsmall()
                .w(rems(2.25))
                .h(rems(0.875)),
        );
    }
    div()
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .flex()
        .justify_center()
        .child(handle)
        .into_any_element()
}

/// Idle and terminal states provide the single connect entry; connecting keeps progress, reconnecting keeps the last frame.
pub(super) fn overlay(
    view: &RdpSessionView,
    cx: &mut Context<RdpSessionView>,
) -> Option<AnyElement> {
    let connecting = matches!(
        view.phase,
        RdpViewPhase::Session(
            RdpSessionPhase::ConnectingTcp
                | RdpSessionPhase::NegotiatingTls
                | RdpSessionPhase::Authenticating
                | RdpSessionPhase::WaitingFirstFrame
        )
    );
    if matches!(
        view.phase,
        RdpViewPhase::Session(RdpSessionPhase::Connected | RdpSessionPhase::Reconnecting)
    ) {
        return None;
    }
    let mut card = div()
        .debug_selector(|| "rdp-status-card".into())
        .w(rems(22.0))
        .max_w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .p_5()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().popover)
        .text_color(cx.theme().foreground)
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_semibold()
                .child(view.host_name.clone()),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(view.endpoint.clone()),
        )
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(phase_label(view.phase)),
        );
    if let Some(detail) = &view.detail {
        card = card.child(
            div()
                .debug_selector(|| "rdp-status-error".into())
                .w_full()
                .min_w_0()
                .rounded_sm()
                .p_2()
                .bg(cx.theme().danger.opacity(0.1))
                .whitespace_normal()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(detail.clone()),
        );
    }
    if view.auth_failed {
        card = card.child(view.password.clone());
    }
    if connecting {
        card = card.child(Spinner::new().small());
    } else {
        let label = if view.phase == RdpViewPhase::Idle {
            crate::locale::text("连接", "Connect")
        } else {
            crate::locale::text("重新连接", "Reconnect")
        };
        card = card.child(
            Button::new("rdp-overlay-connect")
                .small()
                .primary()
                .label(label)
                .disabled(view.is_closing())
                .on_click(cx.listener(|view, _, _, cx| view.retry(cx))),
        );
    }
    Some(
        div()
            .absolute()
            .inset_0()
            .p_4()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
            .into_any_element(),
    )
}
