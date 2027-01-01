//! The read-only entities and refresh lifecycle of the workspace Context inspector.
//!
//! @author kongweiguang

use std::{future::Future, sync::Arc, task::Poll, time::Duration};

use gpui_kit::{Context, EventEmitter, IntoElement, Render, Window};
use kerminal_application::{
    ApplicationTaskExecutor,
    agents::{AgentService, AgentSessionView},
    sessions::{CommandBlockSnapshot, SessionService},
};
use kerminal_domain::identity::{AgentSessionId, SessionId};
use tokio_util::sync::CancellationToken;

mod projection;
pub(crate) mod rdp;
mod render;

pub use projection::{
    ContextAgentAssociation, ContextAgentLifecycle, ContextAgentSummary, ContextArtifactCategory,
    ContextArtifactIndex, ContextArtifactIndexState, ContextArtifactSummary, ContextConnectionKind,
    ContextConnectionStatus, ContextDiagnosticSeverity, ContextDiagnosticSummary,
    ContextLocationConfidence, ContextLocationSource, ContextLocationSummary,
    ContextNavigationTarget, ContextPaneSummary, ContextProjectionStatus, ContextRuntimeSummary,
    ContextSourceStatus, ContextSourceSummary, ContextTabSummary, ContextTargetSummary,
};

pub(crate) use projection::{
    ContextRdpProjection, ContextTerminalLinkIndex, ContextWorkspaceProjection,
    associated_agent_summaries,
};

pub(crate) use projection::terminal_link_identity_matches;

use projection::command_block_artifact_index;

const AGENT_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// The actual reading status of the agent list; failures will not be marked as “no associated sessions”.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContextAgentIndexState {
    Unavailable,
    Loading,
    Fresh,
    Failed,
}

/// The read-only panel indicates that the intention is to restore the Root state. Changing the target will not result in any changes being written to or re-binding the Agent’s preferred target.
#[derive(Clone, Eq, PartialEq)]
pub(crate) enum ContextPanelEvent {
    Navigate(ContextNavigationTarget),
    OpenLink {
        identity: crate::terminal_canvas::TerminalLinkSnapshotIdentity,
        candidate_id: crate::terminal_canvas::TerminalLinkCandidateId,
    },
}

/// The Context panel consumes the actual business list and immutable workspace projections. It does not hold any connection or terminal resources.
pub(crate) struct ContextPanel {
    agents: Option<Arc<dyn AgentService>>,
    sessions: Option<Arc<dyn SessionService>>,
    executor: ApplicationTaskExecutor,
    projection: ContextWorkspaceProjection,
    command_artifacts: ContextArtifactIndex,
    agent_views: Vec<AgentSessionView>,
    agent_state: ContextAgentIndexState,
    selected_agent_id: Option<AgentSessionId>,
    active: bool,
    refresh_generation: u64,
    refresh_cancellation: Option<CancellationToken>,
    artifact_session_id: Option<SessionId>,
    artifact_generation: u64,
    artifact_cancellation: Option<CancellationToken>,
    collapsed_sections: std::collections::BTreeSet<ContextSection>,
}

/// The panel only supports fixing the inspector’s layout; it does not maintain generic form states for each field.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ContextSection {
    Target,
    Workspace,
    Location,
    Resources,
    Agent,
    Discoveries,
}

impl EventEmitter<ContextPanelEvent> for ContextPanel {}

impl Drop for ContextPanel {
    /// When the entity is destroyed, the watcher is canceled. The subscription will wait for a while, and the supervised applications continue to wait for coordination to complete.
    fn drop(&mut self) {
        self.cancel_refresh();
        self.cancel_artifact_watch();
    }
}

