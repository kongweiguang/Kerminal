//! 瓦片绘制、画布命中和远程输入边界。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Bounds, Context, Corners, ElementInputHandler, ExternalPaths, IntoElement,
    KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, NavigationDirection, Pixels, Point, ScrollDelta, ScrollEvent, canvas,
    component::ActiveTheme as _, div, point, prelude::*, px, size,
};
use kerminal_application::connections::rdp_session::{
    RdpInputCommand, RdpMouseButton, RdpScancodeKind,
};

use super::{
    content::RdpScaleMode,
    input::{
        RdpEncodedInput, RdpKeyboardEncoder, RdpMouseButton as EncodedMouseButton,
        RdpViewportGeometry,
    },
    pointer::{flush_pointer, move_pointer},
    view::RdpSessionView,
};

#[path = "canvas_input.rs"]
mod canvas_input;
#[path = "drag.rs"]
mod drag;

/// 所有输入经同一个映射边界发送，保证扩展扫描码与鼠标侧键不会丢失。
pub(super) fn command(input: RdpEncodedInput) -> RdpInputCommand {
    match input {
        RdpEncodedInput::MouseMove { x, y } => RdpInputCommand::MouseMove { x, y },
        RdpEncodedInput::MouseButton {
            button,
            pressed,
            x,
            y,
        } => RdpInputCommand::MouseButton {
            button: match button {
                EncodedMouseButton::Left => RdpMouseButton::Left,
                EncodedMouseButton::Right => RdpMouseButton::Right,
                EncodedMouseButton::Middle => RdpMouseButton::Middle,
                EncodedMouseButton::Back => RdpMouseButton::Back,
                EncodedMouseButton::Forward => RdpMouseButton::Forward,
            },
            pressed,
            x,
            y,
        },
        RdpEncodedInput::MouseWheel {
            horizontal,
            delta_units,
            x,
            y,
        } => RdpInputCommand::MouseWheel {
            horizontal,
            delta_units,
            x,
            y,
        },
        RdpEncodedInput::KeyScancode {
            scancode,
            extended,
            pressed,
        } => RdpInputCommand::KeyScancode {
            scancode,
            kind: if extended {
                RdpScancodeKind::Extended
            } else {
                RdpScancodeKind::Normal
            },
            pressed,
        },
        RdpEncodedInput::UnicodeChar { ch, pressed } => {
            RdpInputCommand::UnicodeChar { ch, pressed }
        }
        RdpEncodedInput::ReleaseAllModifiers => RdpInputCommand::ReleaseAllModifiers,
    }
}

/// 命中和绘制使用同一画布几何及原生滚动偏移，确保平移后点击仍准确。
fn map_pointer(view: &RdpSessionView, position: Point<Pixels>) -> Option<(u16, u16)> {
    let bounds = view.canvas_bounds?;
    let geometry = RdpViewportGeometry::new(
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
        view.metadata.resolution.0,
        view.metadata.resolution.1,
        view.saved.scale_mode == RdpScaleMode::Fit,
    );
    let geometry = if view.saved.scale_mode == RdpScaleMode::Native {
        geometry.with_native_scroll(view.native_scroll)
    } else {
        geometry
    };
    geometry.map_pointer(
        f32::from(position.x - bounds.origin.x),
        f32::from(position.y - bounds.origin.y),
    )
}

/// 平台导航键与左右中键各自映射到远端按钮，不把未知侧键误当成左键。
pub(super) fn button(button: MouseButton) -> EncodedMouseButton {
    match button {
        MouseButton::Left => EncodedMouseButton::Left,
        MouseButton::Right => EncodedMouseButton::Right,
        MouseButton::Middle => EncodedMouseButton::Middle,
        MouseButton::Navigate(NavigationDirection::Back) => EncodedMouseButton::Back,
        MouseButton::Navigate(NavigationDirection::Forward) => EncodedMouseButton::Forward,
    }
}

