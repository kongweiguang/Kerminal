//! The view subscription and lifecycle of the Agent terminal; session resources are still held by the shared SessionService.
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{AppContext as _, Context, FocusHandle, Window};
use kerminal_application::{
    AppError, AppResult, PublicErrorCode, SessionService,
    preferences::ToolRailToolId,
    sessions::{SessionChangeKind, SessionFilter, TerminalCommandContext, UiSessionBinding},
};
use kerminal_domain::{
    identity::{AgentSessionId, SessionId},
    sessions::{SessionInfo, SessionLifecycle, SessionOwner},
};
use kerminal_terminal::snapshot::{RenderSnapshot, RenderSnapshotRequest, TerminalPalette};
use tokio_util::sync::CancellationToken;

use super::{
    RootView, command_blocks, preferences, terminal_open::lifecycle_retains_terminal_history,
};

/// A projection of a real read; retains the known lifecycle to avoid snapshot failures that could cause exiting processes to resume input.
struct AgentTerminalFrame {
    lifecycle: Option<SessionLifecycle>,
    snapshot: Option<RenderSnapshot>,
    input_context: Option<TerminalCommandContext>,
    failure: Option<AppError>,
}

#[derive(Clone, Copy)]
struct AgentTerminalPaletteTarget {
    palette: TerminalPalette,
    generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentFrameAcceptance {
    Accept,
    RetryWithCurrentPalette,
    StopStaleWatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentWatchProgress {
    Continue,
    RetryWithCurrentPalette,
    Stop,
}

/// Creating a receipt only retains one short-term focus request. The user’s focus is determined by the pane generation at the time of initiation, along with the FocusHandle.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct PendingAgentFocusIntent {
    request_generation: u64,
    pane_focus_generation: u64,
    expected_focus: Option<FocusHandle>,
    selected_agent_at_start: Option<AgentSessionId>,
    selected_terminal_at_start: Option<SessionId>,
    target: Option<(AgentSessionId, SessionId)>,
}

/// The repetition of the selected projections during asynchronous creation does not indicate a change in the user’s focus. Once the selection moves away from the baseline or a new target is available, the previous selection is canceled.
///
/// @author kongweiguang
fn agent_creation_selection_matches(
    intent: &PendingAgentFocusIntent,
    agent_session_id: Option<&AgentSessionId>,
    session_id: Option<&SessionId>,
) -> bool {
    if let Some((target_agent, target_session)) = intent.target.as_ref() {
        return Some(target_agent) == agent_session_id && Some(target_session) == session_id;
    }
    intent.selected_agent_at_start.as_ref() == agent_session_id
        && intent.selected_terminal_at_start.as_ref() == session_id
}

/// The request must match the same Agent, PTY, and fixed handler binding criteria. This ensures that late-watchers cannot be redirected to the currently selected alternative.
///
/// @author kongweiguang
fn agent_creation_focus_binding_matches(
    target: &(AgentSessionId, SessionId),
    agent_session_id: &AgentSessionId,
    session_id: &SessionId,
    binding: &UiSessionBinding,
) -> bool {
    target.0 == *agent_session_id
        && target.1 == *session_id
        && binding.session_id == *session_id
        && matches!(
            &binding.owner,
            SessionOwner::Agent { agent_session_id: owner_id } if owner_id == agent_session_id
        )
}

/// The `Running` and `Exited` states retain readable snapshot information; other lifecycle states no longer query the engine or wait for terminal changes.
///
/// @author kongweiguang
fn agent_lifecycle_allows_snapshot(lifecycle: SessionLifecycle) -> bool {
    matches!(
        lifecycle,
        SessionLifecycle::Running | SessionLifecycle::Exited
    )
}

/// After the agent exits, only the last output and any relevant topics are retained. It is not possible to re-establish the PTY input context.
///
/// @author kongweiguang
fn agent_lifecycle_allows_input(lifecycle: SessionLifecycle) -> bool {
    lifecycle == SessionLifecycle::Running
}

/// Only when the generation, the actual snapshot palette, and the ownership of the watcher all match, is a submission allowed. This prevents delayed underlying reconfigurations from occurring.
///
/// @author kongweiguang
fn agent_frame_acceptance(
    watch_is_current: bool,
    captured_palette_generation: u64,
    current_palette_generation: u64,
    snapshot_palette_matches: Option<bool>,
) -> AgentFrameAcceptance {
    if !watch_is_current {
        AgentFrameAcceptance::StopStaleWatch
    } else if captured_palette_generation != current_palette_generation
        || snapshot_palette_matches == Some(false)
    {
        AgentFrameAcceptance::RetryWithCurrentPalette
    } else {
        AgentFrameAcceptance::Accept
    }
}

/// The results stored on the canvas are only visible during the time when the reading operation is in progress. Once they are hidden or displayed again, they need to be read once again.
///
/// @author kongweiguang
fn agent_snapshot_projection_is_current(captured: Option<u64>, current: Option<u64>) -> bool {
    captured.is_some() && captured == current
}

/// Please perform color matching based on the theme settings. The changes made to the new watchers and themes will still be synchronized separately.
///
/// @author kongweiguang
fn agent_palette_update_required(applied_generation: Option<u64>, target_generation: u64) -> bool {
    applied_generation != Some(target_generation)
}

/// Only the actual Exited events in the registry that correspond to the same Agent and PTY should
/// be considered as race conditions during the reading of input context. Running conflicts, other
/// owners, or old PTYs cannot be resolved through active targets; real snapshot errors are also not
/// included in this clearance.
///
/// @author kongweiguang
fn agent_context_conflict_is_confirmed_exit(
    sessions: &[SessionInfo],
    owner: &SessionOwner,
    session_id: &SessionId,
) -> bool {
    sessions.iter().any(|session| {
        session.session_id == *session_id
            && session.owner == *owner
            && session.lifecycle == SessionLifecycle::Exited
    })
}

/// For the first frame, changes in generation and lifecycle notifications are read from the
/// registry. For regular output, only the canvas is retrieved to avoid searching the session word
/// by word. Color settings are only written when the watcher is bound for the first time or there
/// is a change in generation. The "NotFound" status is resolved to "Closed", while other errors are
/// reserved for the Agent panel. It is possible to exit normally between reading the list and input
/// context. Conflicts must be checked again using the same owner/PTY to prevent false reports of
/// operational issues.
///
/// @author kongweiguang
async fn read_agent_terminal_frame(
    sessions: Arc<dyn SessionService>,
    agent_session_id: AgentSessionId,
    session_id: SessionId,
    request: Option<RenderSnapshotRequest>,
    refresh_lifecycle: bool,
    palette: Option<TerminalPalette>,
) -> AppResult<AgentTerminalFrame> {
    let owner = SessionOwner::Agent { agent_session_id };
    let lifecycle = if refresh_lifecycle {
        Some(
            sessions
                .list(SessionFilter {
                    owner: Some(owner.clone()),
                    ..SessionFilter::default()
                })
                .await?
                .into_iter()
                .find(|session| session.session_id == session_id)
                .map_or(SessionLifecycle::Closed, |session| session.lifecycle),
        )
    } else {
        None
    };
    let mut frame = AgentTerminalFrame {
        lifecycle,
        snapshot: None,
        input_context: None,
        failure: None,
    };
    if lifecycle.is_some_and(|lifecycle| !agent_lifecycle_allows_snapshot(lifecycle)) {
        return Ok(frame);
    }
    if let Some(palette) = palette {
        match sessions.set_palette(session_id.clone(), palette).await {
            Ok(()) => {}
            Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                frame.lifecycle = Some(SessionLifecycle::Closed);
                return Ok(frame);
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(request) = request {
        match sessions.render_snapshot(session_id.clone(), request).await {
            Ok(snapshot) => frame.snapshot = Some(snapshot),
            Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                frame.lifecycle = Some(SessionLifecycle::Closed);
                return Ok(frame);
            }
            Err(error) => frame.failure = Some(error),
        }
    }
    if lifecycle.is_some_and(agent_lifecycle_allows_input) {
        match sessions.terminal_command_context(session_id.clone()).await {
            Ok(context) if context.session_id == session_id && context.owner == owner => {
                frame.input_context = Some(context);
            }
            Ok(_) => {
                frame.failure = Some(AppError::conflict("Agent 终端归属已变化，输入已停用"));
            }
            Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                frame.lifecycle = Some(SessionLifecycle::Closed);
            }
            Err(error) if error.public_code() == PublicErrorCode::Conflict => {
                let current = sessions
                    .list(SessionFilter {
                        owner: Some(owner.clone()),
                        ..SessionFilter::default()
                    })
                    .await;
                if current.as_ref().is_ok_and(|current| {
                    agent_context_conflict_is_confirmed_exit(current, &owner, &session_id)
                }) {
                    frame.lifecycle = Some(SessionLifecycle::Exited);
                } else {
                    frame.failure.get_or_insert(error);
                }
            }
            Err(error) => frame.failure = Some(error),
        }
    }
    Ok(frame)
}

impl RootView {
    /// The generation, Agent, and PTY identities must all match simultaneously. Late results cannot be used to find alternative targets.
    ///
    /// @author kongweiguang
    fn agent_terminal_watch_is_current(
        &self,
        generation: u64,
        agent_session_id: &AgentSessionId,
        session_id: &SessionId,
    ) -> bool {
        self.agent_watch_generation == generation
            && self.selected_agent_session_id.as_ref() == Some(agent_session_id)
            && self.agent_terminal_session_id.as_ref() == Some(session_id)
    }

