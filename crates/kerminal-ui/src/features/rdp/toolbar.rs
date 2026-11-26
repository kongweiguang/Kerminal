//! 远程桌面紧凑工具栏和连接状态反馈。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, IntoElement, Window,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
        spinner::Spinner,
    },
    div,
    prelude::*,
    rems,
};
use kerminal_application::connections::rdp_session::{
    RdpInputCommand, RdpSessionPhase, RdpSpecialKeyCombo,
};

use super::{
    content::RdpScaleMode,
    view::{RdpSessionView, RdpViewPhase},
};

/// 会话状态对应真实连接阶段；TCP 建立不能提前显示为已连接。
///
/// @author kongweiguang
pub(crate) fn phase_label(phase: RdpViewPhase) -> gpui_kit::SharedString {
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

/// 重连先关闭旧会话，防止同一标签同时拥有两个远端桌面。
fn connect_or_retry(view: &mut RdpSessionView, cx: &mut Context<RdpSessionView>) {
    view.retry(cx);
}

/// 单行工具栏使用语义主题令牌，常用动作不依赖悬停才能发现。
pub(super) fn render(view: &mut RdpSessionView, cx: &mut Context<RdpSessionView>) -> AnyElement {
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
    let owner = cx.entity().clone();
    let resolution = view.metadata.resolution;
    let capture = view.capturing;
    let scale = view.saved.scale_mode;
    let mut bar = div()
        .h(rems(2.25))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .border_b_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
        .text_color(cx.theme().foreground)
        .child(div().size_2().rounded_full().bg(dot))
        .child(div().min_w_0().truncate().child(view.host_name.clone()))
        .child(
            div()
                .text_color(cx.theme().muted_foreground)
                .text_sm()
                .child(view.endpoint.clone()),
        );
    if resolution.0 > 0 && resolution.1 > 0 {
        bar = bar.child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(format!("{} × {}", resolution.0, resolution.1)),
        );
    }
    if let Some(rtt) = view.metadata.rtt_ms {
        bar = bar.child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(format!("{rtt} ms")),
        );
    }
    if reconnecting {
        bar = bar.child(Spinner::new().small());
    }
    bar = bar.child(div().flex_1());
    if let Some(cert) = view.metadata.cert_sha256.clone() {
        bar = bar.child(
            Button::new("rdp-certificate")
                .small()
                .ghost()
                .label(crate::locale::text("证书", "Certificate"))
                .tooltip(cert),
        );
    }
    bar = bar.child(
        Button::new("rdp-capture")
            .small()
            .when(capture, |button| button.primary())
            .label(crate::locale::text("键盘捕获", "Capture keyboard"))
            .tooltip(crate::locale::text(
                "按 Ctrl+Alt+Shift 释放捕获",
                "Press Ctrl+Alt+Shift to release",
            ))
            .disabled(!connected || view.is_closing())
            .on_click(cx.listener(|view, _, window: &mut Window, cx| {
                if view.capturing {
                    if let Err(error) = view.release_capture() {
                        view.detail = Some(error.public_message().to_owned());
                    }
                } else {
                    view.capturing = true;
                    window.focus(&view.focus, cx);
                }
                view.state_changed(window, cx);
                cx.notify();
            })),
    );
    bar = bar.child(
        Button::new("rdp-special-keys")
            .small()
            .ghost()
            .label(crate::locale::text("特殊按键", "Special keys"))
            .dropdown_caret(true)
            .disabled(!connected || view.is_closing())
            .dropdown_menu(move |mut menu, _, _| {
                for (label, combo) in [
                    ("Ctrl+Alt+Del", RdpSpecialKeyCombo::CtrlAltDel),
                    ("Win", RdpSpecialKeyCombo::WinKey),
                    ("Alt+Tab", RdpSpecialKeyCombo::AltTab),
                    ("PrintScreen", RdpSpecialKeyCombo::PrintScreen),
                ] {
                    let owner = owner.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, app| {
                        owner.update(app, |view, cx| {
                            view.send_input(RdpInputCommand::SendSpecialCombo(combo), cx)
                        });
                    }));
                }
                menu
            }),
    );
    bar = bar.child(
        Button::new("rdp-scale")
            .small()
            .ghost()
            .label(if scale == RdpScaleMode::Fit {
                crate::locale::text("自适应", "Fit")
            } else {
                "1:1".into()
            })
            .on_click(cx.listener(|view, _, window, cx| {
                view.saved.scale_mode = if view.saved.scale_mode == RdpScaleMode::Fit {
                    RdpScaleMode::Native
                } else {
                    RdpScaleMode::Fit
                };
                if let Some(bounds) = view.canvas_bounds.take() {
                    view.canvas_resized(bounds, cx);
                }
                view.state_changed(window, cx);
                cx.notify();
            })),
    );
    let label = if connected || reconnecting {
        crate::locale::text("断开", "Disconnect")
    } else if connecting {
        crate::locale::text("取消", "Cancel")
    } else {
        crate::locale::text("连接", "Connect")
    };
    bar.child(
        Button::new("rdp-connect")
            .small()
            .ghost()
            .label(label)
            .disabled(view.is_closing())
            .on_click(cx.listener(move |view, _, _, cx| {
                if connected || reconnecting || connecting {
                    view.disconnect(false, cx);
                } else {
                    connect_or_retry(view, cx);
                }
            })),
    )
    .into_any_element()
}

/// 初始、连接中和错误态在画布内部居中，重连时保留最后一帧不遮挡远端桌面。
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
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .p_4()
        .bg(cx.theme().background)
        .text_color(cx.theme().foreground)
        .child(div().child(view.host_name.clone()))
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(view.endpoint.clone()),
        )
        .child(div().child(phase_label(view.phase)));
    if let Some(detail) = &view.detail {
        card = card.child(
            div()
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
    }
    let label = if connecting {
        crate::locale::text("取消", "Cancel")
    } else if view.phase == RdpViewPhase::Idle {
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
            .on_click(cx.listener(move |view, _, _, cx| {
                if connecting {
                    view.disconnect(false, cx);
                } else {
                    connect_or_retry(view, cx);
                }
            })),
    );
    Some(
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
            .into_any_element(),
    )
}
