//! The multi-line paste function serves as a common entry point for all input events across various panels. This ensures that the platform’s paste functionality does not override user settings.
//!
//! @author kongweiguang

use std::rc::Rc;

use gpui_kit::{
    App, Context, Entity, EntityId, ParentElement as _, Styled as _, Window,
    component::{
        ActiveTheme as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
    },
    div,
};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_terminal::input::TerminalInputEvent;

use super::{
    RootView,
    pane_input::{PaneTerminalInputEvent, PaneTerminalInputHandler},
};
use crate::theme::ThemeTokens;

const PREVIEW_LINES: usize = 4;
const PREVIEW_LINE_CHARS: usize = 120;

/// The pop-up window shares the same text. Redrawing only copies the references, preventing the
/// large clipboard from being allocated repeatedly with the number of buttons. It is confirmed that
/// the target cannot be changed after reconnection or a new selection.
struct PendingPaste {
    event: PaneTerminalInputEvent,
    input_id: EntityId,
    broadcast_generation: u64,
    broadcast_session_ids: Option<Vec<UiSessionBinding>>,
    pending_broadcast_generation: Option<u64>,
}

/// Intercept at the point where all system clipboard entries converge. Normal input and single-line paste will continue to follow the original FIFO mechanism.
///
/// @author kongweiguang
pub(super) fn intercept(
    root: &mut RootView,
    input: &Entity<PaneTerminalInputHandler>,
    event: &PaneTerminalInputEvent,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    let TerminalInputEvent::Paste(text) = &event.event else {
        return false;
    };
    let enabled = root.settings_snapshot.as_ref().map_or_else(
        || kerminal_application::preferences::TerminalSettings::default().confirm_multiline_paste,
        |settings| settings.terminal.confirm_multiline_paste,
    );
    if !enabled || !text.contains(['\r', '\n']) {
        return false;
    }
    if !target_is_current(root, &event.binding, input.entity_id(), cx) {
        return true;
    }
    if window.has_active_dialog(cx) || window.has_active_prompt() {
        root.status = Some(crate::locale::text(
            "请先完成当前对话框，多行内容未粘贴。",
            "Finish the current dialog first; the multiline text was not pasted.",
        ));
        cx.notify();
        return true;
    }

    let (line_count, preview) = preview(text);
    let pending = Rc::new(PendingPaste {
        event: event.clone(),
        input_id: input.entity_id(),
        broadcast_generation: root.broadcast_generation,
        broadcast_session_ids: root.broadcast_session_ids.clone(),
        pending_broadcast_generation: root.pending_broadcast_generation,
    });
    let root = cx.entity().downgrade();
    window.open_dialog(cx, move |dialog, window, cx| {
        let theme = ThemeTokens::current(window, cx);
        let merge_root = root.clone();
        let confirm_root = root.clone();
        let enter_root = root.clone();
        let merge_pending = pending.clone();
        let confirm_pending = pending.clone();
        let enter_pending = pending.clone();
        dialog
            .centered()
            .close_button(false)
            .overlay_closable(false)
            .title(crate::locale::text(
                "确认多行粘贴",
                "Confirm multiline paste",
            ))
            .child(div().text_sm().child(crate::locale::text(
                format!("共 {line_count} 行，预览前 {PREVIEW_LINES} 行："),
                format!("{line_count} lines; first {PREVIEW_LINES} lines:"),
            )))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.materials.panel)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.foreground)
                    .children(preview.split('\n').map(|line| {
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(line.to_owned())
                    })),
            )
            .footer(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("multiline-paste-cancel")
                            .label(crate::locale::text("取消", "Cancel"))
                            .on_click(move |_, window, app| {
                                window.close_dialog(app);
                            }),
                    )
                    .child(
                        Button::new("multiline-paste-merge")
                            .label(crate::locale::text("合并为单行粘贴", "Paste as one line"))
                            .on_click(move |_, window, app| {
                                finish(&merge_root, &merge_pending, true, app);
                                window.close_dialog(app);
                            }),
                    )
                    .child(
                        Button::new("multiline-paste-confirm")
                            .primary()
                            .label(crate::locale::text("确认粘贴", "Paste"))
                            .on_click(move |_, window, app| {
                                finish(&confirm_root, &confirm_pending, false, app);
                                window.close_dialog(app);
                            }),
                    ),
            )
            .on_ok(move |_, window, app| {
                finish(&enter_root, &enter_pending, false, app);
                window.close_dialog(app);
                false
            })
            .on_cancel(move |_, window, app| {
                window.close_dialog(app);
                false
            })
    });
    true
}