    /// At the beginning of creation, only visible Agent tool panels and non-modal interfaces are accepted. The original focus and pane intentions are also recorded.
    ///
    /// @author kongweiguang
    pub(super) fn begin_agent_creation_focus_intent(
        &mut self,
        request_generation: u64,
        window: &Window,
        cx: &Context<Self>,
    ) {
        self.pending_agent_focus_intent = None;
        if !self.agent_focus_surface_available(window, cx, true) {
            return;
        }
        self.pending_agent_focus_intent = Some(PendingAgentFocusIntent {
            request_generation,
            pane_focus_generation: self.pane_focus_intent_generation,
            expected_focus: window.focused(cx),
            selected_agent_at_start: self.selected_agent_session_id.clone(),
            selected_terminal_at_start: self.agent_terminal_session_id.clone(),
            target: None,
        });
    }

    /// The newly created receipt only fills in the precise PTY for the same generation. The shared
    /// drawer focus does not indicate that the user has not navigated; it is necessary to check
    /// both the existing navigation generations simultaneously. If the handler is ready, the
    /// consumption path will be executed immediately, without re-binding the target.
    ///
    /// @author kongweiguang
    pub(super) fn complete_agent_creation_focus_intent(
        &mut self,
        request_generation: u64,
        agent_session_id: AgentSessionId,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let intent_is_current = self
            .pending_agent_focus_intent
            .as_ref()
            .is_some_and(|intent| intent.request_generation == request_generation);
        if !intent_is_current {
            return;
        }
        let original_focus = self
            .pending_agent_focus_intent
            .as_ref()
            .is_some_and(|intent| {
                agent_creation_focus_source_is_current(
                    intent.pane_focus_generation,
                    self.pane_focus_intent_generation,
                    intent.expected_focus == window.focused(cx),
                )
            });
        if !original_focus || !self.agent_focus_surface_available(window, cx, true) {
            self.pending_agent_focus_intent = None;
            return;
        }
        let target = (agent_session_id.clone(), session_id.clone());
        let conflicting_target = self
            .pending_agent_focus_intent
            .as_ref()
            .is_some_and(|intent| {
                intent
                    .target
                    .as_ref()
                    .is_some_and(|existing| existing != &target)
            });
        if conflicting_target {
            self.pending_agent_focus_intent = None;
            return;
        }
        let Some(intent) = self.pending_agent_focus_intent.as_mut() else {
            return;
        };
        intent.target = Some(target);
        let watch_generation = self.agent_watch_generation;
        self.try_consume_agent_creation_focus_intent(
            watch_generation,
            &agent_session_id,
            &session_id,
            window,
            cx,
        );
    }

