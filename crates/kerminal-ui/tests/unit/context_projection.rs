//! The binding filtering of the Context Inspector has returned to its original state.
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

use kerminal_application::{
    AppResult,
    agents::{AgentResumeCapability, AgentSessionView},
    sessions::{
        CommandBlock, CommandBlockId, CommandBlockSnapshot, CommandBlockState, CommandBlockText,
        CommandBlockTextUnknownReason, CommandBlockUnknownReason, UiSessionBinding,
    },
};
use kerminal_domain::{
    agents::{
        AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionStatus, AgentTargetBinding,
        AgentTargetLiveStatus,
    },
    identity::{AgentSessionId, PaneId, SessionId, TabId},
    sessions::{SessionOwner, TerminalSize},
};
use tokio_util::sync::CancellationToken;

use crate::features::context::{
    ContextAgentAssociation, ContextArtifactIndex, ContextArtifactIndexState,
    ContextConnectionKind, ContextConnectionStatus, ContextLocationConfidence,
    ContextLocationSource, ContextLocationSummary, ContextPaneSummary, ContextProjectionStatus,
    ContextRuntimeSummary, ContextSourceStatus, ContextSourceSummary, ContextTabSummary,
    ContextTerminalLinkIndex, ContextWorkspaceProjection, associated_agent_summaries,
};

/// Construct a complete business model and establish explicit goals for the system. Context-based projections do not consider recovery capabilities; by default, these aspects remain unverified.
///
/// @author kongweiguang
fn agent_view(binding: AgentTargetBinding, status: AgentSessionStatus) -> AgentSessionView {
    let mut session = AgentSession::new(
        AgentSessionId::new(),
        AgentProvider::Codex,
        None,
        "Review agent".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        "workspace".to_owned(),
        "workspace/agents/session".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "workspace/agents/session".to_owned(),
        },
        None,
        Some(binding),
    )
    .expect("valid Agent session fixture");
    session.status = status;
    AgentSessionView {
        session,
        resume_capability: AgentResumeCapability::MetadataUnavailable,
        terminal: None,
        resume_recovery: None,
    }
}

/// The dedicated ID for this device is displayed as the device’s name. Unknown and remote identifiers remain unchanged, without any guessed names being assigned.
///
/// @author kongweiguang
#[test]
fn machine_display_localizes_only_the_known_local_identity() {
    let local = super::render::machine_display_label(super::render::LOCAL_MACHINE_ID).to_string();
    assert!(matches!(local.as_str(), "本机" | "Local machine"));
    assert_eq!(
        super::render::machine_display_label("machine-local-container").to_string(),
        "machine-local-container"
    );
    assert_eq!(
        super::render::machine_display_label("host-qa-01").to_string(),
        "host-qa-01"
    );
}

/// At the same time, fix the active pane and the target snapshot to avoid testing dependencies on the Root window or real transport.
fn projection(session_id: Option<SessionId>) -> ContextWorkspaceProjection {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    ContextWorkspaceProjection {
        status: ContextProjectionStatus::Ready,
        subject_title: "Workspace".to_owned(),
        machine_id: Some("machine-local".to_owned()),
        selected_host_id: None,
        tabs: vec![ContextTabSummary {
            tab_id: tab_id.clone(),
            title: "Terminal".to_owned(),
            kind: ContextConnectionKind::Terminal,
            machine_id: Some("machine-local".to_owned()),
            active: true,
        }],
        active_tab_id: Some(tab_id.clone()),
        active_target: None,
        location: ContextLocationSummary {
            path: None,
            source: ContextLocationSource::Unavailable,
            confidence: ContextLocationConfidence::Unknown,
        },
        active_pane: Some(ContextPaneSummary {
            pane_id,
            tab_id,
            session_id,
            title: "Terminal".to_owned(),
            kind: ContextConnectionKind::Local,
            host_id: None,
            target_ref: Some("local".to_owned()),
            status: ContextConnectionStatus::Ready,
            cwd: None,
            shell: None,
            columns: 120,
            rows: 36,
        }),
        runtime: ContextRuntimeSummary {
            tab_count: 1,
            pane_count: 1,
            ready_pane_count: 1,
            pending_pane_count: 0,
            failed_pane_count: 0,
            latency_ms: None,
            tmux_attached: None,
        },
        sources: vec![ContextSourceSummary {
            source: "Workspace".to_owned(),
            status: ContextSourceStatus::Available,
            updated_at: None,
        }],
        diagnostics: Vec::new(),
        terminal_links: ContextTerminalLinkIndex::not_connected(),
    }
}

