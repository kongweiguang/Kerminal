//! UI admission for terminal viewport commands; paint snapshots only read back the engine position.
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::sessions::SessionOwner;
use kerminal_terminal::snapshot::RenderSnapshot;

use super::{CenterPanel, RootView, RuntimePanePhase, SessionCommand};

/// Session, output, grid and viewport must come from the same frame; relying on the UI cache alone can miss scrolling not yet fed back.
///
/// @author kongweiguang
pub(super) fn copy_frame_matches(captured: &RenderSnapshot, current: &RenderSnapshot) -> bool {
    captured.session_id == current.session_id
        && captured.revision == current.revision
        && captured.grid_epoch == current.grid_epoch
        && captured.size == current.size
        && captured.scroll_origin == current.scroll_origin
        && captured.scrollback_offset == current.scrollback_offset
}

/// Re-verifies the live viewport before committing to the clipboard. When a reconnect defers repainting, an explicit copy still reports that the selection can no longer be confirmed.
///
/// @author kongweiguang
pub(super) async fn verify_live_copy_frame(
    sessions: &dyn kerminal_application::SessionService,
    binding: &UiSessionBinding,
    captured: &RenderSnapshot,
) -> kerminal_application::AppResult<()> {
    match sessions
        .render_snapshot_ui(binding.clone(), Default::default())
        .await
    {
        Ok(current) if copy_frame_matches(captured, &current) => return Ok(()),
        Err(error) if error.public_code() != kerminal_application::PublicErrorCode::Cancelled => {
            return Err(error);
        }
        _ => {}
    }
    Err(kerminal_application::AppError::conflict(
        "终端内容或视口已变化，复制已取消。",
    ))
}

impl RootView {
    /// History pages hold Root's read-only focus; the logical pane is only focused after an explicit update, so copies do not land on the wrong target across splits.
    pub(crate) fn focus_terminal_history_target(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.terminal_snapshot_for_binding(binding).is_none()
            || self.pane_input_handlers.contains_key(&binding.session_id)
        {
            return false;
        }
        match &binding.owner {
            SessionOwner::Ui { tab_id, pane_id } => {
                self.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
            }
            SessionOwner::Agent { .. } => self.focused_agent_terminal = true,
            SessionOwner::Mcp | SessionOwner::Service { .. } => return false,
        }
        window.focus(&self.focus_handle, cx);
        self.set_reported_focus_session(None, cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        true
    }

    /// Scrollbars and jumps only operate on the visible owner captured by the event; late events must not reset the new pane's viewport back to the old position.
    /// Actual clamping is performed by the service holding the grid lock, so the UI does not infer the scrollable range from a stale history_size.
    ///
    /// @author kongweiguang
    pub(crate) fn handle_terminal_viewport_scroll(
        &mut self,
        binding: UiSessionBinding,
        offset: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        self.terminal_snapshot_for_binding(&binding).is_some()
            && self.enqueue_session_command(SessionCommand::ScrollTo { binding, offset }, cx)
    }

    /// Edge-drag selection reads the most recently confirmed grid frame by frame; row numbers captured by the old Canvas must not be reused across scrolling or reconnects.
    /// The return value only borrows the current projection — it neither copies the whole scrollback nor changes the engine viewport.
    ///
    /// @author kongweiguang
    pub(crate) fn terminal_snapshot_for_binding(
        &self,
        binding: &UiSessionBinding,
    ) -> Option<&RenderSnapshot> {
        if self.terminal_view_bindings.get(&binding.session_id) != Some(binding) {
            return None;
        }
        let snapshot = match &binding.owner {
            SessionOwner::Ui { tab_id, pane_id } => {
                let active = self.center_panel == CenterPanel::Terminal
                    && self
                        .workspace_controller
                        .as_ref()
                        .is_some_and(|controller| {
                            controller.snapshot().active_tab_id.as_ref() == Some(tab_id)
                        });
                if !active {
                    return None;
                }
                let pane = self.workspace_runtime.pane(pane_id)?;
                if (pane.phase != RuntimePanePhase::Ready
                    && !self
                        .workspace_runtime
                        .close_failed_history_binding_matches(pane_id, binding))
                    || pane.tab_id != *tab_id
                    || pane.session_id.as_ref() != Some(&binding.session_id)
                {
                    return None;
                }
                pane.snapshot.as_ref()
            }
            SessionOwner::Agent { agent_session_id } => {
                if self.selected_agent_session_id.as_ref() != Some(agent_session_id)
                    || self.agent_terminal_session_id.as_ref() != Some(&binding.session_id)
                {
                    return None;
                }
                self.agent_terminal_snapshot.as_ref()
            }
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        snapshot.filter(|snapshot| snapshot.session_id == binding.session_id)
    }
}