    /// Failing or explicit cancellation only revokes the corresponding creation request. Late cancellations do not cancel subsequent focus intentions.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_agent_creation_focus_intent(&mut self, request_generation: u64) {
        if self
            .pending_agent_focus_intent
            .as_ref()
            .is_some_and(|intent| intent.request_generation == request_generation)
        {
            self.pending_agent_focus_intent = None;
        }
    }

    /// When an ordinary agent makes a selection, any unfinished focus requests will be canceled. Only those newly created agents that are marked as “Ready” and those with no available agents will be retained.
    ///
    /// @author kongweiguang
    pub(super) fn retain_agent_creation_focus_for_selection(
        &mut self,
        agent_session_id: Option<&AgentSessionId>,
        session_id: Option<&SessionId>,
    ) {
        let selection_matches_intent =
            self.pending_agent_focus_intent
                .as_ref()
                .is_some_and(|intent| {
                    agent_creation_selection_matches(intent, agent_session_id, session_id)
                });
        if !selection_matches_intent {
            self.pending_agent_focus_intent = None;
        }
    }

    /// After the handler is installed or the Ready receipt is issued, only the Running watcher of
    /// the exact owner/PTY will be consumed. Subsequent navigation under shared focus will also
    /// result in requests being invalidated. Blur, hide, and modal actions will still be rejected
    /// according to the existing gate rules. Users who have left the panel due to late receipts
    /// will not be able to resume their activities.
    ///
    /// @author kongweiguang
    pub(super) fn try_consume_agent_creation_focus_intent(
        &mut self,
        watch_generation: u64,
        agent_session_id: &AgentSessionId,
        session_id: &SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(intent) = self.pending_agent_focus_intent.as_ref().cloned() else {
            return;
        };
        if !self.agent_focus_surface_available(window, cx, true)
            || !agent_creation_focus_source_is_current(
                intent.pane_focus_generation,
                self.pane_focus_intent_generation,
                intent.expected_focus == window.focused(cx),
            )
        {
            self.pending_agent_focus_intent = None;
            return;
        }
        let Some(target) = intent.target.as_ref() else {
            return;
        };
        if target.0 != *agent_session_id || target.1 != *session_id {
            return;
        }
        if !self.agent_terminal_watch_is_current(watch_generation, agent_session_id, session_id) {
            return;
        }
        if self.agent_terminal_lifecycle != Some(SessionLifecycle::Running) {
            if self.agent_terminal_lifecycle.is_some() {
                self.pending_agent_focus_intent = None;
            }
            return;
        }
        let Some(registration) = self.pane_input_handlers.get(session_id) else {
            return;
        };
        if !agent_creation_focus_binding_matches(
            target,
            agent_session_id,
            session_id,
            &registration.binding,
        ) {
            self.pending_agent_focus_intent = None;
            return;
        }
        let handler = registration.entity.clone();
        self.pending_agent_focus_intent = None;
        self.focus_agent_terminal(handler, window, cx);
    }

    /// The automatic creation of focus requires the window to remain active. When exiting, only the
    /// focus within the window is changed, not the OS window itself. Therefore, the focus can be
    /// accurately restored to the original Agent in the background. The tool panel must be truly
    /// visible; modal, prompt, closing intentions, and shutdown states all block this process.
    /// Projection queries may refresh the layout cache, resulting in variable borrowing situations.
    ///
    /// @author kongweiguang
    fn agent_focus_surface_available(
        &mut self,
        window: &Window,
        cx: &Context<Self>,
        require_active_window: bool,
    ) -> bool {
        (!require_active_window || window.is_window_active())
            && self.agent_tool_panel_is_visible()
            && !self.host_shutdown_requested
            && !super::logical_input_modal_blocked(
                self.connections_modal_is_active() || self.connection_prompt_modal_open,
                self.snippet_editor_modal_open,
                self.root_confirmation_owner.is_some()
                    || self.split_target_picker.read(cx).is_open()
                    || window.has_active_prompt(),
                self.pending_quit_intent.is_some() || self.quit_ready_intent.is_some(),
            )
    }

    /// The PTY watcher has reported errors or canceled the creation of new focus requests during certain states. No intentions are retained for subsequent processing by other handlers.
    ///
    /// @author kongweiguang
    fn clear_agent_creation_focus_for_terminal(&mut self, session_id: &SessionId) {
        if self
            .pending_agent_focus_intent
            .as_ref()
            .is_some_and(|intent| {
                intent
                    .target
                    .as_ref()
                    .is_some_and(|(_, target_session_id)| target_session_id == session_id)
            })
        {
            self.pending_agent_focus_intent = None;
        }
    }