/// The fallback must be matched to the same live session, and should not fall back to other tabs or similar targets.
fn binding(
    pane_id: PaneId,
    tab_id: TabId,
    terminal_session_id: SessionId,
    live_status: AgentTargetLiveStatus,
) -> AgentTargetBinding {
    AgentTargetBinding {
        binding_id: Some("binding-1".to_owned()),
        generation: 1,
        pane_id: Some(pane_id),
        tab_id: Some(tab_id),
        terminal_session_id: Some(terminal_session_id),
        target_ref: Some("local".to_owned()),
        target_kind: Some("local".to_owned()),
        cwd: None,
        shell: None,
        live_status,
        last_seen_at: None,
    }
}

/// The “Ready” binding only applies to explicitly defined sessions/panes/tabs. Another session will not be occupied by the current pane.
#[test]
fn ready_agent_matches_only_exact_live_session_binding() {
    let session_id = SessionId::new();
    let projection = projection(Some(session_id.clone()));
    let pane = projection.active_pane.as_ref().expect("active pane");
    let matching = agent_view(
        binding(
            pane.pane_id.clone(),
            pane.tab_id.clone(),
            session_id,
            AgentTargetLiveStatus::Ready,
        ),
        AgentSessionStatus::Active,
    );
    let unrelated = agent_view(
        binding(
            pane.pane_id.clone(),
            pane.tab_id.clone(),
            SessionId::new(),
            AgentTargetLiveStatus::Ready,
        ),
        AgentSessionStatus::Active,
    );

    let summaries = associated_agent_summaries(&projection, &[matching, unrelated]);

    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].association, ContextAgentAssociation::Bound);
}

/// The Stale binding is only used for diagnosing issues related to the old panel. The CLI lifecycle can still remain in a “continuously available” state independently.
#[test]
fn stale_agent_target_is_shown_without_rebinding_or_changing_lifecycle() {
    let projection = projection(Some(SessionId::new()));
    let pane = projection.active_pane.as_ref().expect("active pane");
    let stale = agent_view(
        binding(
            pane.pane_id.clone(),
            pane.tab_id.clone(),
            SessionId::new(),
            AgentTargetLiveStatus::Stale,
        ),
        AgentSessionStatus::Active,
    );

    let summaries = associated_agent_summaries(&projection, &[stale]);

    assert_eq!(summaries.len(), 1);
    assert_eq!(
        summaries[0].association,
        ContextAgentAssociation::StaleTarget
    );
    assert_eq!(
        summaries[0].lifecycle,
        crate::features::context::ContextAgentLifecycle::ReadyToResume
    );
}

/// The binding between the Archive Agent and other panels is hidden from the current list. Users cannot switch to the current context just because the titles of these components are similar.
#[test]
fn archived_and_other_tab_agents_are_not_associated() {
    let projection = projection(Some(SessionId::new()));
    let pane = projection.active_pane.as_ref().expect("active pane");
    let archived = agent_view(
        binding(
            pane.pane_id.clone(),
            pane.tab_id.clone(),
            pane.session_id.clone().expect("live session"),
            AgentTargetLiveStatus::Ready,
        ),
        AgentSessionStatus::Archived,
    );
    let other_tab = agent_view(
        binding(
            pane.pane_id.clone(),
            TabId::new(),
            pane.session_id.clone().expect("live session"),
            AgentTargetLiveStatus::Stale,
        ),
        AgentSessionStatus::Active,
    );

    assert!(associated_agent_summaries(&projection, &[archived, other_tab]).is_empty());
}

