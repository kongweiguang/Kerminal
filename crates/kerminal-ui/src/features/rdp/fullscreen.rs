//! RDP exclusive-fullscreen intents and the floating top bar that takes no canvas height.
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, IntoElement, Keystroke, MouseButton, Window,
    assets::IconName,
    base::TestSupportExt as _,
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        spinner::Spinner,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, rems,
};

use kerminal_application::connections::rdp_session::RdpSessionPhase;

use super::{
    toolbar::status_summary,
    toolbar_controls::{
        capture_button, detach_button, display_button, fullscreen_button, shortcuts_button,
    },
    view::{RdpSessionView, RdpViewPhase},
};
use crate::plugins::content::ContentInstanceIdentity;

/// Actions carry the content generation for the host to verify the source; a late old view cannot switch a new tab.
#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.rdp.toggleFullscreen", no_json, no_register)]
pub(crate) struct ToggleRdpFullscreen {
    pub(crate) identity: ContentInstanceIdentity,
}

/// The floating bar only holds transient interaction state for this fullscreen session and never enters persisted settings.
#[derive(Default)]
pub(super) struct FullscreenHud {
    pub(super) active: bool,
    pub(super) initial_reveal: bool,
    pub(super) generation: u64,
    hovered: bool,
    pinned: bool,
    open_menus: u8,
    motion_allowed: bool,
}

impl FullscreenHud {
    /// Every entry starts expanded transiently; stale timers must not affect the next entry.
    pub(super) fn set_active(&mut self, active: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.active = active;
        self.initial_reveal = active;
        self.hovered = false;
        self.pinned = false;
        self.open_menus = 0;
        self.motion_allowed = false;
    }

    /// Mouse, pin, and menu each hold their own expansion claim; the bar collapses only after all of them release.
    fn revealed(&self) -> bool {
        self.active && (self.initial_reveal || self.hovered || self.pinned || self.open_menus != 0)
    }
}

/// Captured and non-captured modes share the strict combination, so extra modifiers are never misread as a fullscreen intent.
pub(super) fn is_fullscreen_shortcut(key: &Keystroke) -> bool {
    let modifiers = key.modifiers;
    modifiers.control
        && modifiers.alt
        && !modifiers.shift
        && !modifiers.platform
        && !modifiers.function
        && (key.key.eq_ignore_ascii_case("enter") || key.key.eq_ignore_ascii_case("return"))
}

impl RdpSessionView {
    /// The toolbar and canvas only submit intents for the original content instance; the host then validates the active tab and instance generation.
    pub(super) fn request_fullscreen(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(identity) = &self.content_identity {
            window.dispatch_action(
                Box::new(ToggleRdpFullscreen {
                    identity: identity.clone(),
                }),
                cx,
            );
        }
    }

