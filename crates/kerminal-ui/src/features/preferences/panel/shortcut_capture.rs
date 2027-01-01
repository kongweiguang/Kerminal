//! Shortcut recording exclusive to the current settings window; the persisted draft is not modified before confirmation.
//!
//! @author kongweiguang

use gpui_kit::{Context, FocusHandle, InputPreference, Keystroke, Subscription, Window};

use crate::features::preferences::validation::{
    ShortcutProblem, is_focus_navigation_stroke, shortcut_sequence_problem, shortcut_stroke_problem,
};
use crate::keybindings::KeybindingAction;

use super::{PreferencesPanel, ShortcutBindingField, ShortcutBindingUpdate};

/// A dedicated focus identity bounds the window, the recording generation, and the interceptor lifetime at once.
///
/// @author kongweiguang
pub(in crate::features::preferences) struct ShortcutCapture {
    pub(in crate::features::preferences) action: String,
    pub(in crate::features::preferences) field: ShortcutBindingField,
    pub(in crate::features::preferences) focus: FocusHandle,
    pub(in crate::features::preferences) strokes: Vec<String>,
    pub(in crate::features::preferences) recording: bool,
    pub(in crate::features::preferences) error: Option<String>,
    return_focus: Option<FocusHandle>,
}

impl PreferencesPanel {
    /// The interceptor only accepts the current window and this recording's focus identity, avoiding swallowing events of other windows or stale sessions.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn start_shortcut_capture(
        &mut self,
        action: String,
        field: ShortcutBindingField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked()
            || KeybindingAction::from_id(&action).is_none()
            || !self.settings.as_ref().is_some_and(|settings| {
                settings
                    .value()
                    .keybindings
                    .iter()
                    .any(|binding| binding.action == action && binding.editable)
            })
        {
            return;
        }

