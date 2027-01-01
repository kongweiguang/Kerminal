//! Workbench generation routing and root confirmation coordination module: It unified the focus boundaries between the connection editor, external authentication prompts, and dangerous operation confirmations.
//!
//! Design constraints:
//! - Each time the modal is opened/closed, a new generation is created, and the previous asynchronous focus intention is canceled. This prevents late-frame callbacks from taking over the current input focus.
//! - The authentication prompts and exit preparations are always displayed at a higher priority than those of regular form modals, and thus are not overwritten by background updates.
//! - It only coordinates the lifecycle of focus and masks. The business drafts and saved/revoked gate operations are still held by their respective feature entities.
//!
//! @author kongweiguang

use gpui_kit::{Context, Entity, Window};

use super::{
    RootConfirmationOwner, RootView, logical_input_modal_blocked, terminal_input_modal_blocked,
};
use crate::features::editor::FileEditorWorkspace;

impl RootView {
    /// Enable or resume the host editing mode from the suspended state in settings. If there are higher-priority confirmation or authentication prompts being displayed, preemption will be rejected.
    ///
    /// @author kongweiguang
    pub(super) fn prepare_connection_editor_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = self.connections_panel.clone() else {
            return false;
        };
        if self.connections_modal_open
            && self.connections_modal_suspended_for_preferences
            && !self.connection_prompt_modal_open
            && self.root_confirmation_owner.is_none()
        {
            if self.compact_host_drawer_open {
                self.close_compact_drawer(window, cx);
            }
            self.connections_modal_suspended_for_preferences = false;
            self.preferences_panel
                .update(cx, |panel, cx| panel.set_return_to_host_editor(false, cx));
            self.clear_pending_pane_focus();
            self.clear_keybinding_chord();
            self.pending_key_commits.clear();
            let focus_handle = self.connections_modal_focus_handle.clone();
            window.focus(&focus_handle, cx);
            self.cancel_unfocused_pane_compositions(window, cx);
            self.focus_connection_editor(window, cx);
            self.status = Some(crate::locale::text(
                "已恢复此前未保存的主机编辑表单。",
                "Restored the previously suspended host editor form.",
            ));
            cx.notify();
            return false;
        }
        if self.connections_modal_open
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
        {
            return false;
        }
        if self.compact_host_drawer_open {
            // The compact host drawer can only be collapsed when it is allowed to enter the editing mode. This ensures that when the focus returns to the original workspace, the unmounted drawer is no longer visible.
            self.close_compact_drawer(window, cx);
        }

