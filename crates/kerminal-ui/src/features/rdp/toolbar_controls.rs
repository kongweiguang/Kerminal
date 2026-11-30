//! 远端分辨率、视图缩放和系统快捷键菜单。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, Window,
    assets::IconName,
    base::Selectable as _,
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
    let menu_owner = owner.clone();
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
        .on_open_change(move |open, _, app| {
            menu_owner.update(app, |view, cx| view.fullscreen_menu_changed(0, *open, cx));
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
    let menu_owner = owner.clone();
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
        .on_open_change(move |open, _, app| {
            menu_owner.update(app, |view, cx| view.fullscreen_menu_changed(1, *open, cx));
        })
}

/// 按钮共用于普通工具栏和悬浮栏，捕获状态仍由会话实体唯一持有。
/// 快捷键锁定属于模式开关而非表单提交，用 ghost + selected/toggled 表达开启态并保留可读无障碍状态。
///
/// @author kongweiguang
pub(super) fn capture_button(
    view: &RdpSessionView,
    compact: bool,
    cx: &mut Context<RdpSessionView>,
) -> Button {
    Button::new("rdp-capture")
        .small()
        .ghost()
        .selected(view.capturing)
        .toggled(view.capturing)
        .accessibility_label(crate::locale::text("锁定快捷键", "Lock shortcuts"))
        .when(compact, |button| button.icon(IconName::Keyboard))
        .when(!compact, |button| button.label(crate::locale::text("锁定快捷键", "Lock shortcuts")))
        .tooltip(crate::locale::text(
            "开启后将 Ctrl+W / Ctrl+Tab 等快捷键发给远端桌面；按 Ctrl+Alt+Shift 退出",
            "Send host shortcuts (Ctrl+W, Ctrl+Tab, etc.) to remote desktop; press Ctrl+Alt+Shift to release",
        ))
        .disabled(!view.is_connected())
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
        }))
}

/// 窗口操作只改变展示位置；会话及其生命周期始终由原内容宿主持有。
pub(super) fn detach_button(view: &RdpSessionView, cx: &mut Context<RdpSessionView>) -> Button {
    let detached = view.detached;
    let label = if detached {
        crate::locale::text("嵌回标签页", "Re-attach tab")
    } else {
        crate::locale::text("拆出窗口", "Detach window")
    };
    let tooltip = if detached {
        crate::locale::text("嵌回主窗口标签页", "Re-attach to main tab")
    } else {
        crate::locale::text("拆出到独立窗口", "Detach to standalone window")
    };
    Button::new(if detached {
        "rdp-reattach"
    } else {
        "rdp-detach"
    })
    .small()
    .ghost()
    .icon(IconName::ExternalLink)
    .accessibility_label(label)
    .tooltip(tooltip)
    .disabled(!detached && !view.is_connected())
    .on_click(cx.listener(|view, _, window, cx| view.request_detached(window, cx)))
}

/// 隐藏状态进入工作区快照；恢复按钮复用同一写入通知和实体。
pub(super) fn toolbar_visibility_button(hidden: bool, cx: &mut Context<RdpSessionView>) -> Button {
    let label = if hidden {
        crate::locale::text("展开工具栏", "Show toolbar")
    } else {
        crate::locale::text("隐藏工具栏", "Hide toolbar")
    };
    Button::new(if hidden {
        "rdp-show-toolbar"
    } else {
        "rdp-hide-toolbar"
    })
    .small()
    .ghost()
    .icon(if hidden {
        IconName::ChevronDown
    } else {
        IconName::ChevronUp
    })
    .accessibility_label(label.clone())
    .tooltip(label)
    .on_click(cx.listener(move |view, _, window, cx| {
        view.saved.toolbar_hidden = !hidden;
        view.hidden_toolbar_hovered = false;
        view.state_changed(window, cx);
        cx.notify();
    }))
}

/// 同一动作用于进入和退出；文案与提示明确其快捷键及当前方向。
pub(super) fn fullscreen_button(
    view: &RdpSessionView,
    compact: bool,
    cx: &mut Context<RdpSessionView>,
) -> Button {
    let exit = view.fullscreen.active;
    let label = if exit {
        crate::locale::text("退出全屏", "Exit fullscreen")
    } else {
        crate::locale::text("全屏", "Fullscreen")
    };
    let tooltip = if exit {
        crate::locale::text(
            "退出全屏 (Ctrl+Alt+Enter)",
            "Exit fullscreen (Ctrl+Alt+Enter)",
        )
    } else {
        crate::locale::text("全屏 (Ctrl+Alt+Enter)", "Fullscreen (Ctrl+Alt+Enter)")
    };
    Button::new(if exit {
        "rdp-exit-fullscreen"
    } else {
        "rdp-fullscreen"
    })
    .small()
    .ghost()
    .icon(if exit {
        IconName::Minimize
    } else {
        IconName::Maximize
    })
    .accessibility_label(label.clone())
    .when(!compact, |button| button.label(label))
    .tooltip(tooltip)
    .disabled(!exit && !view.is_connected())
    .on_click(cx.listener(|view, _, window, cx| view.request_fullscreen(window, cx)))
}