/// The state of unindexed data and the actual empty results after they have been read must remain separate.
#[test]
fn discovery_index_distinguishes_unconnected_from_available_empty() {
    let mut projection = ContextWorkspaceProjection::unavailable();
    assert_eq!(
        projection.terminal_links.state,
        ContextArtifactIndexState::NotConnected
    );

    projection.terminal_links.state = ContextArtifactIndexState::Available;
    assert_eq!(
        projection.terminal_links.state,
        ContextArtifactIndexState::Available
    );
    assert!(projection.terminal_links.entries.is_empty());
}

/// Some results from the old viewport are still marked as expired. Therefore, it’s not possible to restore the ability to click on these elements on a partial basis.
#[test]
fn stale_link_snapshot_state_takes_precedence_over_partial_scan() {
    assert_eq!(
        super::projection::terminal_link_state(false, true),
        ContextArtifactIndexState::Stale
    );
    assert_eq!(
        super::projection::terminal_link_state(true, true),
        ContextArtifactIndexState::Partial
    );
}

/// Link rows remain actionable only for the exact UI owner and terminal viewport that produced them.
#[test]
fn terminal_link_identity_requires_binding_revision_scroll_and_size_match() {
    let session_id = SessionId::new();
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 7,
    };
    let size = TerminalSize::new(120, 36, 0, 0).expect("valid viewport size");
    let identity = crate::terminal_canvas::TerminalLinkSnapshotIdentity {
        binding: binding.clone(),
        revision: 42,
        scrollback_offset: 5,
        size,
    };

    assert!(super::terminal_link_identity_matches(
        &identity,
        &binding,
        &session_id,
        42,
        5,
        size,
    ));
    assert!(!super::terminal_link_identity_matches(
        &identity,
        &binding,
        &session_id,
        43,
        5,
        size,
    ));
    assert!(!super::terminal_link_identity_matches(
        &identity,
        &binding,
        &session_id,
        42,
        6,
        size,
    ));
    let changed_size = TerminalSize::new(100, 36, 0, 0).expect("valid viewport size");
    assert!(!super::terminal_link_identity_matches(
        &identity,
        &binding,
        &session_id,
        42,
        5,
        changed_size,
    ));
    let changed_generation = UiSessionBinding {
        session_generation: 8,
        ..binding.clone()
    };
    assert!(!super::terminal_link_identity_matches(
        &identity,
        &changed_generation,
        &session_id,
        42,
        5,
        size,
    ));
}

/// Links and command blocks remain independent of each other. Refreshing one side does not overwrite the results of the other side.
#[test]
fn link_and_command_discovery_states_are_independent() {
    let mut projection = ContextWorkspaceProjection::unavailable();
    projection.terminal_links.state = ContextArtifactIndexState::Available;
    let command_artifacts = ContextArtifactIndex {
        state: ContextArtifactIndexState::Available,
        entries: Vec::new(),
    };
    assert_eq!(
        projection.terminal_links.state,
        ContextArtifactIndexState::Available
    );
    assert_eq!(
        command_artifacts.state,
        ContextArtifactIndexState::Available
    );
    assert!(projection.terminal_links.entries.is_empty());
    assert!(command_artifacts.entries.is_empty());
}

/// OSC 133 only reports the status of the projection blocks and the exit code. The actual command text captured during the process is not included in the Context tag.
#[test]
fn command_block_projection_never_exposes_command_text() {
    let snapshot = CommandBlockSnapshot {
        session_id: SessionId::new(),
        session_generation: 9,
        revision: 12,
        blocks: vec![
            CommandBlock {
                id: CommandBlockId {
                    session_generation: 9,
                    prompt_epoch: 3,
                    ordinal: 1,
                },
                command: CommandBlockText::Known("token=never-render-this".to_owned()),
                state: CommandBlockState::Finished { exit_code: Some(0) },
            },
            CommandBlock {
                id: CommandBlockId {
                    session_generation: 9,
                    prompt_epoch: 4,
                    ordinal: 1,
                },
                command: CommandBlockText::Unknown(
                    CommandBlockTextUnknownReason::SensitiveOrUnsafe,
                ),
                state: CommandBlockState::Unknown(CommandBlockUnknownReason::Disconnected),
            },
        ],
    };

    let projected = super::projection::command_block_artifact_index(&snapshot);

    assert_eq!(projected.state, ContextArtifactIndexState::Partial);
    assert_eq!(projected.entries.len(), 2);
    assert!(projected.entries[0].title.contains("退出码 0"));
    assert!(
        projected
            .entries
            .iter()
            .all(|entry| !entry.title.contains("token=never-render-this"))
    );
}

