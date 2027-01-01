//! Window-level cursor display; whether the terminal protocol allows flashing is still determined by Canvas.
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{Context, Window};

use super::RootView;

impl RootView {
    /// The clock only holds weak entities, and the task ownership is managed by Root. The process
    /// can be completed by destroying the window or performing cleanup. Blur and disabling only
    /// restore visibility; they do not cause the background window to be redrawn continuously. The
    /// focus returns to any visible pane, after which the phase is advanced.
    ///
    /// @author kongweiguang
    pub(super) fn start_cursor_blink_clock(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.cursor_blink_task.is_some() {
            return;
        }
        self.cursor_blink_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let keep_running = cx
                    .update(|window, app| {
                        this.update(app, |root, cx| {
                            if root.host_shutdown_requested {
                                return false;
                            }
                            let terminal_focused = root.focus_handle.is_focused(window)
                                || root.pane_input_handlers.values().any(|registration| {
                                    registration
                                        .entity
                                        .read(cx)
                                        .focus_handle()
                                        .is_focused(window)
                                });
                            let next_visible = if root.cursor_blink_enabled
                                && window.is_window_active()
                                && terminal_focused
                            {
                                !root.cursor_blink_phase_visible
                            } else {
                                true
                            };
                            if root.cursor_blink_phase_visible != next_visible {
                                root.cursor_blink_phase_visible = next_visible;
                                let blink_visible = !root.cursor_blink_enabled || next_visible;
                                if !root.notify_terminal_pane_views_blink(blink_visible, cx) {
                                    cx.notify();
                                }
                            }
                            true
                        })
                    })
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        }));
    }
}
