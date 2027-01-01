//! Theme-generation and watcher-ownership regression for the Agent terminal first frame.
//!
//! @author kongweiguang

use super::*;

/// While unfocused the visible canvas still accepts this generation's snapshot; after hiding or remounting, stale projection results must not be committed.
///
/// @author kongweiguang
#[test]
fn agent_snapshot_requires_the_same_visible_projection_regardless_of_window_focus() {
    use crate::plugins::tools::{PluginTools, ToolContext, ToolProjection};

    let tool = ToolRailToolId::AgentLauncher;
    let mut tools = PluginTools::default();
    let mut projection = ToolProjection {
        context: ToolContext::default(),
        visible: vec![tool],
        window_active: true,
    };
    tools.stage_projection(projection.clone());
    let foreground = tools.visible_projection_generation(tool);
    assert!(agent_snapshot_projection_is_current(foreground, foreground));

    projection.window_active = false;
    tools.stage_projection(projection.clone());
    let background = tools.visible_projection_generation(tool);
    assert!(!tools.projected_tool_active(tool));
    assert!(!agent_snapshot_projection_is_current(
        foreground, background
    ));
    assert!(agent_snapshot_projection_is_current(background, background));

    projection.visible.clear();
    tools.stage_projection(projection.clone());
    let hidden = tools.visible_projection_generation(tool);
    assert_eq!(hidden, None);
    assert!(!agent_snapshot_projection_is_current(background, hidden));

    projection.visible.push(tool);
    tools.stage_projection(projection);
    let remounted = tools.visible_projection_generation(tool);
    assert!(agent_snapshot_projection_is_current(remounted, remounted));
    assert!(!agent_snapshot_projection_is_current(background, remounted));
}

/// When the user switches compact tool or host, a late Ready must not cross the advanced navigation generation even if the shared handle is unchanged.
///
/// @author kongweiguang
#[test]
fn creation_focus_rejects_compact_navigation_with_unchanged_shared_handle() {
    assert!(agent_creation_focus_source_is_current(7, 7, true));
    assert!(!agent_creation_focus_source_is_current(7, 8, true));
    assert!(!agent_creation_focus_source_is_current(7, 7, false));
    assert!(!agent_creation_focus_source_is_current(7, 8, false));
}

/// Agent terminal state only returns focus to the parent host when still owned by the exact old PTY; other navigation, modals, and non-terminal states never steal focus.
///
/// @author kongweiguang
#[test]
fn exited_agent_returns_focus_only_to_the_current_parent_surface() {
    assert_eq!(
        agent_terminal_exit_focus_return_target(SessionLifecycle::Exited, true, true, true, true,),
        Some(AgentTerminalExitFocusReturnTarget::CompactDrawer)
    );
    assert_eq!(
        agent_terminal_exit_focus_return_target(SessionLifecycle::Closed, true, true, true, false,),
        Some(AgentTerminalExitFocusReturnTarget::Workspace)
    );
    assert_eq!(
        agent_terminal_exit_focus_return_target(SessionLifecycle::Failed, true, true, true, false,),
        Some(AgentTerminalExitFocusReturnTarget::Workspace)
    );
    for lifecycle in [
        SessionLifecycle::Starting,
        SessionLifecycle::Running,
        SessionLifecycle::Closing,
    ] {
        assert_eq!(
            agent_terminal_exit_focus_return_target(lifecycle, true, true, true, true),
            None
        );
    }
    assert_eq!(
        agent_terminal_exit_focus_return_target(SessionLifecycle::Exited, false, true, true, true),
        None
    );
    assert_eq!(
        agent_terminal_exit_focus_return_target(SessionLifecycle::Exited, true, false, true, true),
        None
    );
    assert_eq!(
        agent_terminal_exit_focus_return_target(SessionLifecycle::Exited, true, true, false, true),
        None
    );
}

