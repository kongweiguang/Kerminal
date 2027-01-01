//! The full workbench modal host and unique mount strategy of the command segment editor.
//!
//! @author kongweiguang

use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::{
    AnyElement, ClickEvent, Context, Entity, IntoElement, StatefulInteractiveElement as _, Window,
    div, prelude::*, px,
};

use crate::features::commands::{CommandsView, SnippetTerminalFillCompleted};
use crate::theme::ThemeTokens;
use kerminal_application::preferences::ToolRailToolId;

use super::RootView;

/// The successful confirmation only takes over the original terminal where the fragment panel is
/// still visible. After verification within the same UI callback, the focus is adjusted to avoid
/// delays in capturing the new navigation or popover focus. The complete owner/generation is
/// constrained together with the focus at the time of clicking. Successful writing alone does not
/// authorize the activation of the old tab. Editing popovers has been verified by the dedicated
/// gate. Ordinary terminals will reject all popovers, and they cannot be used to override this
/// clear focus restitution.
///
/// @author kongweiguang
pub(super) fn focus_terminal_after_fill(
    root: &mut RootView,
    commands: &Entity<CommandsView>,
    event: &SnippetTerminalFillCompleted,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    if root.center_panel != super::CenterPanel::Terminal
        || root.tool_panel_focus_is_blocked_except_snippet_editor(
            window,
            cx,
            event.snippet_editor_generation.is_some(),
        )
        || root.quick_open_modal_open
        || window.focused(cx) != event.expected_focus
        || root
            .commands_view
            .as_ref()
            .is_none_or(|current| current.entity_id() != commands.entity_id())
        || !commands
            .read(cx)
            .snippet_terminal_fill_completion_is_current(event)
        || root.current_commands_target(cx).0.as_ref() != Some(&event.binding)
        || (event.snippet_editor_generation.is_none()
            && root.logical_focused_terminal_view_binding(cx).as_ref() != Some(&event.binding))
    {
        return;
    }
    let panels = root
        .tool_rail_state
        .clone()
        .project(&root.current_tool_rail_settings())
        .panels;
    if ![panels.attached, panels.left, panels.bottom, panels.center]
        .contains(&Some(ToolRailToolId::Snippets))
    {
        return;
    }
    let Some(handler) = root
        .pane_input_handlers
        .get(&event.binding.session_id)
        .filter(|registration| registration.binding == event.binding)
        .map(|registration| registration.entity.clone())
    else {
        return;
    };
    let Some(tools) = root.workspace_tools.get(&event.binding.session_id).cloned() else {
        return;
    };
    if event.snippet_editor_generation.is_some() {
        commands.update(cx, |view, cx| view.close_snippet_editor(cx));
        if commands.read(cx).snippet_editor_open() {
            return;
        }
        sync_visibility(root, false, false, window, cx);
        // This time, the “Fill” element takes over the focus. Once the popover is canceled, the focus of the next frame with the old button will be restored.
        root.snippet_editor_modal_generation = root.snippet_editor_modal_generation.wrapping_add(1);
    }
    root.focus_terminal_canvas_target(&event.binding, handler, tools, window, cx);
}

/// Read the actual popover status from CommandsView, without copying any drafts or maintaining a second copy of the settings.
///
/// @author kongweiguang
pub(super) fn is_open(root: &RootView) -> bool {
    root.snippet_editor_modal_open
}