    /// Fullscreen only changes the in-window projection; timers use generations to reject stale callbacks after exit or re-entry.
    pub(crate) fn set_fullscreen(&mut self, fullscreen: bool, cx: &mut Context<Self>) {
        if self.fullscreen.active == fullscreen {
            return;
        }
        self.fullscreen.set_active(fullscreen);
        if fullscreen {
            // Read the system preference only when the display target changes, so remote frame refreshes never repeatedly hit the platform API.
            self.fullscreen.motion_allowed = crate::ui_motion::motion_allowed(cx.reduce_motion());
            let generation = self.fullscreen.generation;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(2500))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view.fullscreen.generation == generation && view.fullscreen.active {
                        view.fullscreen.initial_reveal = false;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Reconnecting keeps the picture and the exit entry; on disconnect, failure, or closing the window shell must be restored.
    pub(crate) fn fullscreen_available(&self) -> bool {
        !self.is_closing()
            && matches!(
                self.phase,
                RdpViewPhase::Session(RdpSessionPhase::Connected | RdpSessionPhase::Reconnecting)
            )
    }

    /// Keep the trigger alive while the menu is open, so moving the mouse into the menu never unmounts the whole Popover.
    pub(super) fn fullscreen_menu_changed(&mut self, menu: u8, open: bool, cx: &mut Context<Self>) {
        if !self.fullscreen.active {
            return;
        }
        let bit = 1 << menu;
        if open {
            self.fullscreen.open_menus |= bit;
        } else {
            self.fullscreen.open_menus &= !bit;
        }
        cx.notify();
    }
}

/// The absolutely positioned hit area only covers the top center; the remote canvas never reflows because of toolbar expansion.
pub(super) fn render(
    view: &RdpSessionView,
    window: &mut Window,
    cx: &mut Context<RdpSessionView>,
) -> AnyElement {
    let revealed = view.fullscreen.revealed();
    let width = view
        .canvas_bounds
        .map_or(window.viewport_size().width, |bounds| bounds.size.width);
    let compact = width < window.rem_size() * 44.0;
    let show_resolution = width >= window.rem_size() * 31.0;
    let mut hud = div()
        .id("rdp-fullscreen-hud")
        .test_support()
        .flex()
        .items_center()
        .justify_center()
        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
            if view.fullscreen.hovered != *hovered {
                if *hovered && !view.fullscreen.revealed() {
                    view.fullscreen.motion_allowed =
                        crate::ui_motion::motion_allowed(cx.reduce_motion());
                }
                view.fullscreen.hovered = *hovered;
                cx.notify();
            }
        }))
        .on_mouse_move(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .on_scroll(cx.listener(|_, _, _, cx| cx.stop_propagation()));
    for button in MouseButton::all() {
        hud = hud
            .on_mouse_down(button, cx.listener(|_, _, _, cx| cx.stop_propagation()))
            .on_mouse_up(button, cx.listener(|_, _, _, cx| cx.stop_propagation()));
    }
    if revealed {
        let resolution = view.metadata.resolution;
        let summary = status_summary(view);
        let mut info = div()
            .id("rdp-fullscreen-status")
            .tooltip(move |window, cx| Tooltip::new(summary.clone()).build(window, cx))
            .flex()
            .items_center()
            .gap_2()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .size_2()
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(if view.is_connected() {
                        cx.theme().success
                    } else {
                        cx.theme().muted_foreground
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .max_w(rems(12.0))
                    .truncate()
                    .child(view.host_name.clone()),
            );
        if show_resolution && resolution.0 > 0 && resolution.1 > 0 {
            info = info.child(
                div()
                    .flex_shrink_0()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{} × {}", resolution.0, resolution.1)),
            );
        }
        if view.phase == RdpViewPhase::Session(RdpSessionPhase::Reconnecting) {
            info = info.child(Spinner::new().small());
        }
        let pin_label = if view.fullscreen.pinned {
            crate::locale::text("取消固定", "Unpin")
        } else {
            crate::locale::text("固定", "Pin")
        };
        let bar = div()
            .id("rdp-fullscreen-bar")
            .test_support()
            .h(rems(2.25))
            .max_w_full()
            .flex()
            .items_center()
            .when(compact, |bar| bar.gap_1().px_2())
            .when(!compact, |bar| bar.gap_2().px_3())
            .rounded_b_lg()
            .border_1()
            .border_t_0()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .text_color(cx.theme().foreground)
            .shadow_md()
            .child(info)
            .child(display_button(view, cx))
            .child(shortcuts_button(view, compact, cx))
            .child(capture_button(view, compact, cx))
            .child(
                Button::new("rdp-fullscreen-pin")
                    .small()
                    .ghost()
                    .icon(if view.fullscreen.pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .accessibility_label(pin_label.clone())
                    .tooltip(pin_label)
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.fullscreen.pinned = !view.fullscreen.pinned;
                        cx.notify();
                    })),
            )
            .child(detach_button(view, cx))
            .child(fullscreen_button(view, compact, cx));
        hud = hud.max_w_full();
        if view.fullscreen.motion_allowed && !cx.reduce_motion() {
            // The animation only affects opacity; canvas size and mouse hit-testing always use the final geometry.
            hud = hud.child(bar.with_animation(
                "rdp-fullscreen-reveal",
                Animation::new(crate::theme::UI_TRANSITION_DURATION),
                |bar, progress| bar.opacity(progress),
            ));
        } else {
            hud = hud.child(bar);
        }
    } else {
        hud = hud.w(rems(26.0)).max_w_full().h(px(12.0)).child(
            div()
                .w(rems(8.0))
                .h(px(4.0))
                .rounded_full()
                .bg(cx.theme().muted_foreground.opacity(0.45)),
        );
    }
    div()
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .flex()
        .justify_center()
        .child(hud)
        .into_any_element()
}
