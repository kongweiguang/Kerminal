//! Container events must match both the source view and freezing intentions, along with the current state of the container. This ensures that old menus that have not been repainted will not be displayed as targets.
//!
//! @author kongweiguang

use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{HostId, PaneId, SessionId, TabId},
    operations::{ContainerRuntime, ContainerTarget},
    sessions::SessionOwner,
};

use super::container_context_allows_request;
use crate::features::operations::{ContainerPanelContext, ContainerPanelUnavailableReason};

/// Fix the UI owner, ensuring that assertions related to generation, split pane, and host switching all pass through the same production comparison function.
fn host_context() -> ContainerPanelContext {
    ContainerPanelContext::Host {
        binding: UiSessionBinding {
            session_id: SessionId::new(),
            owner: SessionOwner::Ui {
                tab_id: TabId::new(),
                pane_id: PaneId::new(),
            },
            session_generation: 4,
        },
        host_id: Some(HostId::new()),
    }
}

/// The workspace file host only freezes the actual tab/host, without creating a terminal owner or SessionId.
fn workspace_host_context(tab_id: TabId, host_id: HostId) -> ContainerPanelContext {
    ContainerPanelContext::WorkspaceHost { tab_id, host_id }
}

/// Reconnects to the same SSH host as well as different panes must be done by clicking again. It is not possible to simply use HostId to determine the old intention that still remains valid.
#[test]
fn stale_menu_cannot_cross_session_generation_or_owner() {
    let original = host_context();
    assert!(container_context_allows_request(
        Some(&original),
        Some(&original),
        &original,
        true
    ));
    let mut changed = original.clone();
    if let ContainerPanelContext::Host { binding, .. } = &mut changed {
        binding.session_generation += 1;
    }
    assert!(!container_context_allows_request(
        Some(&original),
        Some(&original),
        &changed,
        true
    ));
    assert!(!container_context_allows_request(
        Some(&changed),
        Some(&original),
        &changed,
        true
    ));
    let mut changed = original.clone();
    if let ContainerPanelContext::Host { binding, .. } = &mut changed {
        binding.owner = SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        };
    }
    assert!(!container_context_allows_request(
        Some(&original),
        Some(&original),
        &changed,
        true
    ));
}

/// Container information allows read-only refresh. All lifecycle operations, Compose activities, files, and exec requests share the host gate.
#[test]
fn container_info_can_read_but_cannot_execute_host_actions() {
    let ContainerPanelContext::Host { binding, host_id } = host_context() else {
        unreachable!()
    };
    let info = ContainerPanelContext::ContainerInfo {
        binding,
        target: ContainerTarget {
            host_id,
            runtime: ContainerRuntime::Podman,
            container_id: "original-container".into(),
        },
        terminal_running: false,
    };
    assert!(container_context_allows_request(
        Some(&info),
        Some(&info),
        &info,
        false
    ));
    assert!(!container_context_allows_request(
        Some(&info),
        Some(&info),
        &info,
        true
    ));
    let mut other = info.clone();
    if let ContainerPanelContext::ContainerInfo { target, .. } = &mut other {
        target.container_id = "another-container".into();
    }
    assert!(!container_context_allows_request(
        Some(&info),
        Some(&info),
        &other,
        false
    ));
}

/// Having two empty targets, or omitting the source information, does not indicate authorization. It’s important to avoid situations where failures or disconnections occur, as this could lead to costly requests from the client side.
#[test]
fn absent_or_unavailable_context_never_admits_panel_requests() {
    let unavailable = ContainerPanelContext::Unavailable {
        reason: ContainerPanelUnavailableReason::NotReady,
    };
    let host = host_context();
    assert!(!container_context_allows_request(
        Some(&unavailable),
        Some(&unavailable),
        &unavailable,
        false
    ));
    assert!(!container_context_allows_request(
        None,
        Some(&host),
        &host,
        true
    ));
    assert!(!container_context_allows_request(
        Some(&host),
        None,
        &host,
        true
    ));
    assert!(!container_context_allows_request(None, None, &host, true));
}

/// The write operation and confirmation must hit the file tab when it is opened. It cannot be carried out across tabs with the same HostId.
#[test]
fn workspace_host_request_gate_requires_exact_tab_and_host() {
    let tab_id = TabId::new();
    let host_id = HostId::new();
    let original = workspace_host_context(tab_id.clone(), host_id.clone());

    assert!(container_context_allows_request(
        Some(&original),
        Some(&original),
        &original,
        true
    ));
    let other_tab = workspace_host_context(TabId::new(), host_id.clone());
    assert!(!container_context_allows_request(
        Some(&original),
        Some(&original),
        &other_tab,
        true
    ));
    let other_host = workspace_host_context(tab_id, HostId::new());
    assert!(!container_context_allows_request(
        Some(&original),
        Some(&original),
        &other_host,
        true
    ));
}