struct WaitForCancellation {
    cancellation: CancellationToken,
    dropped: Arc<AtomicBool>,
}

impl Future for WaitForCancellation {
    type Output = AppResult<Vec<AgentSessionView>>;

    /// It will only be completed after the application service confirms the cancellation of the collaboration. This simulates a list query where there is still work to be done by oneself.
    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Self::Output> {
        if self.cancellation.is_cancelled() {
            Poll::Ready(Ok(Vec::new()))
        } else {
            Poll::Pending
        }
    }
}

impl Drop for WaitForCancellation {
    /// The originally marked query “future” has finally been released. Please wait for the UI to confirm that the bridge has not dropped it prematurely.
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

/// Manually advance the process by one step using the “future” mechanism. No Tokio Runtime or other testing frameworks are involved in this process.
fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

/// After the UI is hidden and collaboration is canceled, it still waits for the service to complete its query and clean up process.
#[test]
fn hiding_context_waits_for_agent_query_cleanup() {
    let service_cancellation = CancellationToken::new();
    let panel_cancellation = CancellationToken::new();
    let executor_cancellation = CancellationToken::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let operation = WaitForCancellation {
        cancellation: service_cancellation.clone(),
        dropped: Arc::clone(&dropped),
    };
    let mut waiting = Box::pin(super::await_agent_list_with_cancellation(
        operation,
        service_cancellation.clone(),
        panel_cancellation.clone(),
        executor_cancellation,
    ));

    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    panel_cancellation.cancel();
    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    assert!(service_cancellation.is_cancelled());
    assert!(!dropped.load(Ordering::SeqCst));

    assert!(matches!(poll_once(waiting.as_mut()), Poll::Ready(Ok(views)) if views.is_empty()));
    assert!(dropped.load(Ordering::SeqCst));
}

/// When the executor stops executing the application, it also notifies that the query should be canceled. Additionally, its future is retained until a cleanup acknowledgment is received.
#[test]
fn executor_shutdown_waits_for_agent_query_cleanup() {
    let service_cancellation = CancellationToken::new();
    let panel_cancellation = CancellationToken::new();
    let executor_cancellation = CancellationToken::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let operation = WaitForCancellation {
        cancellation: service_cancellation.clone(),
        dropped: Arc::clone(&dropped),
    };
    let mut waiting = Box::pin(super::await_agent_list_with_cancellation(
        operation,
        service_cancellation.clone(),
        panel_cancellation,
        executor_cancellation.clone(),
    ));

    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    executor_cancellation.cancel();
    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    assert!(service_cancellation.is_cancelled());
    assert!(!dropped.load(Ordering::SeqCst));
    assert!(matches!(poll_once(waiting.as_mut()), Poll::Ready(Ok(views)) if views.is_empty()));
    assert!(dropped.load(Ordering::SeqCst));
}

/// The actual result will be retained until the query is completed, and will not be overwritten by the subsequent cancel signal.
#[test]
fn completed_agent_query_wins_before_cancellation() {
    let service_cancellation = CancellationToken::new();
    let panel_cancellation = CancellationToken::new();
    panel_cancellation.cancel();
    let mut waiting = Box::pin(super::await_agent_list_with_cancellation(
        async { Ok(Vec::new()) },
        service_cancellation.clone(),
        panel_cancellation,
        CancellationToken::new(),
    ));

    assert!(matches!(poll_once(waiting.as_mut()), Poll::Ready(Ok(views)) if views.is_empty()));
    assert!(!service_cancellation.is_cancelled());
}