/// Upon confirmation, recheck the complete binding, input entities, and broadcast generation. Do not apply the late decision to new sessions.
///
/// @author kongweiguang
fn finish(
    root: &gpui_kit::WeakEntity<RootView>,
    pending: &PendingPaste,
    merge: bool,
    app: &mut App,
) {
    let Some(root) = root.upgrade() else {
        return;
    };
    root.update(app, |root, cx| {
        if !target_is_current(root, &pending.event.binding, pending.input_id, cx)
            || root.broadcast_generation != pending.broadcast_generation
            || root.broadcast_session_ids != pending.broadcast_session_ids
            || root.pending_broadcast_generation != pending.pending_broadcast_generation
        {
            root.status = Some(crate::locale::text(
                "终端目标或广播状态已变化，内容未粘贴。",
                "The terminal target or broadcast state changed; nothing was pasted.",
            ));
            cx.notify();
            return;
        }
        let mut event = pending.event.clone();
        if merge && let TerminalInputEvent::Paste(text) = &mut event.event {
            *text = single_line(text);
        }
        root.handle_pane_input_event(&event, cx);
    });
}

/// It also requires that the original session, owner, generation, entity, and logical focus be consistent. It is not sufficient to compare only the names of devices or tags.
///
/// @author kongweiguang
fn target_is_current(
    root: &RootView,
    binding: &UiSessionBinding,
    input_id: EntityId,
    cx: &Context<RootView>,
) -> bool {
    let registered = root.pane_input_handlers.get(&binding.session_id);
    input_target_matches(
        binding,
        root.logical_focused_pane_binding(cx).as_ref(),
        registered.map(|registration| &registration.binding),
        registered.is_some_and(|registration| registration.entity.entity_id() == input_id),
    )
}

/// The paste operation is only valid for the complete identity at the time of initiation. Reconnects with the same SessionId will still result in a change of generation number.
///
/// @author kongweiguang
fn input_target_matches(
    expected: &UiSessionBinding,
    logical: Option<&UiSessionBinding>,
    registered: Option<&UiSessionBinding>,
    same_input_entity: bool,
) -> bool {
    logical == Some(expected) && registered == Some(expected) && same_input_entity
}

/// CRLF is only counted once for line breaking purposes. A line break followed by CRLF indicates an empty line. Previews are truncated at character boundaries, and no complete clipboard copies are created.
///
/// @author kongweiguang
fn preview(text: &str) -> (usize, String) {
    let mut chars = text.chars().peekable();
    let mut count = 1;
    let mut visible_chars = 0;
    let mut truncated = false;
    let mut shown = String::new();
    while let Some(character) = chars.next() {
        if character == '\r' || character == '\n' {
            if character == '\r' && chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            if count < PREVIEW_LINES {
                shown.push('\n');
            }
            count += 1;
            visible_chars = 0;
            truncated = false;
        } else if count <= PREVIEW_LINES {
            if visible_chars < PREVIEW_LINE_CHARS {
                shown.push(character);
                visible_chars += 1;
            } else if !truncated {
                shown.push('…');
                truncated = true;
            }
        }
    }
    (count, shown)
}

/// Uniformize the end characters of all platforms, keeping the semantics of any remaining text and empty lines at the end intact.
///
/// @author kongweiguang
fn single_line(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut merged = String::with_capacity(text.len());
    while let Some(character) = chars.next() {
        if character == '\r' || character == '\n' {
            if character == '\r' && chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            merged.push(' ');
        } else {
            merged.push(character);
        }
    }
    merged
}

#[cfg(test)]
#[path = "../../tests/unit/root_paste_confirm.rs"]
mod tests;
