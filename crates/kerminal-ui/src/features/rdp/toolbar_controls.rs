//! 远端分辨率、视图缩放和系统快捷键菜单。
//!
//! @author kongweiguang

use gpui_kit::{
    Context,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
    },
    prelude::*,
};
use kerminal_application::connections::rdp_session::{
    RdpInputCommand, RdpScancodeKind, RdpSpecialKeyCombo,
};

use super::{content::RdpScaleMode, view::RdpSessionView};

/// 远端尺寸与本地缩放分别展示，避免固定分辨率被误认成自动调整。
pub(super) fn display_button(
    view: &RdpSessionView,
    cx: &mut Context<RdpSessionView>,
) -> impl gpui_kit::IntoElement + use<> {
    let fixed = view.display.as_ref().and_then(|display| {
        if display.fullscreen {
            None
        } else {
            display.width.zip(display.height)
        }
    });
    let scale = view.saved.scale_mode;
    let label = if scale == RdpScaleMode::Native {
        "1:1".into()
    } else if let Some((width, height)) = fixed {
        format!("{width}×{height}").into()
    } else {
        crate::locale::text("自适应", "Fit")
    };
    let owner = cx.entity().clone();
    Button::new("rdp-scale")
        .small()
        .ghost()
        .label(label)
        .accessibility_label(crate::locale::text(
            "显示与分辨率",
            "Display and resolution",
        ))
        .tooltip(crate::locale::text(
            "显示与分辨率；1:1 模式可用 Alt+滚轮平移",
            "Display and resolution; use Alt+wheel to pan in 1:1 mode",
        ))
        .dropdown_caret(true)
        .disabled(!view.is_connected())
        .dropdown_menu(move |mut menu, _, _| {
            let target = owner.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("自适应窗口", "Fit window"))
                    .checked(fixed.is_none())
                    .on_click(move |_, window, app| {
                        target.update(app, |view, cx| {
                            view.select_display_size(None, cx);
                            view.state_changed(window, cx);
                        });
                    }),
            );
            for (width, height) in [(1920, 1080), (1600, 900), (1440, 900), (1280, 720)] {
                let target = owner.clone();
                menu = menu.item(
                    PopupMenuItem::new(format!("{width} × {height}"))
                        .checked(fixed == Some((width, height)))
                        .on_click(move |_, window, app| {
                            target.update(app, |view, cx| {
                                view.select_display_size(Some((width, height)), cx);
                                view.state_changed(window, cx);
                            });
                        }),
                );
            }
            menu = menu.item(PopupMenuItem::separator());
            for (label, mode) in [
                (
                    crate::locale::text("适应画面 (Fit)", "Scale to fit"),
                    RdpScaleMode::Fit,
                ),
                (
                    crate::locale::text("原始尺寸 (1:1)", "Original size (1:1)"),
                    RdpScaleMode::Native,
                ),
            ] {
                let target = owner.clone();
                menu = menu.item(PopupMenuItem::new(label).checked(scale == mode).on_click(
                    move |_, window, app| {
                        target.update(app, |view, cx| {
                            if !view.is_connected() {
                                return;
                            }
                            view.saved.scale_mode = mode;
                            if mode == RdpScaleMode::Fit {
                                view.native_scroll = (0.0, 0.0);
                            }
                            view.state_changed(window, cx);
                            cx.notify();
                        });
                    },
                ));
            }
            menu
        })
}

/// 临时扫描码按逆序释放，已有按键保持原状；发送失败时保留未释放键供失焦清理。
pub(super) fn send_windows_shortcut(
    view: &mut RdpSessionView,
    scancode: u8,
    cx: &mut Context<RdpSessionView>,
) {
    if !view.is_connected() {
        return;
    }
    let Some(session) = view.session.clone() else {
        return;
    };
    let keys = [
        (
            "rdp-shortcut-win",
            0x5b,
            RdpScancodeKind::Extended,
            view.keyboard.platform_pressed(),
        ),
        (
            "rdp-shortcut-key",
            scancode,
            RdpScancodeKind::Normal,
            view.pressed_keys
                .values()
                .any(|&(code, kind)| code == scancode && kind == RdpScancodeKind::Normal),
        ),
    ];
    let mut pressed = Vec::new();
    let mut failure = None;
    for &(name, code, kind, held) in &keys {
        if held {
            continue;
        }
        match session.try_send_input(RdpInputCommand::KeyScancode {
            scancode: code,
            kind,
            pressed: true,
        }) {
            Ok(()) => pressed.push((name, code, kind)),
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    for (name, code, kind) in pressed.into_iter().rev() {
        if let Err(error) = session.try_send_input(RdpInputCommand::KeyScancode {
            scancode: code,
            kind,
            pressed: false,
        }) {
            view.pressed_keys.insert(name.into(), (code, kind));
            if failure.is_none() {
                failure = Some(error);
            }
        }
    }
    if let Some(error) = failure {
        view.capturing = false;
        view.detail = Some(error.public_message().to_owned());
        cx.notify();
    }
}

/// 常用组合键通过菜单显式发送；Windows 桌面和锁屏无需修改引擎契约。
pub(super) fn shortcuts_button(
    view: &RdpSessionView,
    compact: bool,
    cx: &mut Context<RdpSessionView>,
) -> impl gpui_kit::IntoElement + use<> {
    let owner = cx.entity().clone();
    Button::new("rdp-special-keys")
        .small()
        .ghost()
        .accessibility_label(crate::locale::text("快捷键", "Shortcuts"))
        .when(compact, |button| {
            button.icon(gpui_kit::assets::IconName::Settings2)
        })
        .when(!compact, |button| {
            button.label(crate::locale::text("快捷键", "Shortcuts"))
        })
        .tooltip(crate::locale::text("快捷键", "Shortcuts"))
        .dropdown_caret(true)
        .disabled(!view.is_connected())
        .dropdown_menu(move |mut menu, _, _| {
            for (label, combo) in [
                ("Ctrl+Alt+Del", Some(RdpSpecialKeyCombo::CtrlAltDel)),
                ("Win", Some(RdpSpecialKeyCombo::WinKey)),
                ("Alt+Tab", Some(RdpSpecialKeyCombo::AltTab)),
                ("Win+D", None),
                ("Win+L", None),
                ("PrintScreen", Some(RdpSpecialKeyCombo::PrintScreen)),
            ] {
                let target = owner.clone();
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, app| {
                    target.update(app, |view, cx| {
                        if let Some(combo) = combo {
                            view.send_input(RdpInputCommand::SendSpecialCombo(combo), cx);
                        } else {
                            send_windows_shortcut(
                                view,
                                if label == "Win+D" { 0x20 } else { 0x26 },
                                cx,
                            );
                        }
                    });
                }));
            }
            menu
        })
}