/// Close-race reconciliation only accepts Exited with the same owner/PTY; run conflicts, other Agents, and stale sessions must not be swallowed.
///
/// @author kongweiguang
#[test]
fn input_context_conflict_needs_exact_agent_and_terminal_exit() {
    use kerminal_core::model::sessions::{LocalSessionTarget, SessionTarget, TerminalSize};
    use std::{collections::BTreeMap, ffi::OsString};

    let session_id = SessionId::new();
    let owner = SessionOwner::Agent {
        agent_session_id: AgentSessionId::new(),
    };
    let mut session = SessionInfo {
        session_id: session_id.clone(),
        owner: owner.clone(),
        target: SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("local-test-echo"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        size: TerminalSize::default(),
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    };
    assert!(!agent_context_conflict_is_confirmed_exit(
        std::slice::from_ref(&session),
        &owner,
        &session_id
    ));
    session.lifecycle = SessionLifecycle::Exited;
    assert!(agent_context_conflict_is_confirmed_exit(
        std::slice::from_ref(&session),
        &owner,
        &session_id
    ));
    assert!(!agent_context_conflict_is_confirmed_exit(
        std::slice::from_ref(&session),
        &owner,
        &SessionId::new()
    ));
    session.owner = SessionOwner::Agent {
        agent_session_id: AgentSessionId::new(),
    };
    assert!(!agent_context_conflict_is_confirmed_exit(
        std::slice::from_ref(&session),
        &owner,
        &session_id
    ));
    assert!(!agent_context_conflict_is_confirmed_exit(
        &[],
        &owner,
        &session_id
    ));
}

/// Root only lets the fixed binding matching the requested Agent/PTY consume the focus intent, never diverting to other sessions or owners.
///
/// @author kongweiguang
#[test]
fn creation_focus_binding_requires_exact_agent_and_terminal() {
    let agent_session_id = AgentSessionId::new();
    let session_id = SessionId::new();
    let target = (agent_session_id.clone(), session_id.clone());
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner: SessionOwner::Agent {
            agent_session_id: agent_session_id.clone(),
        },
        session_generation: 4,
    };

    assert!(agent_creation_focus_binding_matches(
        &target,
        &agent_session_id,
        &session_id,
        &binding
    ));
    assert!(!agent_creation_focus_binding_matches(
        &target,
        &AgentSessionId::new(),
        &session_id,
        &binding
    ));
    assert!(!agent_creation_focus_binding_matches(
        &target,
        &agent_session_id,
        &SessionId::new(),
        &binding
    ));

    let wrong_owner = UiSessionBinding {
        owner: SessionOwner::Agent {
            agent_session_id: AgentSessionId::new(),
        },
        ..binding
    };
    assert!(!agent_creation_focus_binding_matches(
        &target,
        &agent_session_id,
        &session_id,
        &wrong_owner
    ));
}

/// Duplicate stale selection projections during async creation must not drop the focus intent; user switches or wrong targets after ready must be revoked.
///
/// @author kongweiguang
#[test]
fn creation_focus_ignores_replayed_baseline_selection_but_not_user_switches() {
    let baseline_agent = AgentSessionId::new();
    let baseline_terminal = SessionId::new();
    let intent = PendingAgentFocusIntent {
        request_generation: 7,
        pane_focus_generation: 3,
        expected_focus: None,
        selected_agent_at_start: Some(baseline_agent.clone()),
        selected_terminal_at_start: Some(baseline_terminal.clone()),
        target: None,
    };

    assert!(agent_creation_selection_matches(
        &intent,
        Some(&baseline_agent),
        Some(&baseline_terminal)
    ));
    assert!(!agent_creation_selection_matches(
        &intent,
        Some(&AgentSessionId::new()),
        Some(&baseline_terminal)
    ));

    let target_agent = AgentSessionId::new();
    let target_terminal = SessionId::new();
    let ready_intent = PendingAgentFocusIntent {
        target: Some((target_agent.clone(), target_terminal.clone())),
        ..intent
    };
    assert!(agent_creation_selection_matches(
        &ready_intent,
        Some(&target_agent),
        Some(&target_terminal)
    ));
    assert!(!agent_creation_selection_matches(
        &ready_intent,
        Some(&baseline_agent),
        Some(&baseline_terminal)
    ));
}