    /// When the watcher encounters an explicit failure, it only cancels the request to establish a focus with the agent involved. This does not affect the status of other terminals or agents.
    ///
    /// @author kongweiguang
    fn clear_agent_creation_focus_for_agent(&mut self, agent_session_id: &AgentSessionId) {
        if self
            .pending_agent_focus_intent
            .as_ref()
            .is_some_and(|intent| {
                intent
                    .target
                    .as_ref()
                    .is_some_and(|(target_agent_id, _)| target_agent_id == agent_session_id)
            })
        {
            self.pending_agent_focus_intent = None;
        }
    }

    /// Errors in the running state are attributed to the specific Agent; the central workspace does not handle failure notifications from other sessions.
    ///
    /// @author kongweiguang
    pub(super) fn report_agent_terminal_failure(
        &mut self,
        agent_session_id: &AgentSessionId,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if self.selected_agent_session_id.as_ref() != Some(agent_session_id) {
            return;
        }
        self.clear_agent_creation_focus_for_agent(agent_session_id);
        if let Some(panel) = self.agents_panel.as_ref() {
            panel.update(cx, |panel, cx| {
                panel.report_terminal_failure(agent_session_id, message, cx);
            });
        }
    }

    /// The rejection of input/output operations is separated from the watcher's read failures; only
    /// a genuine exit confirmation can resolve the race condition. Error codes are retained instead
    /// of matching localized strings, so issues like Unknown errors or infrastructure failures
    /// cannot be successfully resolved.
    ///
    /// @author kongweiguang
    pub(super) fn report_agent_terminal_operation_failure(
        &mut self,
        agent_session_id: &AgentSessionId,
        error: &AppError,
        cx: &mut Context<Self>,
    ) {
        if self.selected_agent_session_id.as_ref() != Some(agent_session_id) {
            return;
        }
        if let Some(panel) = self.agents_panel.as_ref() {
            panel.update(cx, |panel, cx| {
                panel.report_terminal_operation_failure(
                    agent_session_id,
                    error.public_code(),
                    error.public_message().into(),
                    cx,
                );
            });
        }
    }

    /// At the end, only the last readable snapshot and the read-only view binding are retained. The
    /// input and pending commands are canceled. No blur or resizing operations are performed on
    /// inputs that have already exited the PTY state. Only when there is an exact Agent/PTY binding
    /// still in focus, will the window be returned to the compact host or workspace. Session
    /// re-binding is not performed. The historical read-only state is used to check the physical
    /// focus, preventing the focus from remaining on invalid input entities after the handler is
    /// discarded.
    ///
    /// @author kongweiguang
    fn complete_agent_terminal_watch(
        &mut self,
        lifecycle: SessionLifecycle,
        agent_session_id: &AgentSessionId,
        session_id: &SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let exact_binding_is_current = self.selected_agent_session_id.as_ref()
            == Some(agent_session_id)
            && self.agent_terminal_session_id.as_ref() == Some(session_id)
            && self
                .pane_input_handlers
                .get(session_id)
                .is_some_and(|registration| {
                    agent_creation_focus_binding_matches(
                        &(agent_session_id.clone(), session_id.clone()),
                        agent_session_id,
                        session_id,
                        &registration.binding,
                    )
                });
        let terminal_focus_is_current = exact_binding_is_current
            && self
                .pane_input_handlers
                .get(session_id)
                .is_some_and(|registration| {
                    registration
                        .entity
                        .read(cx)
                        .focus_handle()
                        .is_focused(window)
                });
        let focus_surface_available =
            terminal_focus_is_current && self.agent_focus_surface_available(window, cx, false);
        let compact_drawer_contains_focus = terminal_focus_is_current
            && self
                .compact_drawer_focus_handle
                .contains_focused(window, cx);
        let focus_return = agent_terminal_exit_focus_return_target(
            lifecycle,
            exact_binding_is_current,
            terminal_focus_is_current,
            focus_surface_available,
            compact_drawer_contains_focus,
        );

        self.agent_terminal_lifecycle = Some(lifecycle);
        self.agent_needs_snapshot = false;
        self.clear_agent_creation_focus_for_terminal(session_id);
        if lifecycle_retains_terminal_history(lifecycle) {
            self.retire_pane_input_handler_for_history(session_id, None, window, cx);
        } else {
            self.invalidate_pane_input_handler(session_id, cx);
        }
        self.pending_agent_resizes.remove(session_id);
        self.pending_key_commits
            .retain(|pending| &pending.session_id != session_id);
        self.focused_agent_terminal = false;
        if self.reported_focus_session.as_ref() == Some(session_id) {
            self.reported_focus_session = None;
        }
        if let Some(panel) = self.agents_panel.as_ref() {
            panel.update(cx, |panel, cx| panel.refresh(cx));
        }
        match focus_return {
            Some(AgentTerminalExitFocusReturnTarget::CompactDrawer) => {
                window.focus(&self.compact_drawer_focus_handle, cx);
            }
            Some(AgentTerminalExitFocusReturnTarget::Workspace) => {
                window.focus(&self.focus_handle, cx);
            }
            None => {}
        }
        cx.notify();
    }