/// When opening, the focus is first given to the popover; when closing, only the old focus that is
/// still in the workspace focus tree is restored. The target is hidden, and the focus is reverted
/// to the workspace. Generation and modal gate avoid delaying callback requests that might steal
/// the focus. When opening, the intention of the pane is revoked; after closing, the old requests
/// are not revived along with the handle.
///
/// @author kongweiguang
pub(super) fn sync_visibility(
    root: &mut RootView,
    open: bool,
    focus_command_draft: bool,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    if root.snippet_editor_modal_open == open {
        // When the manager switches to the editor, it remains in the same modal state as before. The internal focus is only moved after new content is mounted, without overwriting the original focus.
        if open {
            let generation = root.snippet_editor_modal_generation;
            cx.on_next_frame(window, move |root, window, cx| {
                if root.snippet_editor_modal_open
                    && root.snippet_editor_modal_generation == generation
                    && !root.connections_modal_is_active()
                    && root.custom_agent_manager.is_none()
                    && !window.has_active_prompt()
                    && let Some(commands) = root.commands_view.clone()
                {
                    commands.update(cx, |commands, cx| {
                        commands.focus_snippet_overlay(window, cx)
                    });
                }
            });
        }
        return;
    }

    root.snippet_editor_modal_generation = root.snippet_editor_modal_generation.wrapping_add(1);
    let generation = root.snippet_editor_modal_generation;
    root.snippet_editor_modal_open = open;
    if open {
        root.clear_pending_pane_focus();
        root.snippet_editor_modal_return_focus = window.focused(cx);
        window.focus(&root.snippet_editor_modal_focus_handle, cx);
        cx.notify();
        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.snippet_editor_modal_open
                    || root.snippet_editor_modal_generation != generation
                    || root.custom_agent_manager.is_some()
                    || root.connections_modal_is_active()
                {
                    return;
                }
                if let Some(commands) = root.commands_view.clone() {
                    commands.update(cx, |commands, cx| {
                        commands.focus_snippet_overlay(window, cx);
                    });
                }
            });
        });
    } else {
        let return_focus = root.snippet_editor_modal_return_focus.take();
        cx.notify();
        if focus_command_draft || return_focus.is_some() {
            let root_entity = cx.entity();
            window.on_next_frame(move |window, app| {
                root_entity.update(app, |root, cx| {
                    if root.snippet_editor_modal_open
                        || root.snippet_editor_modal_generation != generation
                        || root.custom_agent_manager.is_some()
                        || root.connections_modal_is_active()
                        || window.has_active_prompt()
                    {
                        return;
                    }
                    if focus_command_draft {
                        let focused_command = root.commands_view.clone().is_some_and(|commands| {
                            commands
                                .update(cx, |commands, cx| commands.focus_command_draft(window, cx))
                        });
                        if focused_command {
                            return;
                        }
                    }
                    if let Some(return_focus) = return_focus {
                        if root.focus_handle.contains(&return_focus, window) {
                            window.focus(&return_focus, cx);
                        } else {
                            window.focus(&root.focus_handle, cx);
                        }
                    } else {
                        window.focus(&root.focus_handle, cx);
                    }
                });
            });
        }
    }
}

/// Return the Escape to the query of Commands, clear the draft, and close the gate. Do not rewrite the editor semantics in the Root.
///
/// @author kongweiguang
pub(super) fn handle_escape(root: &mut RootView, cx: &mut Context<RootView>) {
    if let Some(commands) = root.commands_view.clone() {
        commands.update(cx, |commands, cx| commands.handle_snippet_editor_escape(cx));
    }
}

/// The editing dialog box has been moved to the root level of the workbench. The outer border continues to use the rounded corners and masks provided by the “main” element. The text within the dialog box is managed independently, with scrolling functionality limited to the specified viewport.
///
/// @author kongweiguang
pub(super) fn render_overlay(
    root: &mut RootView,
    theme: ThemeTokens,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> Option<AnyElement> {
    let commands = root.commands_view.clone()?;
    if !root.snippet_editor_modal_open || !commands.read(cx).snippet_overlay_open() {
        return None;
    }

    let dialog = commands.update(cx, |commands, cx| {
        commands
            .render_snippet_overlay_modal(theme, window, cx)
            .into_any_element()
    });
    let backdrop_commands = commands.clone();
    let focus_handle = root.snippet_editor_modal_focus_handle.clone();
    // The editor for "main" is fixed at a minimum size of 36rem and a maximum of 100vh minus 48px.
    // The manager follows the medium standard with a maximum size of 34rem. These restrictions
    // apply to modal hosts; the text only needs to scroll, and long forms should not be allowed to
    // extend beyond the edge of the mask.
    let editor_open = commands.read(cx).snippet_editor_open();
    let max_surface_height = px((window.viewport_size().height.as_f32() - 48.0)
        .clamp(0.0, if editor_open { 576.0 } else { 544.0 }));

    Some(crate::ui_backdrop::modal_backdrop(
        div()
            .id("workbench-snippet-editor-modal-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .p(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.dialog_scrim)
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                backdrop_commands.update(cx, |commands, cx| {
                    commands.close_snippet_overlay(cx);
                });
            }))
            .child(crate::ui_backdrop::floating_surface(
                div()
                    .id("workbench-snippet-editor-modal-surface")
                    .w_full()
                    .max_w(px(672.))
                    .max_h(max_surface_height)
                    .when(editor_open, |surface| surface.h(max_surface_height))
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .occlude()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(theme.radius_dialog)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.floating_surface)
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(dialog)
                    .focus_trap("workbench-snippet-editor-focus-trap", &focus_handle),
                theme,
                theme.radius_dialog,
            ))
            .into_any_element(),
        theme,
    ))
}

/// When editing the placeholder and ensuring that it occupies a unique CommandsView, a non-interactive placeholder is provided. No second editing form will be created.
///
/// @author kongweiguang
pub(super) fn suspended_renderer() -> AnyElement {
    div()
        .id("workbench-snippet-editor-suspended-slot")
        .size_full()
        .into_any_element()
}