impl ContextPanel {
    /// The application agent is injected along with the executor for querying and sharing data. Its initial state is set to “unloaded”, meaning that it does not trigger any background polling processes.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        agents: Option<Arc<dyn AgentService>>,
        executor: ApplicationTaskExecutor,
    ) -> Self {
        Self {
            agent_state: if agents.is_some() {
                ContextAgentIndexState::Loading
            } else {
                ContextAgentIndexState::Unavailable
            },
            agents,
            sessions: None,
            executor,
            projection: ContextWorkspaceProjection::unavailable(),
            command_artifacts: ContextArtifactIndex::not_connected(),
            agent_views: Vec::new(),
            active: false,
            selected_agent_id: None,
            refresh_generation: 0,
            refresh_cancellation: None,
            artifact_session_id: None,
            artifact_generation: 0,
            artifact_cancellation: None,
            collapsed_sections: Default::default(),
        }
    }

    /// Use the same SessionService to retrieve the detailed summary of the restricted OSC 133 for the active session. No access to the terminal’s actual content is required.
    ///
    /// @author kongweiguang
    pub(crate) fn with_sessions(mut self, sessions: Arc<dyn SessionService>) -> Self {
        self.sessions = Some(sessions);
        self.reset_command_artifacts();
        self
    }

    /// Provide read-only access to the snapshot for the host, to avoid repeatedly waking up the inspector with unchanged projections.
    ///
    /// @author kongweiguang
    pub(crate) fn projection(&self) -> &ContextWorkspaceProjection {
        &self.projection
    }

    /// The Root transmits the snapshot of the same workspace; the normal Tab switch only updates the inspector projection, without changing the Agent binding.
    ///
    /// @author kongweiguang
    pub(crate) fn set_projection(
        &mut self,
        projection: ContextWorkspaceProjection,
        cx: &mut Context<Self>,
    ) {
        let previous_session_id = self.artifact_session_id.clone();
        let next_session_id = projection
            .active_pane
            .as_ref()
            .and_then(|pane| pane.session_id.clone());
        self.projection = projection;
        if previous_session_id != next_session_id {
            self.cancel_artifact_watch();
            self.artifact_session_id = next_session_id;
            self.reset_command_artifacts();
            if self.active {
                self.start_artifact_watch(cx);
            }
        }
        cx.notify();
    }

    /// The Root field in the right rail represents the Agent identity that is currently selected. Changes made in the regular tab will not override this selection or its target binding.
    ///
    /// @author kongweiguang
    pub(crate) fn set_selected_agent(
        &mut self,
        agent_session_id: Option<AgentSessionId>,
        cx: &mut Context<Self>,
    ) {
        if self.selected_agent_id == agent_session_id {
            return;
        }
        self.selected_agent_id = agent_session_id;
        if self.active {
            self.start_refresh_loop(cx);
        } else {
            cx.notify();
        }
    }

    /// The agent and terminal summaries are refreshed only when they are visible in the context. After hiding them, both types of tasks are canceled, and any late results are discarded.
    ///
    /// @author kongweiguang
    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            self.start_refresh_loop(cx);
            self.start_artifact_watch(cx);
        } else {
            self.cancel_refresh();
            self.cancel_artifact_watch();
            if self.artifact_session_id.is_some()
                && matches!(
                    &self.command_artifacts.state,
                    ContextArtifactIndexState::Available | ContextArtifactIndexState::Partial
                )
            {
                self.command_artifacts.state = ContextArtifactIndexState::Stale;
            }
            cx.notify();
        }
    }

    /// Only when the panel is active will the agent be refreshed, and an OSC summary for the current session will be generated. When the panel is hidden, no background scanning will occur.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        self.start_refresh_loop(cx);
        self.start_artifact_watch(cx);
    }

    /// Folding or unfolding a single fixed partition does not affect the background services or their refresh cycles.
    pub(super) fn toggle_section(&mut self, section: ContextSection, cx: &mut Context<Self>) {
        if !self.collapsed_sections.remove(&section) {
            self.collapsed_sections.insert(section);
        }
        cx.notify();
    }

    /// Only the actual list of AgentServices can be marked as “Fresh”. Those that are not installed or have failed will not be displayed as a successful result.
    pub(super) fn agent_index_state(&self) -> &ContextAgentIndexState {
        &self.agent_state
    }

    /// Fallback to the associated session based on the current target identity, and never revert to other Agents from unrelated tabs or invalid sessions.
    pub(super) fn associated_agents(&self) -> Vec<ContextAgentSummary> {
        associated_agent_summaries(&self.projection, &self.agent_views)
    }

    /// Read the current service snapshot using the stable ID provided by Root. Do not use the first item in the list to replace the invalid selection.
    ///
    /// @author kongweiguang
    pub(super) fn selected_agent(&self) -> Option<&AgentSessionView> {
        if !matches!(&self.agent_state, ContextAgentIndexState::Fresh) {
            return None;
        }
        let id = self.selected_agent_id.as_ref()?;
        self.agent_views
            .iter()
            .find(|view| &view.session.agent_session_id == id)
    }

    /// The status of each partition is only explicitly displayed by the user. By default, the entire context is shown to preserve the information density provided by the previous version of the inspector.
    pub(super) fn section_collapsed(&self, section: ContextSection) -> bool {
        self.collapsed_sections.contains(&section)
    }

    /// The new round of queries cancels the old requests, and the old results are blocked from overwriting the targets in the newly switched workspace.
    fn start_refresh_loop(&mut self, cx: &mut Context<Self>) {
        self.cancel_refresh();
        let Some(agents) = self.agents.clone() else {
            self.agent_state = ContextAgentIndexState::Unavailable;
            cx.notify();
            return;
        };

        self.refresh_generation = self.refresh_generation.wrapping_add(1).max(1);
        let generation = self.refresh_generation;
        let panel_cancellation = CancellationToken::new();
        self.refresh_cancellation = Some(panel_cancellation.clone());
        let executor = self.executor.clone();
        let repeat = self.active;
        self.agent_state = ContextAgentIndexState::Loading;
        cx.notify();

        cx.spawn(async move |this, cx| {
            loop {
                let request_cancellation = CancellationToken::new();
                let service_cancellation = request_cancellation.clone();
                let panel_cancellation = panel_cancellation.clone();
                let request_agents = Arc::clone(&agents);
                let result = executor
                    .run(move |executor_cancellation| async move {
                        await_agent_list_with_cancellation(
                            request_agents.list(service_cancellation.clone()),
                            request_cancellation,
                            panel_cancellation,
                            executor_cancellation,
                        )
                        .await
                    })
                    .await;
                let should_continue = this
                    .update(cx, |panel, cx| {
                        if panel.refresh_generation != generation || !panel.active && repeat {
                            return false;
                        }
                        panel.apply_agent_result(result, cx);
                        panel.active && repeat
                    })
                    .unwrap_or(false);
                if !should_continue {
                    break;
                }

                cx.background_executor().timer(AGENT_REFRESH_INTERVAL).await;
                let still_current = this
                    .update(cx, |panel, _| {
                        panel.refresh_generation == generation && panel.active
                    })
                    .unwrap_or(false);
                if !still_current {
                    break;
                }
            }
        })
        .detach();
    }

    /// Cancel will only send the collaboration token and invalidate the current generation; the use case “future” will still be managed by the shared executor.
    fn cancel_refresh(&mut self) {
        self.refresh_generation = self.refresh_generation.wrapping_add(1).max(1);
        if let Some(cancellation) = self.refresh_cancellation.take() {
            cancellation.cancel();
        }
    }

    /// Reset to the loading, unavailable, or not-connected state that matches the actual wiring situation.
    ///
    /// @author kongweiguang
    fn reset_command_artifacts(&mut self) {
        self.command_artifacts = if self.sessions.is_none() {
            projection::ContextArtifactIndex::not_connected()
        } else if self.artifact_session_id.is_some() {
            projection::ContextArtifactIndex {
                state: ContextArtifactIndexState::Loading,
                entries: Vec::new(),
            }
        } else {
            projection::ContextArtifactIndex {
                state: ContextArtifactIndexState::Unavailable,
                entries: Vec::new(),
            }
        };
    }

    /// Cancel the OSC subscription for the old session; separate the generation from the agent list to avoid overlapping between the two sources.
    ///
    /// @author kongweiguang
    fn cancel_artifact_watch(&mut self) {
        self.artifact_generation = self.artifact_generation.wrapping_add(1).max(1);
        if let Some(cancellation) = self.artifact_cancellation.take() {
            cancellation.cancel();
        }
    }

    /// For the captured sessions, subscribe first and then read the snapshot. The event only triggers a reread; there is no switch to another tab or fallback to other sessions.
    ///
    /// @author kongweiguang
    fn start_artifact_watch(&mut self, cx: &mut Context<Self>) {
        self.cancel_artifact_watch();
        if !self.active {
            return;
        }
        let (Some(sessions), Some(session_id)) = (
            self.sessions.clone(),
            self.projection
                .active_pane
                .as_ref()
                .and_then(|pane| pane.session_id.clone()),
        ) else {
            self.reset_command_artifacts();
            cx.notify();
            return;
        };

        self.artifact_session_id = Some(session_id.clone());
        self.reset_command_artifacts();
        self.artifact_generation = self.artifact_generation.wrapping_add(1).max(1);
        let generation = self.artifact_generation;
        let panel_cancellation = CancellationToken::new();
        self.artifact_cancellation = Some(panel_cancellation.clone());
        let executor = self.executor.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let subscription_sessions = Arc::clone(&sessions);
            let subscription_session_id = session_id.clone();
            let mut subscription = match executor
                .run(move |_| async move {
                    subscription_sessions
                        .subscribe(subscription_session_id)
                        .await
                })
                .await
            {
                Ok(subscription) => subscription,
                Err(_) => {
                    this.update(cx, |panel, cx| {
                        panel.apply_artifact_error(generation, &session_id, cx);
                    })
                    .ok();
                    return;
                }
            };
            if panel_cancellation.is_cancelled() {
                return;
            }

            loop {
                let query_sessions = Arc::clone(&sessions);
                let query_session_id = session_id.clone();
                let query_panel_cancellation = panel_cancellation.clone();
                let result = executor
                    .run(move |executor_cancellation| async move {
                        let service_cancellation = CancellationToken::new();
                        let operation_cancellation = service_cancellation.clone();
                        let operation = query_sessions
                            .command_block_snapshot(query_session_id, &operation_cancellation);
                        await_with_cooperative_cancellation(
                            operation,
                            service_cancellation,
                            query_panel_cancellation,
                            executor_cancellation,
                        )
                        .await
                    })
                    .await;

                let should_continue = this
                    .update(cx, |panel, cx| {
                        if panel.artifact_generation != generation
                            || panel.artifact_session_id.as_ref() != Some(&session_id)
                            || !panel.active
                        {
                            return false;
                        }
                        match result {
                            Ok(snapshot) if snapshot.session_id.as_str() == session_id.as_str() => {
                                panel.apply_command_block_snapshot(snapshot, cx)
                            }
                            Ok(_) => panel.apply_artifact_error(generation, &session_id, cx),
                            Err(_) => panel.apply_artifact_error(generation, &session_id, cx),
                        }
                        panel.active && panel.artifact_generation == generation
                    })
                    .unwrap_or(false);
                if !should_continue {
                    break;
                }

                // Resizing/title does not change the command block. Ignoring irrelevant notifications prevents repeated reading of snapshots due to frequent layout operations.
                let should_read_again = loop {
                    match subscription.recv(&panel_cancellation).await {
                        Ok(Some(change))
                            if matches!(
                                change.kind,
                                kerminal_application::sessions::SessionChangeKind::Output
                                    | kerminal_application::sessions::SessionChangeKind::Lifecycle
                                    | kerminal_application::sessions::SessionChangeKind::Closed
                            ) =>
                        {
                            break true;
                        }
                        Ok(Some(_)) => continue,
                        Ok(None) | Err(_) => break false,
                    }
                };
                if !should_read_again {
                    break;
                }
            }
        })
        .detach();
    }

    /// Replace authoritative snapshots with discovery items that only contain security status information. Do not retain the command text or error details.
    ///
    /// @author kongweiguang
    fn apply_command_block_snapshot(
        &mut self,
        snapshot: CommandBlockSnapshot,
        cx: &mut Context<Self>,
    ) {
        self.command_artifacts = command_block_artifact_index(&snapshot);
        cx.notify();
    }

    /// If the query fails, only unavailable results will be displayed. This helps prevent false positives due to missing permissions, disconnected connections, or other issues.
    ///
    /// @author kongweiguang
    fn apply_artifact_error(
        &mut self,
        generation: u64,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.artifact_generation != generation
            || self.artifact_session_id.as_ref() != Some(session_id)
        {
            return;
        }
        self.command_artifacts = projection::ContextArtifactIndex {
            state: ContextArtifactIndexState::Unavailable,
            entries: Vec::new(),
        };
        cx.notify();
    }

    /// Only the actual list of errors or safe and public errors will be saved. Failed calls will not be disguised as being related to any agents.
    fn apply_agent_result(
        &mut self,
        result: kerminal_application::AppResult<Vec<AgentSessionView>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(views) => {
                self.agent_views = views;
                self.agent_state = ContextAgentIndexState::Fresh;
            }
            Err(_) => self.agent_state = ContextAgentIndexState::Failed,
        }
        cx.notify();
    }
}