    /// Choose to replace only the subscription and canvas projections. Folding, reshowing, and normal tab switching do not require restarting the CLI or modifying any bindings.
    ///
    /// @author kongweiguang
    pub(super) fn select_agent_terminal(
        &mut self,
        agent_session_id: Option<AgentSessionId>,
        session_id: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_agent_session_id == agent_session_id
            && self.agent_terminal_session_id == session_id
        {
            return;
        }
        self.agent_watch_cancellation.cancel();
        self.agent_watch_cancellation = CancellationToken::new();
        self.agent_watch_generation = self.agent_watch_generation.wrapping_add(1);
        if let Some(previous) = self.agent_terminal_session_id.clone() {
            self.invalidate_pane_input_handler(&previous, cx);
            self.pending_agent_resizes.remove(&previous);
        }
        if let Some(tools) = self.agent_terminal_tools.as_ref() {
            self.terminal_tools_runtime.cancel_source(tools.entity_id());
        }
        self.selected_agent_session_id = agent_session_id;
        self.agent_terminal_session_id = session_id.clone();
        self.agent_terminal_snapshot = None;
        self.agent_terminal_size = None;
        self.agent_terminal_lifecycle = None;
        self.agent_needs_snapshot = false;
        self.focused_agent_terminal = false;
        self.right_dock_collapsed = false;
        self.pending_key_commits.clear();
        if let Some(tools) = self.agent_terminal_tools.as_ref() {
            self.configure_terminal_tools(tools, session_id.clone(), window, cx);
        }
        self.refresh_context_panel_projection(cx);
        self.set_reported_focus_session(self.focused_terminal_session_id(), cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        self.refresh_commands_session(cx);
        if let (Some(agent_session_id), Some(session_id)) =
            (self.selected_agent_session_id.clone(), session_id)
        {
            self.agent_needs_snapshot = true;
            self.start_agent_terminal_watch(agent_session_id, session_id, cx);
        }
        cx.notify();
    }

    /// Subscribe to and synchronize the current palette first; the final state is updated back to
    /// the corresponding window thread, so that the parent focus is restored only when the old
    /// agent is still focused. Exited only retains the snapshot subscription; closes, fails, and
    /// other non-running stops are not retained. Search and recheck follows the newly accepted new
    /// grid; the copy mode resumes cross-page actions after confirmation in the same binding.
    /// Canvas reading depends on whether the panel is mounted; window blur affects only the focus
    /// and associated tools, without interrupting the terminal output projection.
    ///
    /// @author kongweiguang
    fn start_agent_terminal_watch(
        &mut self,
        agent_session_id: AgentSessionId,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        let generation = self.agent_watch_generation;
        let cancellation = self.agent_watch_cancellation.clone();
        let services = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let subscribe_services = services.clone();
            let subscribe_id = session_id.clone();
            let subscribed = executor
                .run(move |_| async move { subscribe_services.subscribe(subscribe_id).await })
                .await;
            let mut subscription = match subscribed {
                Ok(subscription) => subscription,
                Err(error) => {
                    let window_root = this.clone();
                    let _ = cx.update_window(window_handle, move |_, window, app| {
                        let _ = window_root.update(app, |root, cx| {
                            if !root.agent_terminal_watch_is_current(
                                generation,
                                &agent_session_id,
                                &session_id,
                            ) {
                                return;
                            }
                            if error.public_code() == PublicErrorCode::NotFound {
                                root.complete_agent_terminal_watch(
                                    SessionLifecycle::Closed,
                                    &agent_session_id,
                                    &session_id,
                                    window,
                                    cx,
                                );
                            } else {
                                root.report_agent_terminal_failure(
                                    &agent_session_id,
                                    error.public_message().into(),
                                    cx,
                                );
                            }
                        });
                    });
                    return;
                }
            };
            let mut refresh_lifecycle = true;
            let mut request = this
                .update(cx, |root, _| {
                    root.plugin_tools
                        .projected_tool_visible(ToolRailToolId::AgentLauncher)
                        .then(RenderSnapshotRequest::default)
                })
                .ok()
                .flatten();
            let mut applied_palette_generation = None;
            loop {
                if refresh_lifecycle || request.is_some() {
                    let (palette_target, selection_target) = match this.update(cx, |root, cx| {
                        root.agent_terminal_watch_is_current(
                            generation,
                            &agent_session_id,
                            &session_id,
                        )
                        .then(|| {
                            (
                                AgentTerminalPaletteTarget {
                                    palette: root.current_terminal_palette(),
                                    generation: root.palette_update_generation,
                                },
                                // Freeze the acknowledgment level at the time when this frame is read, to prevent new ACKs from being received after the watcher delays in canceling the read operation.
                                super::terminal_tools_runtime::selection_reconcile_target(
                                    root,
                                    root.agent_terminal_tools.as_ref(),
                                    &session_id,
                                    cx,
                                ),
                            )
                        })
                    }) {
                        Ok(Some(target)) => target,
                        _ => return,
                    };
                    let apply_palette = agent_palette_update_required(
                        applied_palette_generation,
                        palette_target.generation,
                    );
                    let frame_services = services.clone();
                    let frame_agent = agent_session_id.clone();
                    let frame_id = session_id.clone();
                    let frame_projection_generation = request.as_ref().and_then(|_| {
                        this.update(cx, |root, _| {
                            root.plugin_tools
                                .visible_projection_generation(ToolRailToolId::AgentLauncher)
                        })
                        .ok()
                        .flatten()
                    });
                    let frame_request = request
                        .take()
                        .filter(|_| frame_projection_generation.is_some());
                    let frame_palette = apply_palette.then_some(palette_target.palette);
                    let frame = executor
                        .run(move |_| async move {
                            read_agent_terminal_frame(
                                frame_services,
                                frame_agent,
                                frame_id,
                                frame_request,
                                refresh_lifecycle || apply_palette,
                                frame_palette,
                            )
                            .await
                        })
                        .await;
                    let palette_applied = apply_palette && frame.is_ok();
                    let snapshot_palette_matches = frame
                        .as_ref()
                        .ok()
                        .and_then(|frame| frame.snapshot.as_ref())
                        .map(|snapshot| snapshot.palette == palette_target.palette);
                    let input_context = frame
                        .as_ref()
                        .ok()
                        .and_then(|frame| frame.input_context.clone());
                    let frame_failed = matches!(&frame, Ok(frame) if frame.failure.is_some());
                    let frame_root = this.clone();
                    let progress = cx
                        .update_window(window_handle, |_, window, app| {
                            frame_root.update(app, |root, cx| {
                                match agent_frame_acceptance(
                                    root.agent_terminal_watch_is_current(
                                        generation,
                                        &agent_session_id,
                                        &session_id,
                                    ),
                                    palette_target.generation,
                                    root.palette_update_generation,
                                    snapshot_palette_matches,
                                ) {
                                    AgentFrameAcceptance::StopStaleWatch => {
                                        return AgentWatchProgress::Stop;
                                    }
                                    AgentFrameAcceptance::RetryWithCurrentPalette => {
                                        root.agent_needs_snapshot = true;
                                        cx.notify();
                                        return AgentWatchProgress::RetryWithCurrentPalette;
                                    }
                                    AgentFrameAcceptance::Accept => {}
                                }
                                if palette_applied {
                                    applied_palette_generation = Some(palette_target.generation);
                                }
                                match frame {
                                    Ok(frame) => {
                                        if let Some(snapshot) = frame.snapshot {
                                            if !agent_snapshot_projection_is_current(
                                                frame_projection_generation,
                                                root.plugin_tools.visible_projection_generation(
                                                    ToolRailToolId::AgentLauncher,
                                                ),
                                            ) {
                                                root.agent_needs_snapshot = true;
                                            } else if root.agent_terminal_snapshot.as_ref().is_none_or(
                                                |current| snapshot.revision >= current.revision,
                                            ) {
                                            let view_grid_changed = root
                                                .agent_terminal_snapshot
                                                .as_ref()
                                                .is_none_or(|current| {
                                                    current.size != snapshot.size
                                                        || current.grid_epoch != snapshot.grid_epoch
                                                });
                                            let snapshot_has_selection = snapshot.selection.is_some();
                                            root.agent_terminal_size = Some(snapshot.size);
                                            root.agent_terminal_snapshot = Some(snapshot);
                                            if let Some(binding) = root.terminal_view_bindings.get(&session_id).cloned() {
                                                root.resume_keyboard_copy_after_snapshot(&binding, cx);
                                            }
                                            root.agent_needs_snapshot = false;
                                            root.sync_agent_pane_snapshot_effects(&session_id, cx);
                                            super::terminal_tools_runtime::reconcile_confirmed_selection_after_snapshot(
                                                root,
                                                selection_target.as_ref(),
                                                true,
                                                snapshot_has_selection,
                                                cx,
                                            );
                                            if view_grid_changed {
                                                root.refresh_open_terminal_search_for_view_revision(
                                                    &session_id,
                                                    cx,
                                                );
                                            }
                                            }
                                        }
                                        if let Some(lifecycle) = frame.lifecycle {
                                            let previous_lifecycle = root.agent_terminal_lifecycle;
                                            root.agent_terminal_lifecycle = Some(lifecycle);
                                            if lifecycle != SessionLifecycle::Running {
                                                if lifecycle != SessionLifecycle::Exited
                                                    || previous_lifecycle
                                                        != Some(SessionLifecycle::Exited)
                                                {
                                                    root.complete_agent_terminal_watch(
                                                        lifecycle,
                                                        &agent_session_id,
                                                        &session_id,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            } else if frame.input_context.is_none() {
                                                root.clear_agent_creation_focus_for_terminal(
                                                    &session_id,
                                                );
                                                root.invalidate_pane_input_handler(&session_id, cx);
                                                root.pane_input_binding_failures
                                                    .insert(session_id.clone());
                                            }
                                        }
                                        if let Some(error) = frame.failure {
                                            root.report_agent_terminal_failure(
                                                &agent_session_id,
                                                error.public_message().into(),
                                                cx,
                                            );
                                        }
                                        if root.agent_terminal_lifecycle.is_none_or(|lifecycle| {
                                            !agent_lifecycle_allows_snapshot(lifecycle)
                                        }) || frame_failed
                                        {
                                            return AgentWatchProgress::Stop;
                                        }
                                    }
                                    Err(error) => {
                                        root.report_agent_terminal_failure(
                                            &agent_session_id,
                                            error.public_message().into(),
                                            cx,
                                        );
                                        cx.notify();
                                        return AgentWatchProgress::Stop;
                                    }
                                }
                                root.request_agent_snapshot(cx);
                                if root
                                    .plugin_tools
                                    .projected_tool_active(ToolRailToolId::AgentLauncher)
                                    && preferences::interaction_policy(root).is_some_and(|policy| {
                                        policy.command_block_rail_visible(true)
                                    })
                                    && let Some(tools) = root.agent_terminal_tools.clone()
                                {
                                    command_blocks::refresh_from_event(
                                        root,
                                        tools,
                                        session_id.clone(),
                                        cx,
                                    );
                                }
                                cx.notify();
                                AgentWatchProgress::Continue
                            })
                        })
                        .ok()
                        .and_then(|progress| progress.ok())
                        .unwrap_or(AgentWatchProgress::Stop);
                    match progress {
                        AgentWatchProgress::Stop => return,
                        AgentWatchProgress::RetryWithCurrentPalette => {
                            applied_palette_generation = None;
                            refresh_lifecycle = true;
                            request = this
                                .update(cx, |root, _| {
                                    root.plugin_tools
                                        .projected_tool_visible(ToolRailToolId::AgentLauncher)
                                        .then(RenderSnapshotRequest::default)
                                })
                                .ok()
                                .flatten();
                            continue;
                        }
                        AgentWatchProgress::Continue => {}
                    }
                    if let Some(context) = input_context {
                        let window_root = this.clone();
                        let window_agent = agent_session_id.clone();
                        let window_session = session_id.clone();
                        let _ = cx.update_window(window_handle, move |_, window, app| {
                            let _ = window_root.update(app, |root, cx| {
                                if root.agent_terminal_watch_is_current(
                                    generation,
                                    &window_agent,
                                    &window_session,
                                ) && root.agent_terminal_lifecycle
                                    == Some(SessionLifecycle::Running)
                                {
                                    let binding = UiSessionBinding {
                                        session_id: context.session_id.clone(),
                                        owner: context.owner.clone(),
                                        session_generation: context.session_generation,
                                    };
                                    root.install_pane_input_handler(binding, context, window, cx);
                                    root.try_consume_agent_creation_focus_intent(
                                        generation,
                                        &window_agent,
                                        &window_session,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        });
                    }
                }
                let receive_cancellation = cancellation.clone();
                let received = executor
                    .run(move |_| async move {
                        let change = subscription.recv(&receive_cancellation).await;
                        Ok((subscription, change))
                    })
                    .await;
                let (next_subscription, change) = match received {
                    Ok(received) => received,
                    Err(error) => {
                        let _ = this.update(cx, |root, cx| {
                            if root.agent_terminal_watch_is_current(
                                generation,
                                &agent_session_id,
                                &session_id,
                            ) {
                                root.report_agent_terminal_failure(
                                    &agent_session_id,
                                    error.public_message().into(),
                                    cx,
                                );
                            }
                        });
                        return;
                    }
                };
                subscription = next_subscription;
                let change = match change {
                    Ok(Some(change)) => change,
                    Err(_) if cancellation.is_cancelled() => return,
                    Err(error) => {
                        let _ = this.update(cx, |root, cx| {
                            if root.agent_terminal_watch_is_current(
                                generation,
                                &agent_session_id,
                                &session_id,
                            ) {
                                root.report_agent_terminal_failure(
                                    &agent_session_id,
                                    error.public_message().into(),
                                    cx,
                                );
                            }
                        });
                        return;
                    }
                    Ok(None) => {
                        let window_root = this.clone();
                        let _ = cx.update_window(window_handle, move |_, window, app| {
                            let _ = window_root.update(app, |root, cx| {
                                if root.agent_terminal_watch_is_current(
                                    generation,
                                    &agent_session_id,
                                    &session_id,
                                ) {
                                    root.complete_agent_terminal_watch(
                                        SessionLifecycle::Closed,
                                        &agent_session_id,
                                        &session_id,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        });
                        return;
                    }
                };
                if change.kind == SessionChangeKind::Closed {
                    let window_root = this.clone();
                    let _ = cx.update_window(window_handle, move |_, window, app| {
                        let _ = window_root.update(app, |root, cx| {
                            if root.agent_terminal_watch_is_current(
                                generation,
                                &agent_session_id,
                                &session_id,
                            ) {
                                root.complete_agent_terminal_watch(
                                    SessionLifecycle::Closed,
                                    &agent_session_id,
                                    &session_id,
                                    window,
                                    cx,
                                );
                            }
                        });
                    });
                    return;
                }
                refresh_lifecycle = change.kind == SessionChangeKind::Lifecycle;
                request = match this.update(cx, |root, _| {
                    if !root.agent_terminal_watch_is_current(
                        generation,
                        &agent_session_id,
                        &session_id,
                    ) {
                        return None;
                    }
                    root.agent_needs_snapshot = true;
                    Some(root.plugin_tools.projected_tool_visible(ToolRailToolId::AgentLauncher).then(|| {
                        let current = root.agent_terminal_snapshot.as_ref();
                        RenderSnapshotRequest {
                            since_revision: current.map(|snapshot| snapshot.revision),
                        }
                    }))
                }) {
                    Ok(Some(request)) => request,
                    _ => return,
                };
            }
        })
        .detach();
    }

    /// It can be seen that the canvas still attempts to retrieve dirty frames even when there is a
    /// blur. The results must still match the generation, theme, and watcher. The NotFound state is
    /// resolved by closing the corresponding window and resetting the focus. Dirty markers are
    /// retained if the colors remain the same within the same generation. These markers are updated
    /// by the subscribed color changes, preventing immediate retries due to render notifications.
    /// After accepting a new grid, the current search is rechecked, and the copy mode is also
    /// restored. The resize ACK does not use the old size coordinates.
    ///
    /// @author kongweiguang
    pub(super) fn request_agent_snapshot(&mut self, cx: &mut Context<Self>) {
        let (Some(agent_session_id), Some(session_id)) = (
            self.selected_agent_session_id.clone(),
            self.agent_terminal_session_id.clone(),
        ) else {
            return;
        };
        if !self.agent_needs_snapshot
            || self
                .agent_terminal_lifecycle
                .is_none_or(|lifecycle| !agent_lifecycle_allows_snapshot(lifecycle))
        {
            return;
        }
        let Some(projection_generation) = self
            .plugin_tools
            .visible_projection_generation(ToolRailToolId::AgentLauncher)
        else {
            return;
        };
        self.agent_needs_snapshot = false;
        let palette_target = AgentTerminalPaletteTarget {
            palette: self.current_terminal_palette(),
            generation: self.palette_update_generation,
        };
        let generation = self.agent_watch_generation;
        let request = self
            .agent_terminal_snapshot
            .as_ref()
            .map(|snapshot| RenderSnapshotRequest {
                since_revision: Some(snapshot.revision),
            })
            .unwrap_or_default();
        // Freeze the water level before spawning: Any choices made after this step cannot be undone due to the incorrect results obtained during this process.
        let selection_target = super::terminal_tools_runtime::selection_reconcile_target(
            self,
            self.agent_terminal_tools.as_ref(),
            &session_id,
            cx,
        );
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let render_id = session_id.clone();
            let result = executor
                .run(move |_| async move { sessions.render_snapshot(render_id, request).await })
                .await;
            let snapshot_palette_matches = result
                .as_ref()
                .ok()
                .map(|snapshot| snapshot.palette == palette_target.palette);
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    let watch_is_current = root.agent_terminal_watch_is_current(
                        generation,
                        &agent_session_id,
                        &session_id,
                    ) && root
                        .agent_terminal_lifecycle
                        .is_some_and(agent_lifecycle_allows_snapshot);
                    match agent_frame_acceptance(
                        watch_is_current,
                        palette_target.generation,
                        root.palette_update_generation,
                        snapshot_palette_matches,
                    ) {
                        AgentFrameAcceptance::StopStaleWatch => return,
                        AgentFrameAcceptance::RetryWithCurrentPalette => {
                            root.agent_needs_snapshot = true;
                            // A change in generation means that the Root has been moved to another topic, and the current frame is scheduled again. The old palette of the same generation will be refreshed by the subscription event of set_palette.
                            if palette_target.generation != root.palette_update_generation {
                                cx.notify();
                            }
                            return;
                        }
                        AgentFrameAcceptance::Accept => {}
                    }
                    if result.is_ok()
                        && !agent_snapshot_projection_is_current(
                            Some(projection_generation),
                            root.plugin_tools
                                .visible_projection_generation(ToolRailToolId::AgentLauncher),
                        )
                    {
                        root.agent_needs_snapshot = true;
                        root.request_agent_snapshot(cx);
                        return;
                    }
                    match result {
                        Ok(snapshot)
                            if root
                                .agent_terminal_snapshot
                                .as_ref()
                                .is_none_or(|current| snapshot.revision >= current.revision) =>
                        {
                            let view_grid_changed =
                                root.agent_terminal_snapshot.as_ref().is_none_or(|current| {
                                    current.size != snapshot.size
                                        || current.grid_epoch != snapshot.grid_epoch
                                });
                            let snapshot_has_selection = snapshot.selection.is_some();
                            root.agent_terminal_size = Some(snapshot.size);
                            root.agent_terminal_snapshot = Some(snapshot);
                            if let Some(binding) = root.terminal_view_bindings.get(&session_id).cloned() {
                                root.resume_keyboard_copy_after_snapshot(&binding, cx);
                            }
                            root.sync_agent_pane_snapshot_effects(&session_id, cx);
                            super::terminal_tools_runtime::reconcile_confirmed_selection_after_snapshot(
                                root,
                                selection_target.as_ref(),
                                true,
                                snapshot_has_selection,
                                cx,
                            );
                            if view_grid_changed {
                                root.refresh_open_terminal_search_for_view_revision(
                                    &session_id,
                                    cx,
                                );
                            }
                        }
                        Ok(_) => {}
                        Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                            root.complete_agent_terminal_watch(
                                SessionLifecycle::Closed,
                                &agent_session_id,
                                &session_id,
                                window,
                                cx,
                            );
                        }
                        Err(error) => {
                            root.agent_needs_snapshot = true;
                            root.report_agent_terminal_failure(
                                &agent_session_id,
                                error.public_message().into(),
                                cx,
                            );
                            return;
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentTerminalExitFocusReturnTarget {
    CompactDrawer,
    Workspace,
}

/// The focus will only be reverted to the parent level when the Agent PTY is still truly focused
/// and the panel is available in the same final state. Old watchers who have exited cannot take
/// over the focus. The background operation of Window::focus only updates the focus within the
/// window, without activating the OS window. The compact drawer retains its escape/shortcut
/// receivers.
///
/// @author kongweiguang
fn agent_terminal_exit_focus_return_target(
    lifecycle: SessionLifecycle,
    exact_binding_is_current: bool,
    terminal_focus_is_current: bool,
    focus_surface_available: bool,
    compact_drawer_contains_focus: bool,
) -> Option<AgentTerminalExitFocusReturnTarget> {
    if !matches!(
        lifecycle,
        SessionLifecycle::Exited | SessionLifecycle::Closed | SessionLifecycle::Failed
    ) || !exact_binding_is_current
        || !terminal_focus_is_current
        || !focus_surface_available
    {
        return None;
    }
    Some(if compact_drawer_contains_focus {
        AgentTerminalExitFocusReturnTarget::CompactDrawer
    } else {
        AgentTerminalExitFocusReturnTarget::Workspace
    })
}

/// Compact hosts and tools reuse the same physical handle, so equal focus cannot replace the user's navigation generation; both conditions must be met simultaneously.
///
/// @author kongweiguang
fn agent_creation_focus_source_is_current(
    requested_generation: u64,
    current_generation: u64,
    focus_unchanged: bool,
) -> bool {
    requested_generation == current_generation && focus_unchanged
}

#[cfg(test)]
#[path = "../../tests/unit/root_agent_terminal.rs"]
mod tests;
