//! Isolate the native acceptance phase, then proceed with production-level operations. Allow input methods to be injected into the verified test environments.
//!
//! @author kongweiguang

use gpui_kit::{Bounds, Context, ElementId, EntityInputHandler, Pixels, Window};
use kerminal_application::sessions::{TerminalCommandContext, UiSessionBinding};
use kerminal_domain::{
    identity::HostId,
    sessions::{SessionOwner, SessionTarget, SshSessionTarget},
};

use super::{RootView, TerminalTargetRequest, command_suggestions::TerminalSuggestionQueryState};

const SSH_FIXTURE_HOST_ID: &str = "suggestions-ssh-fixture";

/// Use platform callbacks as the boundary to distinguish between pre-editing, submission, and cancellation, to avoid direct writing into PTY during acceptance.
pub enum AcceptanceImeEvent<'a> {
    Mark(&'a str),
    Commit(&'a str),
    Cancel,
}

/// The single-frame state only contains the evidence required for local acceptance. The text is not inferred from the rendered content.
pub struct SuggestionsAcceptanceState {
    pub binding: UiSessionBinding,
    pub pane_id: String,
    pub ssh_fixture: bool,
    pub focused: bool,
    pub input_idle: bool,
    pub context: Option<TerminalCommandContext>,
    pub ghost: Option<String>,
    pub menu_state: Option<&'static str>,
    pub menu_candidates: Vec<String>,
    pub pane_bounds: Bounds<Pixels>,
    pub cursor_x: f32,
    pub cursor_y: f32,
    pub cell_width: f32,
    pub line_height: f32,
}

/// Only local terminals and dedicated hosting servers are allowed for testing purposes. This prevents the diagnostic interface from treating any actual SSH connections as isolated samples.
///
/// @author kongweiguang
fn is_acceptance_target(target: Option<&SessionTarget>) -> bool {
    matches!(target, Some(SessionTarget::Local(_)))
        || matches!(target, Some(SessionTarget::Ssh(ssh)) if ssh.host_id.as_str() == SSH_FIXTURE_HOST_ID)
}

/// Kit’s ElementId is a different index from the GPUI debug selector. It first reads the actual component tree, and then ensures compatibility with the native selector mechanism.
fn observed_bounds(window: &Window, id: &str) -> Option<Bounds<Pixels>> {
    gpui_kit::base::test_support::find(window, &[], &ElementId::from(id.to_owned()))
        .filter(|element| element.visible())
        .map(|element| element.bounds())
        .or_else(|| window.debug_selector_bounds(id))
}

impl RootView {
    /// The failure diagnosis only reports whether the identities at each layer are valid, without revealing any detailed information about the Shell text, paths, or actual identifiers.
    pub fn suggestions_acceptance_diagnostic(&self, window: &mut Window) -> String {
        let Some(session) = self.active_session_id() else {
            return "no-active-session".to_owned();
        };
        let Some(registration) = self.pane_input_handlers.get(&session) else {
            return "no-input-handler".to_owned();
        };
        let binding = &registration.binding;
        if !self.is_active_suggestion_binding(binding) {
            return "inactive-binding".to_owned();
        }
        let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
            return "non-ui-owner".to_owned();
        };
        let Some(pane) = self.workspace_runtime.pane(pane_id) else {
            return "no-pane".to_owned();
        };
        if !is_acceptance_target(pane.target.as_ref()) {
            return "not-acceptance-target".to_owned();
        }
        if self.terminal_snapshot_for_binding(binding).is_none() {
            return "no-render-snapshot".to_owned();
        }
        if observed_bounds(
            window,
            &format!("workspace-terminal-canvas-{}", pane_id.as_str()),
        )
        .is_none()
        {
            return "no-canvas-selector".to_owned();
        }
        let snapshot = self
            .terminal_snapshot_for_binding(binding)
            .expect("checked snapshot");
        format!(
            "ready: {}; cursor={:?},selection={},native-prediction={},context={:?}",
            self.terminal_command_suggestions.acceptance_diagnostic(),
            snapshot.cursor,
            snapshot.selection.is_some(),
            super::suggestion_overlay::has_native_prediction(snapshot),
            self.terminal_command_contexts
                .get(&session)
                .map(|cached| cached.context.availability)
        )
    }

    /// Return the production state of the isolated pane and the cursor coordinates of the same frame; avoid triggering snapshots or inputs, to prevent competition with production detection.
    ///
    /// @author kongweiguang
    pub fn suggestions_acceptance_state(
        &self,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> Option<SuggestionsAcceptanceState> {
        let session_id = self.active_session_id()?;
        let registration = self.pane_input_handlers.get(&session_id)?;
        let binding = registration.binding.clone();
        if !self.is_active_suggestion_binding(&binding) {
            return None;
        }
        let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
            return None;
        };
        let pane = self.workspace_runtime.pane(pane_id)?;
        if !is_acceptance_target(pane.target.as_ref()) {
            return None;
        }
        let snapshot = self.terminal_snapshot_for_binding(&binding)?;
        let pane_bounds = observed_bounds(
            window,
            &format!("workspace-terminal-canvas-{}", pane_id.as_str()),
        )?;
        let cell_width = self.terminal_metrics.cell_width(window);
        let cursor = self.terminal_metrics.cell_origin(
            pane_bounds.origin,
            snapshot.cursor.row,
            snapshot.cursor.column,
            cell_width,
        );
        let menu = (self.suggestion_menu_binding.as_ref() == Some(&binding))
            .then(|| self.terminal_command_suggestions.menu_projection())
            .flatten();
        let menu_state = menu.as_ref().map(|menu| match menu.state {
            TerminalSuggestionQueryState::Closed => "closed",
            TerminalSuggestionQueryState::Loading => "loading",
            TerminalSuggestionQueryState::Ready => "ready",
            TerminalSuggestionQueryState::Empty => "empty",
            TerminalSuggestionQueryState::Failed => "failed",
            TerminalSuggestionQueryState::Unavailable(_) => "unavailable",
            TerminalSuggestionQueryState::InputTooLong => "input-too-long",
        });
        let menu_candidates = menu
            .as_ref()
            .map(|menu| {
                menu.candidates
                    .iter()
                    .map(|candidate| candidate.replacement_text.clone())
                    .collect()
            })
            .unwrap_or_default();
        Some(SuggestionsAcceptanceState {
            ssh_fixture: matches!(pane.target.as_ref(), Some(SessionTarget::Ssh(_))),
            focused: self.pane_input_binding_is_focused(&binding, window, cx),
            input_idle: self.session_commands.is_idle(&session_id),
            context: self.suggestion_context_for_binding(&binding),
            ghost: self
                .terminal_command_suggestions
                .inline_ghost()
                .filter(|ghost| ghost.binding == binding)
                .filter(|_| {
                    observed_bounds(window, &format!("suggestion-ghost-{}", pane_id.as_str()))
                        .is_some()
                })
                .map(|ghost| ghost.text),
            pane_id: pane_id.as_str().to_owned(),
            binding,
            menu_state,
            menu_candidates,
            pane_bounds,
            cursor_x: cursor.x.as_f32(),
            cursor_y: cursor.y.as_f32(),
            cell_width: cell_width.as_f32(),
            line_height: self.terminal_metrics.line_height,
        })
    }

    /// Reuse the actually registered input processors to verify key splitting, focus constraints, and PTY writing during combination processes.
    pub fn suggestions_acceptance_ime(
        &self,
        binding: &UiSessionBinding,
        event: AcceptanceImeEvent<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
            return false;
        };
        if !self.pane_input_binding_is_focused(binding, window, cx)
            || !is_acceptance_target(
                self.workspace_runtime
                    .pane(pane_id)
                    .and_then(|pane| pane.target.as_ref()),
            )
        {
            return false;
        }
        let Some(handler) = self.pane_input_handlers.get(&binding.session_id) else {
            return false;
        };
        handler.entity.update(cx, |handler, cx| match event {
            AcceptanceImeEvent::Mark(text) => {
                let end = text.encode_utf16().count();
                handler.replace_and_mark_text_in_range(None, text, Some(end..end), window, cx);
                handler.is_composing()
            }
            AcceptanceImeEvent::Commit(text) => {
                handler.replace_text_in_range(None, text, window, cx);
                !handler.is_composing()
            }
            AcceptanceImeEvent::Cancel => {
                handler.unmark_text(window, cx);
                !handler.is_composing()
            }
        })
    }

    /// It is only used to establish connections for the acceptance phase of hosts. It cannot be used to open other connections for users, including those related to testing interfaces.
    ///
    /// @author kongweiguang
    pub fn suggestions_acceptance_open_ssh(
        &mut self,
        host_id: HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if host_id.as_str() != SSH_FIXTURE_HOST_ID || self.is_creating_session {
            return false;
        }
        self.create_terminal_for_target(
            TerminalTargetRequest::ExplicitHost {
                host_id: host_id.clone(),
                target: SessionTarget::Ssh(SshSessionTarget {
                    host_id,
                    working_directory: None,
                    command: None,
                }),
            },
            window,
            cx,
        );
        true
    }
}