impl Render for ContextPanel {
    /// The theme tokens support both light-colored and dark-colored styles, as well as custom styles. All displayed content includes only security-related metadata.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_panel(window, cx)
    }
}

/// Combine the panel hiding with the application exit cancel request, while continuing to wait for the read-only query response to complete.
///
/// @author kongweiguang
async fn await_agent_list_with_cancellation<F>(
    operation: F,
    service_cancellation: CancellationToken,
    panel_cancellation: CancellationToken,
    executor_cancellation: CancellationToken,
) -> kerminal_application::AppResult<Vec<AgentSessionView>>
where
    F: Future<Output = kerminal_application::AppResult<Vec<AgentSessionView>>> + Send,
{
    await_with_cooperative_cancellation(
        operation,
        service_cancellation,
        panel_cancellation,
        executor_cancellation,
    )
    .await
}

/// After the cancel is notified, the original future will still be polled until it completes cleaning up and returns the actual result.
///
/// @author kongweiguang
async fn await_with_cooperative_cancellation<T, F>(
    operation: F,
    service_cancellation: CancellationToken,
    panel_cancellation: CancellationToken,
    executor_cancellation: CancellationToken,
) -> T
where
    F: Future<Output = T> + Send,
{
    let mut operation = Box::pin(operation);
    let mut panel_cancelled = Box::pin(panel_cancellation.cancelled_owned());
    let mut executor_cancelled = Box::pin(executor_cancellation.cancelled_owned());
    let mut cancellation_sent = false;

    std::future::poll_fn(|context| {
        if let Poll::Ready(result) = operation.as_mut().poll(context) {
            return Poll::Ready(result);
        }
        if !cancellation_sent
            && (panel_cancelled.as_mut().poll(context).is_ready()
                || executor_cancelled.as_mut().poll(context).is_ready())
        {
            cancellation_sent = true;
            service_cancellation.cancel();
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
#[path = "../../../tests/unit/context_projection.rs"]
mod tests;
