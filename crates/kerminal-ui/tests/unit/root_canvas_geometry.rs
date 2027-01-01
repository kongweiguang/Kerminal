//! Root Canvas resize only accepts a complete binding still matching the registered input Entity.
//!
//! @author kongweiguang

use super::*;
use crate::root::session_reconnect::SessionPanelObservation;
use kerminal_core::model::{
    identity::{AgentSessionId, PaneId, SessionId, TabId},
    sessions::{SessionLifecycle, SessionOwner, SessionTarget, TelnetSessionTarget, TerminalSize},
};
use kerminal_core::sessions::UiSessionBinding;
use kerminal_core::workspace::WorkspaceSessionTab;

/// Establishes a UI pane binding whose generation comes from the protected session context rather than current focus.
fn ui_binding(session: &str, tab: &str, pane: &str, generation: u64) -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::parse(session).expect("测试 session id 有效"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse(tab).expect("测试 tab id 有效"),
            pane_id: PaneId::parse(pane).expect("测试 pane id 有效"),
        },
        session_generation: generation,
    }
}

/// While a real close in the same tab still awaits ACK, an old deferred probe must not restore any closed pane even if generations still match.
///
/// @author kongweiguang
#[test]
fn pending_tab_close_blocks_deferred_probe_for_ready_and_unstarted_siblings() {
    let tab_id = TabId::new();
    let ready_pane = PaneId::new();
    let deferred_pane = PaneId::new();
    let layout = kerminal_core::model::workspace::TerminalLayoutNode::pane(ready_pane.clone())
        .split_pane(
            &ready_pane,
            deferred_pane.clone(),
            kerminal_core::model::workspace::SplitDirection::Horizontal,
            "mixed-probe".to_owned(),
            false,
        )
        .expect("both mixed-close panes belong to the typed layout");
    let operation = WorkspaceResourceOperation::CloseTab {
        operation_id: "close-mixed-tab".to_owned(),
        tab_id: tab_id.clone(),
        tab: Box::new(WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: "mixed".to_owned(),
            machine_id: "local".to_owned(),
            layout,
        }),
        pane_ids: vec![ready_pane.clone(), deferred_pane.clone()],
    };
    assert!(restore_probe_generation_matches(None, None));
    for pane_id in [&ready_pane, &deferred_pane] {
        assert!(restore_probe_is_owned_by_close(
            Some(&operation),
            &tab_id,
            pane_id
        ));
    }
    assert!(!restore_probe_is_owned_by_close(
        Some(&operation),
        &TabId::new(),
        &deferred_pane,
    ));
}

/// Single-pane close only blocks the original identity and must not freeze other not-yet-shown panes in the same tab.
///
/// @author kongweiguang
#[test]
fn pending_pane_close_blocks_only_its_exact_probe_identity() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let operation = WorkspaceResourceOperation::ClosePane {
        operation_id: "close-exact-pane".to_owned(),
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
    };
    assert!(restore_probe_is_owned_by_close(
        Some(&operation),
        &tab_id,
        &pane_id
    ));
    assert!(!restore_probe_is_owned_by_close(
        Some(&operation),
        &tab_id,
        &PaneId::new()
    ));
    assert!(!restore_probe_is_owned_by_close(None, &tab_id, &pane_id));
}

/// Constructs geometry events for a fixed UI pane or Agent owner.
fn request(binding: UiSessionBinding) -> CanvasResizeRequest {
    CanvasResizeRequest {
        binding,
        size: TerminalSize::new(120, 36, 960, 648).expect("测试尺寸有效"),
    }
}

/// Historical grid resize only accepts Exited/Failed UI panes from the current read-only binding.
///
/// @author kongweiguang
#[test]
fn history_resize_requires_exact_ended_view_binding() {
    let binding = ui_binding("session-a", "tab-a", "pane-a", 4);
    let observation = |lifecycle| SessionPanelObservation {
        binding: binding.clone(),
        target: SessionTarget::Telnet(TelnetSessionTarget {
            host: "localhost".to_owned(),
            port: 23,
        }),
        lifecycle,
    };

    for lifecycle in [SessionLifecycle::Exited, SessionLifecycle::Failed] {
        assert!(history_resize_binding_is_current(
            &binding,
            Some(&binding),
            Some(&observation(lifecycle)),
        ));
    }
    for lifecycle in [
        SessionLifecycle::Starting,
        SessionLifecycle::Running,
        SessionLifecycle::Closing,
        SessionLifecycle::Closed,
    ] {
        assert!(!history_resize_binding_is_current(
            &binding,
            Some(&binding),
            Some(&observation(lifecycle)),
        ));
    }
    assert!(!history_resize_binding_is_current(
        &binding,
        None,
        Some(&observation(SessionLifecycle::Exited)),
    ));

    let mut stale = binding.clone();
    stale.session_generation += 1;
    assert!(!history_resize_binding_is_current(
        &stale,
        Some(&binding),
        Some(&observation(SessionLifecycle::Exited)),
    ));
}

/// After the same pane reconnects, late stale-generation draw callbacks must not resize the new PTY.
#[test]
fn stale_generation_is_rejected_after_reconnect() {
    let old = ui_binding("session-a", "tab-a", "pane-a", 1);
    let current = ui_binding("session-a", "tab-a", "pane-a", 2);

    assert!(!binding_matches_current(&request(old), &current));
}

/// The first-frame size captured before retry must not start or resize a new generation.
///
/// @author kongweiguang
#[test]
fn stale_restore_probe_generation_is_rejected() {
    assert!(!restore_probe_generation_matches(None, Some(1)));
    assert!(!restore_probe_generation_matches(Some(4), Some(5)));
    assert!(restore_probe_generation_matches(Some(5), Some(5)));
    assert!(restore_probe_generation_matches(None, None));
}

/// When a pane is taken over by another session, the old Canvas must not resize the new session based on the same pane ID alone.
#[test]
fn replaced_session_is_rejected_even_when_owner_is_same() {
    let old = ui_binding("session-old", "tab-a", "pane-a", 1);
    let current = ui_binding("session-new", "tab-a", "pane-a", 1);

    assert!(!binding_matches_current(&request(old), &current));
}

/// After the Agent owner changes, a late resize is not forwarded to the other Agent currently selected in the right rail.
#[test]
fn replaced_agent_owner_is_rejected() {
    let old = UiSessionBinding {
        session_id: SessionId::parse("session-agent-a").expect("测试 session id 有效"),
        owner: SessionOwner::Agent {
            agent_session_id: AgentSessionId::parse("agent-a").expect("测试 agent id 有效"),
        },
        session_generation: 9,
    };
    let current = UiSessionBinding {
        session_id: SessionId::parse("session-agent-b").expect("测试 session id 有效"),
        owner: SessionOwner::Agent {
            agent_session_id: AgentSessionId::parse("agent-b").expect("测试 agent id 有效"),
        },
        session_generation: 9,
    };

    assert!(!binding_matches_current(&request(old), &current));
}