        // The modal state becomes invalid once it is activated, and the old asynchronous focus request cannot rely solely on whether the final handle is the same.
        self.clear_pending_pane_focus();
        self.connections_modal_return_focus = window.focused(cx);
        self.connections_modal_open = true;
        self.connections_modal_generation = self.connections_modal_generation.wrapping_add(1);
        self.clear_keybinding_chord();
        self.pending_key_commits.clear();
        let generation = self.connections_modal_generation;
        let focus_handle = self.connections_modal_focus_handle.clone();
        window.focus(&focus_handle, cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        cx.notify();

        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.connections_modal_open
                    || root.connections_modal_suspended_for_preferences
                    || root.connection_prompt_modal_open
                    || root.connections_modal_generation != generation
                {
                    return;
                }
                if panel.read(cx).editor_open() {
                    panel.update(cx, |panel, cx| {
                        panel.focus_editor_primary_input(window, cx);
                    });
                } else {
                    root.close_connection_editor_modal(window, cx);
                }
            });
        });
        true
    }

    /// Follow the draft status mask of the ConnectionsPanel. It is directly called by the entity
    /// observer without any polling. After saving, real-mode operations such as SFTP retransmission
    /// and external authentication queuing are disabled, and rendering does not attempt to guess
    /// when the form will be closed.
    ///
    /// @author kongweiguang
    pub(super) fn sync_connection_editor_modal(
        &mut self,
        editor_open: bool,
        prompt_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt_was_open = self.connection_prompt_modal_open;
        self.connection_prompt_modal_open = prompt_open;
        if editor_open {
            if !self.connections_modal_suspended_for_preferences {
                let _ = self.prepare_connection_editor_modal(window, cx);
            }
            if prompt_open && !prompt_was_open {
                self.focus_connection_prompt(window, cx);
            } else if !prompt_open
                && prompt_was_open
                && !self.connections_modal_suspended_for_preferences
            {
                self.focus_connection_editor(window, cx);
            }
        } else if prompt_open {
            let modal_was_open = self.connections_modal_open;
            let _ = self.prepare_connection_confirmation_modal(window, cx);
            if modal_was_open && !prompt_was_open {
                self.focus_connection_prompt(window, cx);
            }
        } else {
            self.close_connection_editor_modal(window, cx);
            self.resume_sftp_host_creation(window, cx);
            self.advance_file_sftp_selections(cx);
        }
        if !prompt_open {
            self.resume_queued_external_password_offer(cx);
        }
    }

    /// Identify the entity that triggers this action. Other operation panels should not be used to refresh or replace the current target.
    ///
    /// @author kongweiguang
    pub(super) fn sync_operations_root_confirmation(
        &mut self,
        operations: Entity<crate::features::operations::OperationsView>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owns_current = self.root_confirmation_owner == Some(RootConfirmationOwner::Operations)
            && self
                .root_confirmation_operations_view
                .as_ref()
                .is_some_and(|current| current.entity_id() == operations.entity_id());
        if active {
            if self.root_confirmation_owner.is_none() || owns_current {
                self.root_confirmation_operations_view = Some(operations);
                self.open_root_confirmation(RootConfirmationOwner::Operations, None, window, cx);
            }
        } else if owns_current {
            self.close_root_confirmation(RootConfirmationOwner::Operations, window, cx);
        }
    }

    /// The editor confirms that the specified entity is indeed the one to be modified. Changing the tag or restoring the file does not result in the original confirmation being transferred to another file entity.
    ///
    /// @author kongweiguang
    pub(super) fn sync_editor_root_confirmation(
        &mut self,
        editor: Entity<FileEditorWorkspace>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owns_current = self.root_confirmation_owner == Some(RootConfirmationOwner::Editor)
            && self
                .root_confirmation_editor
                .as_ref()
                .is_some_and(|current| current.entity_id() == editor.entity_id());
        if active {
            if self.root_confirmation_owner.is_none() || owns_current {
                self.root_confirmation_editor = Some(editor);
                self.open_root_confirmation(RootConfirmationOwner::Editor, None, window, cx);
                // The same entity can progress from the “close” confirmation to the “cover” or “next exit” confirmation stage. It is necessary to redraw the interface without resetting the focus to the appropriate owner.
                cx.notify();
            }
        } else if owns_current {
            self.close_root_confirmation(RootConfirmationOwner::Editor, window, cx);
        }
    }

    /// Requests that have been temporarily blocked by other roots remain in their original state. Once available again, only one of these requests will be activated, and no additional business operations will be performed.
    ///
    /// @author kongweiguang
    pub(super) fn sync_pending_root_confirmation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.root_confirmation_owner.is_some() {
            return;
        }
        let operations = self
            .operations_view
            .iter()
            .chain(self.tool_rail_operations_views.values())
            .find(|view| view.read(cx).root_confirmation_active())
            .cloned();
        if let Some(operations) = operations {
            self.sync_operations_root_confirmation(operations, true, window, cx);
            return;
        }
        let files = self
            .files_pane
            .iter()
            .chain(self.sftp_panel.iter())
            .cloned()
            .chain(self.workspace_files.files_panes())
            .find(|pane| pane.read(cx).pending_global_dialog());
        if let Some(pane) = files {
            self.sync_file_delete_root_confirmation(pane, true, window, cx);
            return;
        }
        if let Some(editor) = self.file_editor_workspace.clone()
            && editor.read(cx).root_confirmation_active()
        {
            self.sync_editor_root_confirmation(editor, true, window, cx);
        }
    }

    /// The target entity for the file pop-up window is fixed to the panel from which the operation was initiated. The refresh operations of other tabs cannot change this target.
    ///
    /// @author kongweiguang
    pub(super) fn sync_file_delete_root_confirmation(
        &mut self,
        pane: Entity<crate::features::files::FilesPane>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owns_current = self.root_confirmation_owner == Some(RootConfirmationOwner::FileDelete)
            && self
                .root_confirmation_file_pane
                .as_ref()
                .is_some_and(|current| current.entity_id() == pane.entity_id());
        if active {
            if self.root_confirmation_owner.is_none() || owns_current {
                self.open_root_confirmation(
                    RootConfirmationOwner::FileDelete,
                    Some(pane),
                    window,
                    cx,
                );
            }
        } else if owns_current {
            self.close_root_confirmation(RootConfirmationOwner::FileDelete, window, cx);
        }
    }

    /// When the new confirmation starts, the old pane’s focus is revoked, and the original focus is frozen. This prevents the old confirmation from taking over the focus or causing any button presses after the confirmation is completed.
    ///
    /// @author kongweiguang
    pub(super) fn open_root_confirmation(
        &mut self,
        owner: RootConfirmationOwner,
        file_pane: Option<Entity<crate::features::files::FilesPane>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.root_confirmation_owner == Some(owner) {
            if file_pane.is_some() {
                self.root_confirmation_file_pane = file_pane;
            }
            return;
        }
        if self.root_confirmation_owner.is_some() {
            return;
        }
        self.clear_pending_pane_focus();
        self.root_confirmation_return_focus = window.focused(cx);
        self.root_confirmation_owner = Some(owner);
        self.root_confirmation_file_pane = file_pane;
        self.root_confirmation_generation = self.root_confirmation_generation.wrapping_add(1);
        self.clear_keybinding_chord();
        self.pending_key_commits.clear();
        self.cancel_unfocused_pane_compositions(window, cx);
        cx.notify();
        self.schedule_root_confirmation_focus(window, cx);
    }

    /// The closure only occurs after the feature has been consumed/rejected for confirmation. Asynchronous focus restoration is protected by generation and other modalities.
    ///
    /// @author kongweiguang
    pub(super) fn close_root_confirmation(
        &mut self,
        owner: RootConfirmationOwner,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.root_confirmation_owner != Some(owner) {
            return;
        }
        self.root_confirmation_owner = None;
        self.root_confirmation_operations_view = None;
        self.root_confirmation_file_pane = None;
        self.root_confirmation_editor = None;
        self.root_confirmation_generation = self.root_confirmation_generation.wrapping_add(1);
        let generation = self.root_confirmation_generation;
        let return_focus = self.root_confirmation_return_focus.take();
        let root_entity = cx.entity();
        cx.notify();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if root.root_confirmation_generation != generation || window.has_active_prompt() {
                    return;
                }
                if root.root_confirmation_owner.is_some() {
                    root.focus_root_confirmation(window, cx);
                    return;
                }
                if root.connection_prompt_modal_open {
                    root.focus_connection_prompt(window, cx);
                    return;
                }
                if root.connections_modal_is_active() {
                    root.focus_connection_editor(window, cx);
                    return;
                }
                if root.snippet_editor_modal_open {
                    window.focus(&root.snippet_editor_modal_focus_handle, cx);
                    return;
                }
                if root.pending_quit_intent.is_some() {
                    return;
                }
                if let Some(focus) = return_focus {
                    if root.focus_handle.contains(&focus, window) {
                        window.focus(&focus, cx);
                    } else {
                        window.focus(&root.focus_handle, cx);
                    }
                } else {
                    window.focus(&root.focus_handle, cx);
                }
            });
        });
    }

    /// The delay is only applied after the overlay is mounted; connection authentication still has higher priority.
    ///
    /// @author kongweiguang
    fn schedule_root_confirmation_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = self.root_confirmation_owner;
        let generation = self.root_confirmation_generation;
        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if root.root_confirmation_owner != owner
                    || root.root_confirmation_generation != generation
                    || root.connection_prompt_modal_open
                {
                    return;
                }
                root.focus_root_confirmation(window, cx);
            });
        });
    }

    /// The file and operation management share a common root trap, and then each is focused according to their own rules. The file is first focused on the close button, while the operation management retains the focus on the form.
    ///
    /// @author kongweiguang
    pub(super) fn focus_root_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connection_prompt_modal_open {
            return;
        }
        window.focus(&self.connections_modal_focus_handle, cx);
        if self.root_confirmation_owner == Some(RootConfirmationOwner::Operations)
            && let Some(operations) = self.root_confirmation_operations_view.clone()
        {
            operations.update(cx, |view, cx| view.focus_root_confirmation(window, cx));
        } else if self.root_confirmation_owner == Some(RootConfirmationOwner::FileDelete)
            && let Some(pane) = self.root_confirmation_file_pane.clone()
        {
            let focus = pane.update(cx, |pane, cx| pane.global_dialog_focus_handle(cx));
            window.focus(&focus, cx);
        }
    }

    /// The cancel function only calls the undo entry of the feature. Dangerous operations that are currently being consumed or submitted will not be falsely canceled.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_root_confirmation(&mut self, cx: &mut Context<Self>) {
        match self.root_confirmation_owner {
            Some(RootConfirmationOwner::Operations) => {
                if let Some(operations) = self.root_confirmation_operations_view.clone() {
                    operations.update(cx, |view, cx| view.cancel_root_confirmation(cx));
                }
            }
            Some(RootConfirmationOwner::FileDelete) => {
                if let Some(pane) = self.root_confirmation_file_pane.clone() {
                    pane.update(cx, |pane, cx| pane.cancel_global_dialog(cx));
                }
            }
            Some(RootConfirmationOwner::Editor) => {
                if let Some(editor) = self.root_confirmation_editor.clone() {
                    editor.update(cx, |editor, cx| editor.cancel_root_confirmation(cx));
                }
            }
            None => {}
        }
    }

    /// The individual connection confirmations are also elevated to Root mode, ensuring that they
    /// do not only cover the left sidebar while still allowing access to the workspace.
    /// Higher-priority modes (such as those on the settings page or global exit confirmation) will
    /// prevent the focus from being taken away by unrendered branches.
    ///
    /// @author kongweiguang
    pub(super) fn prepare_connection_confirmation_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.root_confirmation_owner.is_some() || self.host_shutdown_requested {
            return false;
        }
        if !self.connections_modal_open {
            self.clear_pending_pane_focus();
            self.connections_modal_return_focus = window.focused(cx);
            self.connections_modal_open = true;
            self.connections_modal_generation = self.connections_modal_generation.wrapping_add(1);
            self.clear_keybinding_chord();
            self.pending_key_commits.clear();
            cx.notify();
            self.focus_connection_prompt(window, cx);
        }
        true
    }

    /// First, focus on the trap related to Root. In the next frame, the input will be handed over to the one-time authentication box. The username/password confirmation remains under the focus of the trap.
    ///
    /// @author kongweiguang
    pub(super) fn focus_connection_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.connections_panel.clone() else {
            return;
        };
        let focus_handle = self.connections_modal_focus_handle.clone();
        window.focus(&focus_handle, cx);
        let generation = self.connections_modal_generation;
        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.connection_prompt_modal_open
                    || !root.connections_modal_open
                    || root.connections_modal_generation != generation
                {
                    return;
                }
                panel.update(cx, |panel, cx| {
                    panel.focus_root_confirmation(window, cx);
                });
            });
        });
        self.cancel_unfocused_pane_compositions(window, cx);
    }

    /// When the confirmation prompt is dismissed, but the editor remains open, form input functionality is restored. This ensures that the focus never returns to the element that was previously masked.
    ///
    /// @author kongweiguang
    pub(super) fn focus_connection_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.connections_panel.clone() else {
            return;
        };
        let generation = self.connections_modal_generation;
        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.connections_modal_open
                    || root.connections_modal_suspended_for_preferences
                    || root.connection_prompt_modal_open
                    || root.connections_modal_generation != generation
                {
                    return;
                }
                if root.root_confirmation_owner.is_some() {
                    root.focus_root_confirmation(window, cx);
                    return;
                }
                panel.update(cx, |panel, cx| panel.focus_editor_primary_input(window, cx));
            });
        });
    }

    /// The mask, Escape, and Cancel buttons share the save/corrupt draft gate of the ConnectionsPanel.
    ///
    /// @author kongweiguang
    pub(super) fn request_close_connection_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connections_modal_open || self.connection_prompt_modal_open {
            return;
        }
        if let Some(panel) = self.connections_panel.clone() {
            panel.update(cx, |panel, cx| panel.request_editor_close(window, cx));
        } else {
            self.close_connection_editor_modal(window, cx);
        }
    }

    /// Only when the editor successfully closes the gate will the modal be removed. During the delayed recovery period, other modals, Quick Open functions, exit processes, and system notifications should remain focused.
    ///
    /// @author kongweiguang
    pub(super) fn close_connection_editor_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connections_modal_open {
            return;
        }
        self.connections_modal_open = false;
        self.connections_modal_suspended_for_preferences = false;
        self.preferences_panel
            .update(cx, |panel, cx| panel.set_return_to_host_editor(false, cx));
        self.connections_modal_generation = self.connections_modal_generation.wrapping_add(1);
        let return_focus = self.connections_modal_return_focus.take();
        let generation = self.connections_modal_generation;
        let root_entity = cx.entity();
        cx.notify();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if root.connections_modal_generation != generation || window.has_active_prompt() {
                    return;
                }
                if root.root_confirmation_owner.is_some() {
                    root.focus_root_confirmation(window, cx);
                    return;
                }
                if terminal_input_modal_blocked(
                    logical_input_modal_blocked(
                        root.connections_modal_is_active(),
                        root.snippet_editor_modal_open || root.custom_agent_manager.is_some(),
                        false,
                        root.pending_quit_intent.is_some(),
                    ),
                    root.quick_open_modal_open,
                ) {
                    return;
                }
                if let Some(focus_handle) = return_focus {
                    if root.focus_handle.contains(&focus_handle, window) {
                        window.focus(&focus_handle, cx);
                    } else {
                        window.focus(&root.focus_handle, cx);
                    }
                } else {
                    window.focus(&root.focus_handle, cx);
                }
                root.cancel_unfocused_pane_compositions(window, cx);
            });
        });
    }
}