/// 松开落在画布或黑边之外时仍用最后有效坐标释放对应远端按键。
fn release_mouse(
    view: &mut RdpSessionView,
    event: &MouseUpEvent,
    cx: &mut Context<RdpSessionView>,
) {
    if !view.pressed_mouse.remove(&event.button) {
        return;
    }
    if let Some((x, y)) = map_pointer(view, event.position).or(view.last_pointer) {
        flush_pointer(view, Some((x, y)), cx);
        view.send_input(
            command(RdpEncodedInput::MouseButton {
                button: button(event.button),
                pressed: false,
                x,
                y,
            }),
            cx,
        );
        cx.stop_propagation();
    }
}

/// 画布在 prepaint 测量并在 paint 上传纹理；本地全屏组合键先于远端输入处理。
pub(super) fn render(view: &mut RdpSessionView, cx: &mut Context<RdpSessionView>) -> AnyElement {
    let images = view
        .tiles
        .iter()
        .map(|(key, image)| (*key, image.clone()))
        .collect::<Vec<_>>();
    let resolution = view.metadata.resolution;
    let tile_size = view.tile_size;
    let fit = view.saved.scale_mode == RdpScaleMode::Fit;
    let scroll = view.native_scroll;
    let connected = view.is_connected();
    let focus = view.focus.clone();
    let entity = cx.entity().clone();
    let measure_entity = entity.downgrade();
    let draw_entity = entity.clone();
    let drawing = canvas(
        move |bounds, window, app| {
            let scale_factor = window.scale_factor();
            let window_handle = window.window_handle();
            if let Some(entity) = measure_entity.upgrade() {
                let view = entity.read(app);
                // 跨窗口迁移期间，仅当前归属窗口可更新画布尺寸，避免新旧窗口互相触发重绘震荡。
                if view.owner_window == window_handle
                    && (view.canvas_bounds != Some(bounds) || view.scale_factor != scale_factor)
                {
                    app.defer(move |app| {
                        entity.update(app, |view, cx| {
                            if view.owner_window == window_handle {
                                view.canvas_resized(bounds, scale_factor, cx);
                            }
                        })
                    });
                }
            }
        },
        move |bounds, (), window, app| {
            if connected {
                window.handle_input(&focus, ElementInputHandler::new(bounds, draw_entity), app);
            }
            let geometry = RdpViewportGeometry::new(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                resolution.0,
                resolution.1,
                fit,
            );
            let geometry = if fit {
                geometry
            } else {
                geometry.with_native_scroll(scroll)
            };
            let (x, y, width, height) = geometry.image_bounds();
            if resolution.0 == 0 || resolution.1 == 0 || tile_size == 0 {
                return;
            }
            let sx = width / f32::from(resolution.0);
            let sy = height / f32::from(resolution.1);
            for ((col, row), image) in images {
                let image_size = image.size(0);
                let tile_bounds = Bounds::new(
                    point(
                        bounds.origin.x + px(x + f32::from(col) * f32::from(tile_size) * sx),
                        bounds.origin.y + px(y + f32::from(row) * f32::from(tile_size) * sy),
                    ),
                    size(
                        px(image_size.width.0 as f32 * sx),
                        px(image_size.height.0 as f32 * sy),
                    ),
                );
                let _ =
                    window.paint_image(bounds, tile_bounds, Corners::default(), image, 0, false);
            }
        },
    )
    .absolute()
    .inset_0();
    let accent = cx.theme().ring;
    let mut area = div()
        .id("rdp-canvas")
        .debug_selector(|| "rdp-canvas".into())
        .relative()
        .flex_1()
        .min_h_0()
        .bg(cx.theme().muted)
        .overflow_hidden()
        .track_focus(&view.focus)
        .when(
            connected && !view.fullscreen.active && !view.saved.toolbar_hidden,
            |area| {
                area.border_2()
                    .border_color(cx.theme().muted)
                    .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(accent))
                    .on_drop::<ExternalPaths>(cx.listener(drag::drop_files))
            },
        )
        .when(
            connected && (view.fullscreen.active || view.saved.toolbar_hidden),
            |area| area.on_drop::<ExternalPaths>(cx.listener(drag::drop_files)),
        )
        .when(view.capturing, |area| {
            area.key_context("KerminalRdpCaptured")
        })
        .child(drawing)
        .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, cx| {
            if !view.is_connected() {
                return;
            }
            if let Some(position) = map_pointer(view, event.position) {
                move_pointer(view, position, cx);
            }
        }))
        .on_scroll(cx.listener(|view, event: &ScrollEvent, _, cx| {
            if !view.is_connected() {
                return;
            }
            if view.saved.scale_mode == RdpScaleMode::Native
                && event.modifiers.alt
                && let Some(bounds) = view.canvas_bounds
                && (f32::from(view.metadata.resolution.0) > f32::from(bounds.size.width)
                    || f32::from(view.metadata.resolution.1) > f32::from(bounds.size.height))
            {
                let position = map_pointer(view, event.position);
                flush_pointer(view, position, cx);
                let (mut dx, mut dy) = match event.delta {
                    ScrollDelta::Lines(delta) => (delta.x * 40.0, delta.y * 40.0),
                    ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
                };
                if event.modifiers.shift && dx == 0.0 {
                    dx = dy;
                    dy = 0.0;
                }
                let old = view.native_scroll;
                let next = RdpViewportGeometry::clamp_native_scroll(
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                    view.metadata.resolution.0,
                    view.metadata.resolution.1,
                    (old.0 - dx, old.1 - dy),
                );
                if next != old {
                    view.native_scroll = next;
                    cx.notify();
                }
                cx.stop_propagation();
                return;
            }
            if let Some((x, y)) = map_pointer(view, event.position) {
                flush_pointer(view, Some((x, y)), cx);
                let (horizontal, vertical) = match event.delta {
                    ScrollDelta::Lines(delta) => (delta.x * 120., delta.y * 120.),
                    ScrollDelta::Pixels(delta) => {
                        (f32::from(delta.x) * 8., f32::from(delta.y) * 8.)
                    }
                };
                for (horizontal, delta) in [(true, horizontal), (false, vertical)] {
                    let delta_units = delta.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                    if delta_units != 0 {
                        view.send_input(
                            command(RdpEncodedInput::MouseWheel {
                                horizontal,
                                delta_units,
                                x,
                                y,
                            }),
                            cx,
                        );
                    }
                }
                cx.stop_propagation();
            }
        }))
        .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
            if !view.focus.is_focused(window) {
                return;
            }
            if super::fullscreen::is_fullscreen_shortcut(&event.keystroke)
                && (view.is_connected() || (view.fullscreen.active && view.fullscreen_available()))
            {
                // Ctrl/Alt 可能先于 Enter 已送出，先按原编码器释放，避免远端卡住修饰键。
                if !event.is_held {
                    for encoded in view.keyboard.release_all_modifiers() {
                        view.send_input(command(encoded), cx);
                    }
                    view.request_fullscreen(window, cx);
                }
                cx.stop_propagation();
                window.prevent_default();
                return;
            }
            if !view.is_connected() {
                return;
            }
            if view.capturing && RdpKeyboardEncoder::is_release_capture_shortcut(&event.keystroke) {
                // 先释放此前已发往远端的 Ctrl/Alt/Shift，避免解除捕获后远端修饰键卡死。
                for encoded in view.keyboard.release_all_modifiers() {
                    view.send_input(command(encoded), cx);
                }
                if let Err(error) = view.release_capture() {
                    view.detail = Some(error.public_message().to_owned());
                }
                view.state_changed(window, cx);
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if event.keystroke.modifiers.control
                && event.keystroke.key == "v"
                && !event.prefer_character_input
            {
                view.sync_clipboard_for_paste(cx);
            }
            view.skip_text = None;
            if !event.prefer_character_input
                && let Some(encoded) = view.keyboard.encode_key(&event.keystroke, true)
            {
                if let RdpEncodedInput::KeyScancode {
                    scancode, extended, ..
                } = encoded
                {
                    view.pressed_keys.insert(
                        event.keystroke.key.clone(),
                        (
                            scancode,
                            if extended {
                                RdpScancodeKind::Extended
                            } else {
                                RdpScancodeKind::Normal
                            },
                        ),
                    );
                }
                if let Some(text) = &event.keystroke.key_char {
                    view.skip_text = Some((
                        zeroize::Zeroizing::new(text.clone()),
                        std::time::Instant::now(),
                    ));
                }
                view.send_input(command(encoded), cx);
                cx.stop_propagation();
            }
            // 平台优先字符输入或无扫描码的按键继续传播，才能产生 IME/Unicode 提交。
        }))
        .on_key_up(cx.listener(|view, event: &KeyUpEvent, window, cx| {
            if view.is_connected()
                && view.focus.is_focused(window)
                && let Some((scancode, kind)) = view.pressed_keys.remove(&event.keystroke.key)
            {
                view.send_input(
                    RdpInputCommand::KeyScancode {
                        scancode,
                        kind,
                        pressed: false,
                    },
                    cx,
                );
                cx.stop_propagation();
            }
        }))
        .on_modifiers_changed(
            cx.listener(|view, event: &ModifiersChangedEvent, window, cx| {
                if !view.is_connected() || !view.focus.is_focused(window) {
                    return;
                }
                let modifiers = event.modifiers;
                if view.capturing
                    && modifiers.control
                    && modifiers.alt
                    && modifiers.shift
                    && !modifiers.platform
                    && !modifiers.function
                {
                    // 解除捕获前先释放已发往远端的修饰键，避免远端桌面修饰键卡死。
                    for encoded in view.keyboard.release_all_modifiers() {
                        view.send_input(command(encoded), cx);
                    }
                    if let Err(error) = view.release_capture() {
                        view.detail = Some(error.public_message().to_owned());
                    }
                    view.state_changed(window, cx);
                    cx.notify();
                    return;
                }
                for encoded in view.keyboard.encode_modifiers_changed(modifiers) {
                    view.send_input(command(encoded), cx);
                }
                if event.capslock.on != view.caps_lock {
                    view.caps_lock = event.capslock.on;
                    // 使用 RDP 协议幂等 SyncLockKeys 对齐锁键绝对态，避免与 KeyDown("capslock") 叠加导致双重翻转。
                    view.send_input(
                        RdpInputCommand::SyncLockKeys {
                            caps_lock: event.capslock.on,
                            num_lock: false,
                            scroll_lock: false,
                        },
                        cx,
                    );
                }
            }),
        );
    for mouse_button in MouseButton::all() {
        area = area
            .on_mouse_down(
                mouse_button,
                cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    window.focus(&view.focus, cx);
                    view.sync_clipboard(cx);
                    if !view.is_connected() {
                        return;
                    }
                    if let Some((x, y)) = map_pointer(view, event.position) {
                        flush_pointer(view, Some((x, y)), cx);
                        view.pressed_mouse.insert(event.button);
                        view.send_input(
                            command(RdpEncodedInput::MouseButton {
                                button: button(event.button),
                                pressed: true,
                                x,
                                y,
                            }),
                            cx,
                        );
                        cx.stop_propagation();
                    }
                }),
            )
            .on_mouse_up(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| release_mouse(view, event, cx)),
            )
            .on_mouse_up_out(
                mouse_button,
                cx.listener(|view, event: &MouseUpEvent, _, cx| release_mouse(view, event, cx)),
            );
    }
    if let Some(notice) = view.clipboard_message() {
        area = area.child(
            div()
                .absolute()
                .bottom_2()
                .right_2()
                .max_w_full()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().popover)
                .text_color(cx.theme().foreground)
                .text_sm()
                .child(notice),
        );
    }
    if let Some(overlay) = super::toolbar::overlay(view, cx) {
        area = area.child(overlay);
    }
    area.into_any_element()
}