/// The first frame syncs colors; under a stable theme consecutive output frames sync once, and once more after the theme revision changes.
///
/// @author kongweiguang
#[test]
fn stable_output_frames_sync_palette_once_and_new_revision_resyncs() {
    assert!(agent_palette_update_required(None, 0));
    assert!(!agent_palette_update_required(Some(0), 0));
    assert!(agent_palette_update_required(Some(0), 1));

    let mut applied_generation = None;
    let mut writes = 0;
    for _ in 0..4 {
        if agent_palette_update_required(applied_generation, 3) {
            writes += 1;
            applied_generation = Some(3);
        }
    }
    assert_eq!(writes, 1);
}

/// When the theme changes during a read, the stale-generation snapshot must not commit; only a re-read with the new generation may enter the panel.
///
/// @author kongweiguang
#[test]
fn palette_change_during_frame_read_rejects_stale_snapshot_and_accepts_retry() {
    assert_eq!(
        agent_frame_acceptance(true, 4, 5, Some(true)),
        AgentFrameAcceptance::RetryWithCurrentPalette
    );
    assert_eq!(
        agent_frame_acceptance(true, 5, 5, Some(true)),
        AgentFrameAcceptance::Accept
    );
}

/// Even if the Root generation is unchanged, a snapshot still holding the old palette must be rewritten and re-read, preventing parallel stale updates overwriting the engine.
///
/// @author kongweiguang
#[test]
fn snapshot_with_stale_palette_retries_even_when_root_generation_matches() {
    assert_eq!(
        agent_frame_acceptance(true, 8, 8, Some(false)),
        AgentFrameAcceptance::RetryWithCurrentPalette
    );
}

/// After the Agent or PTY selection generation switches, old watchers are forbidden from publishing late frames even with identical colors.
///
/// @author kongweiguang
#[test]
fn changed_watch_owner_stops_before_palette_comparison() {
    assert_eq!(
        agent_frame_acceptance(false, 4, 4, None),
        AgentFrameAcceptance::StopStaleWatch
    );
    assert_eq!(
        agent_frame_acceptance(false, 4, 5, Some(false)),
        AgentFrameAcceptance::StopStaleWatch
    );
}

/// When neither theme nor watcher changed, the read snapshot may enter the Agent panel projection.
///
/// @author kongweiguang
#[test]
fn matching_watch_and_palette_revision_accept_frame() {
    assert!(agent_lifecycle_allows_snapshot(SessionLifecycle::Running));
    assert!(agent_lifecycle_allows_input(SessionLifecycle::Running));
    assert_eq!(
        agent_frame_acceptance(true, 7, 7, Some(true)),
        AgentFrameAcceptance::Accept
    );
}

/// Exited only permits refreshing the saved canvas; input stays disabled, avoiding rebuilding the PTY command context on recovery.
///
/// @author kongweiguang
#[test]
fn exited_keeps_snapshot_refresh_but_never_restores_input() {
    assert!(agent_lifecycle_allows_snapshot(SessionLifecycle::Exited));
    assert!(!agent_lifecycle_allows_input(SessionLifecycle::Exited));
    assert_eq!(
        agent_frame_acceptance(true, 9, 9, Some(true)),
        AgentFrameAcceptance::Accept
    );
}

/// Only Running is interactive; Closed, Failed, and transitional states neither refresh the canvas nor re-establish input.
///
/// @author kongweiguang
#[test]
fn non_running_non_exited_lifecycles_stop_snapshot_and_input() {
    for lifecycle in [
        SessionLifecycle::Starting,
        SessionLifecycle::Closing,
        SessionLifecycle::Closed,
        SessionLifecycle::Failed,
    ] {
        assert!(!agent_lifecycle_allows_snapshot(lifecycle));
        assert!(!agent_lifecycle_allows_input(lifecycle));
    }
}
