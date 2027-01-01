//! The split pane selection only relies on the stable identity and the currently typed target, without launching any GPUI windows or terminal resources.
//!
//! @author kongweiguang

use kerminal_core::model::identity::{HostId, PaneId, SessionId, TabId};
use kerminal_core::workspace::WorkspaceTargetRef;

use super::{SplitTargetPickerRequest, current_selected_option};
use crate::features::workspace_controller::WorkspaceSplitTargetOption;

/// The source session must still belong to the captured pane/tab and be in a ready state. New sessions with the same PaneId will not receive the old clicks.
#[test]
fn captured_source_rejects_stale_tab_pane_and_session() {
    let request = SplitTargetPickerRequest {
        tab_id: TabId::parse("tab-a").expect("valid tab ID"),
        pane_id: PaneId::parse("pane-a").expect("valid pane ID"),
        source_session_id: SessionId::new(),
        direction: kerminal_core::model::workspace::SplitDirection::Horizontal,
        before: false,
        request_generation: 7,
    };

    assert!(request.matches_source(
        &request.tab_id,
        &request.pane_id,
        Some(&request.source_session_id),
        true,
    ));
    assert!(!request.matches_source(
        &TabId::parse("tab-b").expect("valid tab ID"),
        &request.pane_id,
        Some(&request.source_session_id),
        true,
    ));
    assert!(!request.matches_source(
        &request.tab_id,
        &request.pane_id,
        Some(&SessionId::new()),
        true,
    ));
    assert!(!request.matches_source(
        &request.tab_id,
        &request.pane_id,
        Some(&request.source_session_id),
        false,
    ));
}

/// It has been confirmed that the directory has changed. Therefore, the old settings must be discarded. It is not possible to map the rows corresponding to the old settings to another host.
#[test]
fn confirmation_requires_the_same_current_target_reference() {
    let host_id = HostId::new();
    let selected = WorkspaceTargetRef::Ssh {
        host_id: host_id.clone(),
    };
    let option = WorkspaceSplitTargetOption {
        target: selected.clone(),
        title: "Build host".to_owned(),
        detail: Some("SSH · deploy@build.example:22".to_owned()),
        group_id: Some("group:dev".to_owned()),
    };
    let other = WorkspaceSplitTargetOption {
        target: WorkspaceTargetRef::Ssh {
            host_id: HostId::new(),
        },
        title: "Other host".to_owned(),
        detail: None,
        group_id: None,
    };

    assert_eq!(
        current_selected_option(std::slice::from_ref(&option), &selected),
        Some(option)
    );
    assert!(current_selected_option(&[other], &selected).is_none());
}