        self.cancel_shortcut_capture(cx);
        let return_focus = window.focused(cx);
        let focus = cx.focus_handle().tab_stop(true);
        let capture_focus = focus.clone();
        let focus_for_interceptor = focus.clone();
        let owner = cx.weak_entity();
        let target_window = window.window_handle();
        self.shortcut_capture = Some(ShortcutCapture {
            action,
            field,
            focus,
            strokes: Vec::new(),
            recording: true,
            error: None,
            return_focus,
        });
        let interceptor = cx.intercept_keystrokes(move |event, window, app| {
            if window.window_handle() != target_window
                || !focus_for_interceptor.contains_focused(window, app)
                || event.input_preference == InputPreference::CharacterInput
                || event.keystroke.is_ime_in_progress()
            {
                return;
            }
            let Some(panel) = owner.upgrade() else {
                return;
            };
            let active = panel
                .read(app)
                .shortcut_capture
                .as_ref()
                .is_some_and(|capture| capture.focus == focus_for_interceptor);
            if !active {
                return;
            }
            // Tab/Shift+Tab are always handed to the focus system; even during recording they must neither be stored as bindings nor swallow keyboard navigation.
            if is_focus_navigation_stroke(&event.keystroke) {
                return;
            }
            let focused = focus_for_interceptor.is_focused(window);
            let key = event.keystroke.key.to_ascii_lowercase();
            if !focused
                && !event.keystroke.modifiers.modified()
                && matches!(key.as_str(), "enter" | "space")
            {
                return;
            }
            let consumed = if focused || (key == "escape" && !event.keystroke.modifiers.modified())
            {
                panel.update(app, |panel, cx| {
                    panel.capture_shortcut_keystroke(&event.keystroke, window, cx)
                })
            } else {
                true
            };
            if consumed {
                window.prevent_default();
                app.stop_propagation();
            }
        });
        let focus_for_blur = capture_focus.clone();
        let owner_for_blur = cx.weak_entity();
        let focus_subscription = window.on_focus_out(&capture_focus, cx, move |_, window, app| {
            // Keep recording when Tab moves into the capture control's own add/confirm/cancel buttons; only a focus truly leaving the control cancels.
            if focus_for_blur.contains_focused(window, app) {
                return;
            }
            if let Some(panel) = owner_for_blur.upgrade() {
                let active = panel
                    .read(app)
                    .shortcut_capture
                    .as_ref()
                    .is_some_and(|capture| capture.focus == focus_for_blur);
                if active {
                    panel.update(app, |panel, cx| panel.cancel_shortcut_capture(cx));
                }
            }
        });
        self.shortcut_capture_subscription =
            Some(Subscription::join(interceptor, focus_subscription));
        // A FocusHandle can hold focus before being mounted; synchronous focusing avoids missing the first keypress ahead of the platform's next frame.
        capture_focus.focus(window, cx);
        cx.notify();
    }

    /// Cancelling only discards the uncommitted recorded value; the original setting and associated inputs remain unchanged.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn cancel_shortcut_capture(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let had_capture = self.shortcut_capture.take().is_some();
        let had_subscription = self.shortcut_capture_subscription.take().is_some();
        if had_capture || had_subscription {
            cx.notify();
        }
    }

    /// When continuing a recording that already has a prefix, re-focus the dedicated control so mouse clicks on buttons do not change event ownership.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn add_shortcut_stroke(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(capture) = self.shortcut_capture.as_mut() else {
            return;
        };
        capture.recording = true;
        capture.error = None;
        capture.focus.focus(window, cx);
        cx.notify();
    }

    /// Capture-phase consumes the combination keys; in preview phase only Enter confirms and Escape cancels, while Tab/Shift+Tab always keep focus navigation.
    ///
    /// @author kongweiguang
    fn capture_shortcut_keystroke(
        &mut self,
        stroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = stroke.key.to_ascii_lowercase();
        if key == "escape" && !stroke.modifiers.modified() {
            self.finish_shortcut_capture(window, cx);
            return true;
        }
        // Recording and preview share the same navigation rule; after early exit GPUI continues moving focus, and focus leaving cancels the recording.
        if is_focus_navigation_stroke(stroke) {
            return false;
        }
        let Some(capture) = self.shortcut_capture.as_mut() else {
            return false;
        };
        if !capture.recording {
            if key == "enter" && !stroke.modifiers.modified() {
                self.confirm_shortcut_capture(window, cx);
            }
            return true;
        }
        match shortcut_stroke_problem(stroke, capture.field.platform()) {
            // Pure modifier keys are only the first half of a combination input; keep recording and wait for the real executable main key.
            Some(ShortcutProblem::ModifierOnly) => return true,
            None => {}
            Some(problem) => {
                capture.error = Some(problem.message());
                cx.notify();
                return true;
            }
        }
        capture.strokes.push(stroke.unparse(cx.platform_info().os));
        capture.recording = false;
        capture.error = None;
        cx.notify();
        true
    }

    /// Only preview and commit candidates that pass target-platform compilation and conflict checks; failures keep the recording draft.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn confirm_shortcut_capture(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(capture) = self.shortcut_capture.as_ref() else {
            return;
        };
        if capture.recording || capture.strokes.is_empty() {
            return;
        }
        let action = capture.action.clone();
        let field = capture.field;
        let value = capture.strokes.join(" ");
        if let Err(message) =
            self.commit_shortcut_binding(&action, field, ShortcutBindingUpdate::Set(value), cx)
        {
            if let Some(capture) = self.shortcut_capture.as_mut() {
                capture.error = Some(message);
            }
            cx.notify();
            return;
        }
        self.finish_shortcut_capture(window, cx);
    }

    /// After exiting recording, wait for the buttons to remount; if a leave confirmation appears in between, focus is owned by the confirmation layer.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn finish_shortcut_capture(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let return_focus = self
            .shortcut_capture
            .as_ref()
            .and_then(|capture| capture.return_focus.clone());
        self.cancel_shortcut_capture(cx);
        if let Some(return_focus) = return_focus {
            let panel = cx.weak_entity();
            window.on_next_frame(move |window, cx| {
                if panel
                    .upgrade()
                    .is_some_and(|panel| !panel.read(cx).has_leave_confirmation())
                {
                    return_focus.focus(window, cx);
                }
            });
        }
    }
}

/// Recording entry and save validation share the same rule; this is only a message projection, avoiding drift between two judgment sites.
///
/// @author kongweiguang
pub(super) fn shortcut_sequence_issue(
    value: &str,
    platform: crate::keybindings::KeybindingPlatform,
) -> Option<String> {
    shortcut_sequence_problem(value, platform).map(ShortcutProblem::message)
}

#[cfg(test)]
#[path = "../../../../tests/unit/shortcut_capture.rs"]
mod tests;
