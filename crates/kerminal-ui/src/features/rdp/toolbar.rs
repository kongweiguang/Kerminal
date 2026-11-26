//! 远程桌面紧凑工具栏和连接状态反馈。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClipboardItem, Context, IntoElement, Window,
    base::StyledExt as _,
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

/// 工具栏宽度跟随实际画布；窄区域改用带可访问名称和提示的图标操作。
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
    let owner = cx.entity().clone();
    let resolution = view.metadata.resolution;
    let capture = view.capturing;
    let scale = view.saved.scale_mode;
    let mut info = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .overflow_hidden()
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
    if let Some(cert) = view.metadata.cert_sha256.clone() {
        bar = bar.child(
            Button::new("rdp-certificate")
                .small()
                .ghost()
                .accessibility_label(crate::locale::text("证书", "Certificate"))
                .when(compact, |button| {
                    button.icon(gpui_kit::assets::IconName::Copy)
                })
                .when(!compact, |button| {
                    button.label(crate::locale::text("证书", "Certificate"))
                })
                .tooltip(crate::locale::text(
                    "点击复制证书指纹",
                    "Click to copy certificate fingerprint",
                ))
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(cert.clone()))
                }),
        );
    }
    bar = bar.child(
        Button::new("rdp-capture")
            .small()
            .when(capture, |button| button.primary())
            .accessibility_label(crate::locale::text("键盘捕获", "Capture shortcuts"))
            .when(compact, |button| {
                button.icon(gpui_kit::assets::IconName::Keyboard)
            })
            .when(!compact, |button| {
                button.label(crate::locale::text("键盘捕获", "Capture shortcuts"))
            })
            .tooltip(crate::locale::text(
                "键盘捕获：按 Ctrl+Alt+Shift 释放",
                "Capture shortcuts; press Ctrl+Alt+Shift to release",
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
            .accessibility_label(crate::locale::text("特殊按键", "Special keys"))
            .when(compact, |button| {
                button.icon(gpui_kit::assets::IconName::Settings2)
            })
            .when(!compact, |button| {
                button.label(crate::locale::text("特殊按键", "Special keys"))
            })
            .tooltip(crate::locale::text("特殊按键", "Special keys"))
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
            .tooltip(crate::locale::text(
                "1:1 模式：Alt+滚轮滚动，Alt+Shift+滚轮水平滚动",
                "In 1:1 mode: Alt+wheel to pan, Alt+Shift+wheel horizontally",
            ))
            .on_click(cx.listener(|view, _, window, cx| {
                view.saved.scale_mode = if view.saved.scale_mode == RdpScaleMode::Fit {
                    RdpScaleMode::Native
                } else {
                    RdpScaleMode::Fit
                };
                if view.saved.scale_mode == RdpScaleMode::Fit {
                    view.native_scroll = (0.0, 0.0);
                }
                if let Some(bounds) = view.canvas_bounds.take() {
                    view.canvas_resized(bounds, window.scale_factor(), cx);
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
            .accessibility_label(label.clone())
            .tooltip(label.clone())
            .when(compact, |button| {
                button.icon(if connected || reconnecting {
                    gpui_kit::assets::IconName::Unplug
                } else if connecting {
                    gpui_kit::assets::IconName::X
                } else {
                    gpui_kit::assets::IconName::Play
                })
            })
            .when(!compact, |button| button.label(label))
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
            .p_4()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
            .into_any_element(),
    )
}
