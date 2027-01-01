//! The workspace reducer covers the processes of restoring projections, submitting resources through the gate, and maintaining an end-to-end process for saving data.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use kerminal_application::workspace::{
    WorkspaceFileAccess, WorkspaceFileSource, WorkspaceLocalMachineScope, WorkspaceMachineStatus,
    WorkspacePaneMode, WorkspaceSessionDocument, WorkspaceSessionExpectedRevision,
    WorkspaceSessionLoad, WorkspaceSessionPane, WorkspaceSessionRevision,
    WorkspaceSessionSaveOutcome, WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTabGroup,
    WorkspaceTabGroupColor, WorkspaceTabGroupId, WorkspaceTargetRef,
    WorkspaceTargetUnavailableReason,
};
use kerminal_domain::{
    identity::{HostId, PaneId, TabId},
    workspace::{SplitDirection, TerminalLayoutNode},
};
use kerminal_ui::features::{
    workspace_controller::{
        WorkspaceController, WorkspaceControllerEffect, WorkspacePersistenceState,
        WorkspaceResourceOperation, WorkspaceRestoreFailure, WorkspaceRestoreItem,
        WorkspaceRestoreItemId, WorkspaceRestoreStatus,
    },
    workspace_panes::WorkspacePaneEvent,
    workspace_tabs::{
        GroupTabMoveDirection, TabDropPlacement, WorkspaceCloseBatchIntent, WorkspaceTabEvent,
        WorkspaceTabKind,
    },
};

/// Use a fixed, opaque business ID during testing to avoid random values that could make failed use cases difficult to locate.
fn pane_id(raw: &str) -> PaneId {
    PaneId::parse(raw).expect("valid pane ID")
}

/// The test uses a fixed, opaque business ID to verify that the old v3 ID does not require a UUID format.
fn tab_id(raw: &str) -> TabId {
    TabId::parse(raw).expect("valid tab ID")
}

/// Compiled the complete domain DTO for the local pane. The target has been explicitly defined to ensure safe state restoration during the transition process.
fn local_pane(id: &str) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id: pane_id(id),
        title: id.to_owned(),
        machine_id: "machine-local".to_owned(),
        mode: WorkspacePaneMode::Local,
        target: Some(WorkspaceTargetRef::Local { profile_id: None }),
        remote_host_id: None,
        container_id: None,
        profile_id: None,
        shell: None,
        args: None,
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Offline,
        latency_ms: None,
        local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
        output_history: None,
    }
}

/// A single-pane terminal tab is created, where all tests share the same set of pane/tab identity constraints.
fn terminal_tab(id: &str, title: &str, pane: &PaneId) -> WorkspaceSessionTab {
    WorkspaceSessionTab::Terminal {
        id: tab_id(id),
        tab_group_id: None,
        title: title.to_owned(),
        machine_id: "machine-local".to_owned(),
        layout: TerminalLayoutNode::pane(pane.clone()),
    }
}

/// Generate a valid snapshot to avoid passing the test using handwritten JSON, thereby circumventing the constraints of the typed codec.
fn one_terminal_snapshot() -> WorkspaceSessionSnapshot {
    let pane = local_pane("pane-a");
    WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id("tab-a")),
        focused_pane_id: Some(pane.id.clone()),
        selected_machine_id: Some("machine-local".to_owned()),
        terminal_tabs: vec![terminal_tab("tab-a", "Terminal", &pane.id)],
        terminal_panes: vec![pane],
        tab_groups: BTreeMap::new(),
    }
}

/// Construct a split pane with a transient pane within the complete UI, and ensure that this split pane can be persistently projected for reuse in CAS boundary testing.
fn mixed_split_snapshots() -> (WorkspaceSessionSnapshot, WorkspaceSessionSnapshot) {
    let saved_host = HostId::new();
    let external_host = HostId::parse("external:temporary-target").expect("valid external ID");
    let mut saved_pane = local_pane("pane-a");
    saved_pane.machine_id = saved_host.as_str().to_owned();
    saved_pane.mode = WorkspacePaneMode::Ssh;
    saved_pane.target = Some(WorkspaceTargetRef::Ssh {
        host_id: saved_host.clone(),
    });
    saved_pane.remote_host_id = Some(saved_host.clone());
    saved_pane.local_machine_scope = None;

    let mut external_pane = local_pane("pane-external");
    external_pane.machine_id = external_host.as_str().to_owned();
    external_pane.mode = WorkspacePaneMode::Ssh;
    external_pane.target = Some(WorkspaceTargetRef::Ssh {
        host_id: external_host.clone(),
    });
    external_pane.remote_host_id = Some(external_host.clone());
    external_pane.local_machine_scope = None;

    let layout = TerminalLayoutNode::pane(saved_pane.id.clone())
        .split_pane(
            &saved_pane.id,
            external_pane.id.clone(),
            SplitDirection::Horizontal,
            "split-external",
            false,
        )
        .expect("valid split layout");
    let full = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id("tab-a")),
        focused_pane_id: Some(external_pane.id.clone()),
        selected_machine_id: Some(external_host.as_str().to_owned()),
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id("tab-a"),
            tab_group_id: None,
            title: "Mixed split".to_owned(),
            machine_id: saved_host.as_str().to_owned(),
            layout,
        }],
        terminal_panes: vec![saved_pane.clone(), external_pane.clone()],
        tab_groups: BTreeMap::new(),
    };
    let mut projected = full.clone();
    let WorkspaceSessionTab::Terminal { layout, .. } = &mut projected.terminal_tabs[0] else {
        unreachable!("fixture contains a terminal tab");
    };
    *layout = layout
        .remove_pane(&external_pane.id)
        .expect("transient pane can be removed from split")
        .expect("saved pane remains in the split");
    projected
        .terminal_panes
        .retain(|pane| pane.id != external_pane.id);
    projected.focused_pane_id = Some(saved_pane.id.clone());
    projected.selected_machine_id = Some(saved_host.as_str().to_owned());
    full.validate().expect("full fixture is valid");
    projected.validate().expect("projection fixture is valid");
    (full, projected)
}

/// Create a transfer tab that does not contain any terminal resources, afin to trigger effective persistent selection changes during the saving process.
fn transfer_tab() -> WorkspaceSessionTab {
    transfer_tab_with("tab-transfer", "Transfer", None)
}

/// It is possible to create non-terminal tags that can be assigned specific identities and groups. For batch shutdowns, there is no need to manipulate the pane resources at all.
fn transfer_tab_with(id: &str, title: &str, group_id: Option<&str>) -> WorkspaceSessionTab {
    WorkspaceSessionTab::SftpTransfer {
        id: tab_id(id),
        tab_group_id: group_id
            .map(WorkspaceTabGroupId::parse)
            .transpose()
            .unwrap(),
        title: title.to_owned(),
        machine_id: "machine-remote".to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: None,
        external_launch_id: None,
        initial_left_path: None,
        initial_right_path: None,
        initial_right_selection: None,
    }
}

/// Create a set of ordered labels and an empty group. Ensure that the terminal pane has a single owner, so that only the label reducers can be modified.
fn grouped_tabs_snapshot() -> WorkspaceSessionSnapshot {
    let mut snapshot = one_terminal_snapshot();
    let group_id = WorkspaceTabGroupId::parse("group-a").unwrap();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut snapshot.terminal_tabs[0] {
        *tab_group_id = Some(group_id.clone());
    }
    snapshot.terminal_tabs.extend([
        transfer_tab_with("tab-b", "B", Some("group-a")),
        transfer_tab_with("tab-c", "C", Some("group-a")),
        transfer_tab_with("tab-d", "D", None),
    ]);
    snapshot.tab_groups.insert(
        group_id,
        WorkspaceTabGroup {
            title: "Group A".to_owned(),
            color: Some(WorkspaceTabGroupColor::Blue),
            collapsed: false,
        },
    );
    snapshot
        .validate()
        .expect("grouped workspace snapshot is valid");
    snapshot
}

/// After the simulation of the Root is successfully created in another terminal, synchronize the complete snapshot. Keep the specific target and the new stable pane ID.
fn snapshot_with_second_local_terminal(
    snapshot: &WorkspaceSessionSnapshot,
) -> WorkspaceSessionSnapshot {
    let mut next = snapshot.clone();
    let pane = local_pane("pane-b");
    next.terminal_panes.push(pane.clone());
    next.terminal_tabs
        .push(terminal_tab("tab-b", "Terminal B", &pane.id));
    next.active_tab_id = Some(tab_id("tab-b"));
    next.focused_pane_id = Some(pane.id);
    next.selected_machine_id = Some("machine-local".to_owned());
    next.validate().expect("second terminal snapshot is valid");
    next
}

/// The second external pane has been created during the simulation save period. It must remain within the complete UI snapshot and does not enter the durable projection.
fn snapshot_with_second_transient_pane(
    snapshot: &WorkspaceSessionSnapshot,
) -> WorkspaceSessionSnapshot {
    let mut next = snapshot.clone();
    let external_host = HostId::parse("external:temporary-target-b").expect("valid external ID");
    let mut pane = local_pane("pane-external-b");
    pane.machine_id = external_host.as_str().to_owned();
    pane.mode = WorkspacePaneMode::Ssh;
    pane.target = Some(WorkspaceTargetRef::Ssh {
        host_id: external_host.clone(),
    });
    pane.remote_host_id = Some(external_host.clone());
    pane.local_machine_scope = None;

    let WorkspaceSessionTab::Terminal { layout, .. } = &mut next.terminal_tabs[0] else {
        unreachable!("fixture contains a terminal tab");
    };
    *layout = layout
        .split_pane(
            &pane_id("pane-external"),
            pane.id.clone(),
            SplitDirection::Vertical,
            "split-external-b",
            false,
        )
        .expect("new transient pane can be split into the terminal layout");
    next.terminal_panes.push(pane.clone());
    next.focused_pane_id = Some(pane.id);
    next.selected_machine_id = Some(external_host.as_str().to_owned());
    next.validate()
        .expect("second transient pane snapshot is valid");
    next
}

/// Generate readable documents from typed snapshots. The revision is always provided by the caller as an independent CAS input.
fn document_for(snapshot: &WorkspaceSessionSnapshot) -> WorkspaceSessionDocument {
    let mut document = WorkspaceSessionDocument::empty_v3();
    document
        .update_known_fields(snapshot)
        .expect("typed snapshot should encode as v3");
    document
}

/// Even after the resource is created for the first time during a missing session, it will still be saved with the “Missing CAS” status. No fake old revisions will be created under any circumstances.
#[test]
fn missing_baseline_synchronizes_created_tab_and_keeps_no_clobber_cas() {
    let mut controller = WorkspaceController::from_missing().unwrap();
    let snapshot = one_terminal_snapshot();
    let mut failed_candidate = snapshot.clone();
    failed_candidate.terminal_panes[0].target = None;

    assert!(controller.synchronize_snapshot(failed_candidate).is_err());
    assert!(!controller.has_unsaved_or_pending_work());
    assert!(controller.snapshot().terminal_tabs.is_empty());

    let effect = controller.synchronize_snapshot(snapshot.clone()).unwrap();
    assert!(matches!(effect, WorkspaceControllerEffect::Changed { .. }));
    assert_eq!(controller.snapshot(), &snapshot);
    assert!(matches!(
        controller.restore_status(&WorkspaceRestoreItemId::Pane(pane_id("pane-a"))),
        Some(WorkspaceRestoreStatus::Ready)
    ));

    let request = controller.begin_save().unwrap().unwrap();
    assert_eq!(
        request.expected_revision,
        WorkspaceSessionExpectedRevision::Missing
    );
    assert_eq!(
        request.candidate_document.workspace_snapshot().unwrap(),
        snapshot
    );
}

/// The transient pane remains in the full workspace; the CAS only submits the filtered split pane, and the status after the receipt is “clean”.
/// @author kongweiguang
#[test]
fn projected_save_keeps_transient_split_visible_and_clean() {
    let (full, projected) = mixed_split_snapshots();
    let mut controller = WorkspaceController::from_missing().unwrap();
    controller.synchronize_snapshot(full.clone()).unwrap();

    let request = controller
        .begin_save_projected(projected.clone())
        .unwrap()
        .unwrap();
    assert_eq!(request.source_snapshot, full);
    assert_eq!(request.desired_snapshot, projected);
    let saved = request.candidate_document.workspace_snapshot().unwrap();
    assert_eq!(saved.terminal_panes.len(), 1);
    assert_eq!(saved.terminal_panes[0].id, pane_id("pane-a"));
    assert!(matches!(
        saved.terminal_tabs[0].terminal_layout(),
        Some(TerminalLayoutNode::Pane {
            pane_id: actual_pane_id,
        }) if actual_pane_id == &pane_id("pane-a")
    ));

    controller
        .finish_save(
            &request.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("revision-projected"),
                document: request.candidate_document.clone(),
            },
        )
        .unwrap();
    assert_eq!(controller.snapshot(), &full);
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Clean
    ));
    assert!(!controller.has_unsaved_or_pending_work());
}

/// When the changes are transient-only, there is no I/O involved after they are projected and merged with the persistent baseline. The running resources within the interface remain intact.
#[test]
fn transient_only_projection_cleans_working_state_without_save_request() {
    let (full, projected) = mixed_split_snapshots();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&projected),
        WorkspaceSessionRevision::new("revision-base"),
    )
    .unwrap();
    controller.synchronize_snapshot(full.clone()).unwrap();
    assert!(controller.has_unsaved_or_pending_work());

    assert!(
        controller
            .begin_save_projected(projected)
            .unwrap()
            .is_none()
    );
    assert_eq!(controller.snapshot(), &full);
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Clean
    ));
    assert!(!controller.has_unsaved_or_pending_work());
}

/// When a new persistent selection occurs during the saving process, the old receipt only confirms the old request snapshot and retains the dirty state.
/// @author kongweiguang
#[test]
fn projected_save_receipt_does_not_clean_changes_made_while_saving() {
    let base = one_terminal_snapshot();
    let mut working = base.clone();
    working.terminal_tabs.push(transfer_tab());
    let mut controller = WorkspaceController::from_loaded(
        document_for(&base),
        WorkspaceSessionRevision::new("revision-base"),
    )
    .unwrap();
    controller.synchronize_snapshot(working.clone()).unwrap();
    let request = controller
        .begin_save_projected(working.clone())
        .unwrap()
        .unwrap();

    controller
        .apply_tab_event(WorkspaceTabEvent::Activate(tab_id("tab-transfer")))
        .unwrap();
    let newer_working = controller.snapshot().clone();
    controller
        .finish_save(
            &request.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("revision-saved"),
                document: request.candidate_document.clone(),
            },
        )
        .unwrap();

    assert_eq!(controller.snapshot(), &newer_working);
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Dirty
    ));
    assert!(controller.has_unsaved_or_pending_work());
}

/// During the process of saving A, root is allowed to synchronize resources related to B. The old receipts from A only confirm A’s actions; B can still save the data using the new version.
/// @author kongweiguang
#[test]
fn resource_ack_during_save_is_preserved_and_remains_dirty_until_next_cas() {
    let base = one_terminal_snapshot();
    let mut saving_snapshot = base.clone();
    saving_snapshot.terminal_tabs.push(transfer_tab());
    let mut controller = WorkspaceController::from_loaded(
        document_for(&base),
        WorkspaceSessionRevision::new("revision-base"),
    )
    .unwrap();
    controller
        .synchronize_snapshot(saving_snapshot.clone())
        .unwrap();
    let first_request = controller.begin_save().unwrap().unwrap();

    let acknowledged_snapshot = snapshot_with_second_local_terminal(&saving_snapshot);
    assert!(matches!(
        controller
            .synchronize_snapshot(acknowledged_snapshot.clone())
            .unwrap(),
        WorkspaceControllerEffect::Changed { .. }
    ));
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Saving { request_id, .. }
            if request_id == &first_request.request_id
    ));

    controller
        .finish_save(
            &first_request.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("revision-after-a"),
                document: first_request.candidate_document.clone(),
            },
        )
        .unwrap();

    assert_eq!(controller.snapshot(), &acknowledged_snapshot);
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Dirty
    ));
    let second_request = controller.begin_save().unwrap().unwrap();
    assert_eq!(second_request.base_snapshot, saving_snapshot);
    assert_eq!(second_request.desired_snapshot, acknowledged_snapshot);
}

/// The transient pane B arrives when projection saves A. The A reply does not consume any resources, and the projection is updated to the new baseline without requiring additional disk writes.
/// @author kongweiguang
#[test]
fn transient_resource_ack_during_projected_save_stays_visible_without_extra_cas() {
    let (full_base, durable_base) = mixed_split_snapshots();
    let mut full_a = full_base.clone();
    full_a.terminal_tabs.push(transfer_tab());
    let mut durable_a = durable_base.clone();
    durable_a.terminal_tabs.push(transfer_tab());
    let mut controller = WorkspaceController::from_loaded(
        document_for(&durable_base),
        WorkspaceSessionRevision::new("revision-base"),
    )
    .unwrap();
    controller.synchronize_snapshot(full_a.clone()).unwrap();
    let request_a = controller
        .begin_save_projected(durable_a.clone())
        .unwrap()
        .unwrap();

    let full_b = snapshot_with_second_transient_pane(&full_a);
    controller.synchronize_snapshot(full_b.clone()).unwrap();
    controller
        .finish_save(
            &request_a.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("revision-after-a"),
                document: request_a.candidate_document.clone(),
            },
        )
        .unwrap();

    assert_eq!(controller.snapshot(), &full_b);
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Dirty
    ));
    assert!(
        controller
            .begin_save_projected(durable_a)
            .unwrap()
            .is_none()
    );
    assert_eq!(controller.snapshot(), &full_b);
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Clean
    ));
    assert!(!controller.has_unsaved_or_pending_work());
}

/// The receipt is saved in the form of an actual merged document. Any subsequent changes to the UI must inherit the unknown fields added by the other writer.
///
/// @author kongweiguang
#[test]
fn saved_merged_document_becomes_the_next_controller_cas_baseline() {
    let base = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&base),
        WorkspaceSessionRevision::new("revision-base"),
    )
    .unwrap();
    let mut first = base;
    first.selected_machine_id = Some("first".to_owned());
    controller.synchronize_snapshot(first.clone()).unwrap();
    let request = controller.begin_save().unwrap().unwrap();
    let mut merged_value = request.candidate_document.clone().into_value();
    merged_value["futureRoot"] = serde_json::json!({"writer": "other"});
    merged_value["terminalTabs"][0]["futureTab"] = serde_json::json!({"keep": true});
    merged_value["terminalPanes"][0]["futurePane"] = serde_json::json!({"keep": true});
    let committed = WorkspaceSessionDocument::try_from_value(merged_value).unwrap();
    controller
        .finish_save(
            &request.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("revision-merged"),
                document: committed.clone(),
            },
        )
        .unwrap();
    let mut second = first;
    second.selected_machine_id = Some("second".to_owned());
    controller.synchronize_snapshot(second).unwrap();
    let next = controller.begin_save().unwrap().unwrap();
    assert_eq!(next.base_document, committed);
    assert_eq!(
        next.expected_revision,
        WorkspaceSessionExpectedRevision::Revision(WorkspaceSessionRevision::new(
            "revision-merged"
        )),
    );
    assert_eq!(
        next.candidate_document.as_value()["futureRoot"]["writer"],
        "other"
    );
    assert_eq!(
        next.candidate_document.as_value()["terminalTabs"][0]["futureTab"]["keep"],
        true
    );
    assert_eq!(
        next.candidate_document.as_value()["terminalPanes"][0]["futurePane"]["keep"],
        true
    );
}

/// The unknown submission is confirmed through read-back. The UI continues to display the transient pane, and its HostId does not enter the persistent baseline.
#[test]
fn projected_unknown_readback_confirms_save_without_replacing_full_ui_snapshot() {
    let (full, projected) = mixed_split_snapshots();
    let mut controller = WorkspaceController::from_missing().unwrap();
    controller.synchronize_snapshot(full.clone()).unwrap();
    let request = controller
        .begin_save_projected(projected.clone())
        .unwrap()
        .unwrap();
    controller
        .finish_save(
            &request.request_id,
            WorkspaceSessionSaveOutcome::OutcomeUnknown,
        )
        .unwrap();

    controller
        .resolve_unknown_readback(WorkspaceSessionLoad::Loaded {
            document: request.candidate_document.clone(),
            revision: WorkspaceSessionRevision::new("revision-readback"),
        })
        .unwrap();

    assert_eq!(controller.snapshot(), &full);
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Clean
    ));
    assert!(
        controller
            .begin_save_projected(projected)
            .unwrap()
            .is_none()
    );
    assert_eq!(controller.snapshot(), &full);
}

/// In cases of conflicts, the secure projection must be provided again. The external HostId from the current UI snapshot cannot be written into the candidate document.
#[test]
fn conflict_overwrite_persists_projection_without_external_identity() {
    let (full, projected) = mixed_split_snapshots();
    let mut controller = WorkspaceController::from_missing().unwrap();
    controller.synchronize_snapshot(full.clone()).unwrap();
    let initial_request = controller
        .begin_save_projected(projected.clone())
        .unwrap()
        .unwrap();
    controller
        .finish_save(
            &initial_request.request_id,
            WorkspaceSessionSaveOutcome::Conflict {
                latest: WorkspaceSessionLoad::Missing,
            },
        )
        .unwrap();
    controller.confirm_overwrite_latest().unwrap();
    assert_eq!(controller.snapshot(), &full);

    let overwrite = controller
        .begin_save_projected(projected.clone())
        .unwrap()
        .unwrap();
    assert_eq!(overwrite.desired_snapshot, projected);
    assert_eq!(
        overwrite.candidate_document.workspace_snapshot().unwrap(),
        overwrite.desired_snapshot
    );
    assert!(
        !overwrite
            .candidate_document
            .workspace_snapshot()
            .unwrap()
            .terminal_panes
            .iter()
            .any(|pane| pane
                .remote_host_id
                .as_ref()
                .is_some_and(|host| host.as_str().starts_with("external:")))
    );
    assert_eq!(controller.snapshot(), &full);
}

/// The snapshot synchronization in the running state cannot bypass the operations related to the creation/closure of real sessions that have not yet been confirmed.
#[test]
fn runtime_sync_is_rejected_while_resource_operation_is_pending() {
    let snapshot = one_terminal_snapshot();
    let document = document_for(&snapshot);
    let mut controller =
        WorkspaceController::from_loaded(document, WorkspaceSessionRevision::new("revision-a"))
            .unwrap();
    let event = WorkspacePaneEvent::Split {
        pane_id: pane_id("pane-a"),
        direction: SplitDirection::Horizontal,
        before: false,
    };
    assert!(matches!(
        controller
            .apply_pane_event(&tab_id("tab-a"), event)
            .unwrap(),
        WorkspaceControllerEffect::ResourceOperation(_)
    ));

    assert!(controller.synchronize_snapshot(snapshot).is_err());
    assert!(controller.pending_resource_operation().is_some());
}

/// After the conflict, root synchronization of snapshot overwriting and concurrent decisions is still prohibited, until the user explicitly reads back or confirms the overwriting.
#[test]
fn runtime_sync_remains_rejected_after_conflict() {
    let base = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&base),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let mut changed = base.clone();
    changed.terminal_tabs.push(transfer_tab());
    controller.synchronize_snapshot(changed.clone()).unwrap();
    let request = controller.begin_save().unwrap().unwrap();
    controller
        .finish_save(
            &request.request_id,
            WorkspaceSessionSaveOutcome::Conflict {
                latest: WorkspaceSessionLoad::Missing,
            },
        )
        .unwrap();
    assert!(controller.synchronize_snapshot(base).is_err());
}

/// When saving conflicts and asynchronous split pane concurrency, resource success receipts must not downgrade the conflicts to the normal "dirty" state.
#[test]
fn resource_success_preserves_conflict_from_in_flight_save() {
    let base = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&base),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let mut changed = base.clone();
    changed.selected_machine_id = Some("machine-changed".to_owned());
    controller.synchronize_snapshot(changed).unwrap();
    let request = controller.begin_save().unwrap().unwrap();

    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Split {
                pane_id: pane_id("pane-a"),
                direction: SplitDirection::Vertical,
                before: false,
            },
        )
        .unwrap()
    else {
        panic!("split must request a real pane resource");
    };
    controller
        .finish_save(
            &request.request_id,
            WorkspaceSessionSaveOutcome::Conflict {
                latest: WorkspaceSessionLoad::Missing,
            },
        )
        .unwrap();

    controller
        .complete_resource_operation(operation.operation_id(), Ok(()))
        .unwrap();

    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Conflict { .. }
    ));
    assert!(controller.begin_save().unwrap().is_none());
    assert_eq!(controller.snapshot().terminal_panes.len(), 2);
}

/// The split pane candidates are only submitted after the new session is confirmed by the Root. If it fails, you can try again or give up, and the old layout remains unchanged.
#[test]
fn split_commits_only_after_resource_success_and_failure_can_be_discarded() {
    let snapshot = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Split {
                pane_id: pane_id("pane-a"),
                direction: SplitDirection::Vertical,
                before: false,
            },
        )
        .unwrap()
    else {
        panic!("split must request a real pane resource");
    };
    let WorkspaceResourceOperation::CreatePane { pane, .. } = &operation else {
        panic!("split must create a pane");
    };
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);
    assert_eq!(
        controller.snapshot().terminal_tabs[0]
            .terminal_layout()
            .unwrap()
            .pane_ids(),
        vec![pane_id("pane-a")]
    );

    controller
        .complete_resource_operation(
            operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();
    assert_eq!(
        controller.retry_pending_resource_operation(),
        Some(operation.clone())
    );
    assert!(controller.discard_pending_resource_operation());
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);

    let WorkspaceControllerEffect::ResourceOperation(retry) = controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Split {
                pane_id: pane_id("pane-a"),
                direction: SplitDirection::Vertical,
                before: false,
            },
        )
        .unwrap()
    else {
        panic!("a retried split must request a real pane resource");
    };
    let WorkspaceResourceOperation::CreatePane { pane: new_pane, .. } = &retry else {
        panic!("split must create a pane");
    };
    assert_ne!(new_pane.id, pane.id);
    let effect = controller
        .complete_resource_operation(retry.operation_id(), Ok(()))
        .unwrap();
    assert!(matches!(effect, WorkspaceControllerEffect::Changed { .. }));
    assert_eq!(controller.snapshot().terminal_panes.len(), 2);
    assert_eq!(
        controller.snapshot().terminal_tabs[0]
            .terminal_layout()
            .unwrap()
            .pane_ids()
            .len(),
        2
    );
    assert_eq!(
        controller.restore_status(&WorkspaceRestoreItemId::Pane(new_pane.id.clone())),
        Some(WorkspaceRestoreStatus::Ready)
    );
}

/// When failed candidates still occupy resource slots, users must be able to switch between
/// different tags/focus points to view the failed entries. The entries selected for mirroring
/// should be the last ones to be chosen. It’s important not to revert back to the state where the
/// interface was in when the failure occurred.
///
/// @author kongweiguang
#[test]
fn failed_split_pending_allows_selection_and_commits_latest_selection() {
    let mut snapshot = snapshot_with_second_local_terminal(&one_terminal_snapshot());
    snapshot.active_tab_id = Some(tab_id("tab-a"));
    snapshot.focused_pane_id = Some(pane_id("pane-a"));
    snapshot.selected_machine_id = Some("machine-local".to_owned());
    snapshot.validate().expect("two-tab fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Split {
                pane_id: pane_id("pane-a"),
                direction: SplitDirection::Vertical,
                before: false,
            },
        )
        .unwrap()
    else {
        panic!("split must request a real pane resource");
    };
    controller
        .complete_resource_operation(
            operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();

    let effect = controller
        .apply_tab_event(WorkspaceTabEvent::Activate(tab_id("tab-b")))
        .expect("a failed split must not block tab selection");
    assert!(matches!(effect, WorkspaceControllerEffect::Changed { .. }));
    let candidate = controller
        .pending_create_pane_candidate(operation.operation_id())
        .expect("failed candidate remains retryable");
    assert_eq!(candidate.active_tab_id, Some(tab_id("tab-b")));
    assert_eq!(candidate.focused_pane_id, Some(pane_id("pane-b")));

    controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Activate(pane_id("pane-a")),
        )
        .expect("a failed split must not block pane selection");
    let candidate = controller
        .pending_create_pane_candidate(operation.operation_id())
        .expect("failed candidate remains retryable");
    assert_eq!(candidate.active_tab_id, Some(tab_id("tab-a")));
    assert_eq!(candidate.focused_pane_id, Some(pane_id("pane-a")));

    // Structural events still involve the original resource gate refusing to allow modifications to the layout or grouping due to failures.
    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::Reorder {
                tab_id: tab_id("tab-a"),
                target_index: 0,
            })
            .is_err()
    );

    controller
        .complete_resource_operation(operation.operation_id(), Ok(()))
        .unwrap();
    assert_eq!(controller.snapshot().active_tab_id, Some(tab_id("tab-a")));
    assert_eq!(
        controller.snapshot().focused_pane_id,
        Some(pane_id("pane-a"))
    );
    assert_eq!(controller.snapshot().terminal_panes.len(), 3);
}

/// During a failed ClosePane operation, if the user switches to another tab, the current tab and
/// focus must be retained. It is not possible to restore the previously selected option again.
///
/// @author kongweiguang
#[test]
fn failed_close_pane_retry_preserves_tab_selected_during_failure() {
    let mut snapshot = snapshot_with_second_local_terminal(&one_terminal_snapshot());
    let pane_a2 = local_pane("pane-a2");
    let WorkspaceSessionTab::Terminal { layout, .. } = &mut snapshot.terminal_tabs[0] else {
        unreachable!("fixture starts with a terminal tab");
    };
    *layout = layout
        .split_pane(
            &pane_id("pane-a"),
            pane_a2.id.clone(),
            SplitDirection::Vertical,
            "split-a",
            false,
        )
        .expect("fixture split is valid");
    snapshot.terminal_panes.push(pane_a2.clone());
    snapshot.active_tab_id = Some(tab_id("tab-a"));
    snapshot.focused_pane_id = Some(pane_a2.id.clone());
    snapshot.selected_machine_id = Some(pane_a2.machine_id.clone());
    snapshot.validate().expect("two-pane fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("close-pane-selection"),
    )
    .unwrap();

    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Close(pane_a2.id.clone()),
        )
        .unwrap()
    else {
        panic!("closing a split pane must request a resource operation");
    };
    controller
        .complete_resource_operation(
            operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::Activate(tab_id("tab-b")))
        .expect("failed close must not block tab selection");

    controller
        .complete_resource_operation(operation.operation_id(), Ok(()))
        .unwrap();

    assert_eq!(
        controller.snapshot().active_tab_id,
        Some(tab_id("tab-b")),
        "retry must keep the user's current tab"
    );
    assert_eq!(
        controller.snapshot().focused_pane_id,
        Some(pane_id("pane-b")),
        "focus must stay on the tab selected during the failure"
    );
    assert_eq!(
        controller.snapshot().selected_machine_id,
        Some("machine-local".to_owned())
    );
    assert!(
        !controller
            .snapshot()
            .terminal_panes
            .iter()
            .any(|pane| pane.id == pane_a2.id),
        "closed pane must still be removed"
    );
}

/// During a failed CloseTab operation, the user switches to a tab that is not closed. Even if the
/// retry succeeds, the user should remain on that tab instead of falling back to another tab that
/// was held at the time of the original close operation.
///
/// @author kongweiguang
#[test]
fn failed_close_tab_retry_preserves_other_tab_selected_during_failure() {
    let mut snapshot = snapshot_with_second_local_terminal(&one_terminal_snapshot());
    let pane_c = local_pane("pane-c");
    snapshot.terminal_panes.push(pane_c.clone());
    snapshot
        .terminal_tabs
        .push(terminal_tab("tab-c", "Terminal C", &pane_c.id));
    snapshot.active_tab_id = Some(tab_id("tab-a"));
    snapshot.focused_pane_id = Some(pane_id("pane-a"));
    snapshot.selected_machine_id = Some("machine-local".to_owned());
    snapshot.validate().expect("three-tab fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("close-tab-selection"),
    )
    .unwrap();

    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .apply_tab_event(WorkspaceTabEvent::Close(tab_id("tab-b")))
        .unwrap()
    else {
        panic!("closing a tab must request a resource operation");
    };
    controller
        .complete_resource_operation(
            operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::Activate(tab_id("tab-c")))
        .expect("failed close must not block tab selection");

    controller
        .complete_resource_operation(operation.operation_id(), Ok(()))
        .unwrap();

    assert_eq!(
        controller.snapshot().active_tab_id,
        Some(tab_id("tab-c")),
        "retry must keep the tab selected after the failure"
    );
    assert_eq!(
        controller.snapshot().focused_pane_id,
        Some(pane_id("pane-c"))
    );
    assert_eq!(
        controller.snapshot().selected_machine_id,
        Some("machine-local".to_owned())
    );
    assert!(
        !controller
            .snapshot()
            .terminal_tabs
            .iter()
            .any(|tab| tab.id() == &tab_id("tab-b")),
        "closed tab must still be removed"
    );
}

/// When the current focus is still set to a pane that has been closed, retrying the submission will
/// not retain the invalid focus. Instead, it should revert to the first surviving pane among the
/// candidates, ensuring consistent machine selection.
///
/// @author kongweiguang
#[test]
fn failed_close_pane_retry_does_not_focus_removed_pane() {
    let mut snapshot = one_terminal_snapshot();
    let pane_a2 = local_pane("pane-a2");
    let WorkspaceSessionTab::Terminal { layout, .. } = &mut snapshot.terminal_tabs[0] else {
        unreachable!("fixture starts with a terminal tab");
    };
    *layout = layout
        .split_pane(
            &pane_id("pane-a"),
            pane_a2.id.clone(),
            SplitDirection::Vertical,
            "split-a",
            false,
        )
        .expect("fixture split is valid");
    snapshot.terminal_panes.push(pane_a2.clone());
    snapshot.focused_pane_id = Some(pane_a2.id.clone());
    snapshot.validate().expect("two-pane fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("close-pane-removed-focus"),
    )
    .unwrap();

    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Close(pane_a2.id.clone()),
        )
        .unwrap()
    else {
        panic!("closing a split pane must request a resource operation");
    };
    controller
        .complete_resource_operation(
            operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();
    assert_eq!(
        controller.snapshot().focused_pane_id,
        Some(pane_a2.id.clone()),
        "failed close leaves the current snapshot untouched"
    );

    controller
        .complete_resource_operation(operation.operation_id(), Ok(()))
        .unwrap();

    assert_eq!(
        controller.snapshot().focused_pane_id,
        Some(pane_id("pane-a")),
        "focus must fall back to a surviving pane"
    );
    assert_eq!(
        controller.snapshot().selected_machine_id,
        Some("machine-local".to_owned())
    );
    assert!(
        !controller
            .snapshot()
            .terminal_panes
            .iter()
            .any(|pane| pane.id == pane_a2.id)
    );
}

/// Shells that do not report the real-time directory still use the original parameters; public split pane access cannot bypass existing resource operations for gate management.
///
/// @author kongweiguang
#[test]
fn split_without_live_directory_preserves_saved_directory_and_pending_guard() {
    for current_cwd in [None, Some("")] {
        let mut snapshot = one_terminal_snapshot();
        snapshot.terminal_panes[0].cwd = Some("C:/startup".to_owned());
        snapshot.terminal_panes[0].current_cwd = Some("C:/last-known".to_owned());
        let mut controller = WorkspaceController::from_loaded(
            document_for(&snapshot),
            WorkspaceSessionRevision::new("revision-a"),
        )
        .unwrap();
        let WorkspaceControllerEffect::ResourceOperation(operation) = controller
            .begin_split(
                &tab_id("tab-a"),
                &pane_id("pane-a"),
                SplitDirection::Horizontal,
                true,
                current_cwd,
            )
            .unwrap()
        else {
            panic!("split must create a resource candidate");
        };
        let WorkspaceResourceOperation::CreatePane { pane, .. } = &operation else {
            panic!("split must create a pane");
        };
        assert_eq!(pane.cwd.as_deref(), Some("C:/startup"));
        assert_eq!(pane.current_cwd.as_deref(), Some("C:/last-known"));
        assert!(
            controller
                .begin_split(
                    &tab_id("tab-a"),
                    &pane_id("pane-a"),
                    SplitDirection::Vertical,
                    false,
                    Some("C:/another"),
                )
                .is_err()
        );
        assert_eq!(controller.pending_resource_operation(), Some(&operation));
        assert_eq!(controller.snapshot(), &snapshot);
    }
}

/// Failed to clear the source directory in the specified host’s split pane and create a separate target pane. The retry/abandonment boundary still uses the CreatePane method.
///
/// @author kongweiguang
#[test]
fn explicit_host_split_uses_target_parameters_and_keeps_failure_recoverable() {
    let mut snapshot = one_terminal_snapshot();
    snapshot.terminal_panes[0].cwd = Some("C:/source-startup".to_owned());
    snapshot.terminal_panes[0].current_cwd = Some("C:/source-current".to_owned());
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let host_id = HostId::new();

    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .begin_split_for_target(
            &tab_id("tab-a"),
            &pane_id("pane-a"),
            WorkspaceTargetRef::Ssh {
                host_id: host_id.clone(),
            },
            "Build host".to_owned(),
            SplitDirection::Horizontal,
            false,
        )
        .unwrap()
    else {
        panic!("explicit split must request a real pane resource");
    };
    let WorkspaceResourceOperation::CreatePane {
        pane,
        source_pane_id,
        ..
    } = &operation
    else {
        panic!("explicit split must use the existing CreatePane lifecycle");
    };
    assert_eq!(source_pane_id, &pane_id("pane-a"));
    assert_eq!(pane.title, "Build host");
    assert_eq!(pane.mode, WorkspacePaneMode::Ssh);
    assert_eq!(
        pane.target,
        Some(WorkspaceTargetRef::Ssh {
            host_id: host_id.clone()
        })
    );
    assert_eq!(pane.remote_host_id.as_ref(), Some(&host_id));
    assert_eq!(pane.machine_id, host_id.as_str());
    assert_eq!(pane.shell, None);
    assert_eq!(pane.cwd, None);
    assert_eq!(pane.current_cwd, None);
    assert_eq!(pane.output_history, None);
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);
    assert_eq!(
        controller.snapshot().terminal_tabs[0]
            .terminal_layout()
            .unwrap()
            .pane_ids(),
        vec![pane_id("pane-a")]
    );

    controller
        .complete_resource_operation(
            operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();
    assert_eq!(
        controller.retry_pending_resource_operation(),
        Some(operation.clone())
    );
    assert!(controller.discard_pending_resource_operation());
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);
}

/// Only when the picker explicitly confirms it is allowed to call the target split pane use case; both cancel intentions and invalid sources do not reserve resources.
#[test]
fn target_picker_request_and_stale_source_do_not_create_panes() {
    let snapshot = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    let cancel = controller.apply_pane_event(
        &tab_id("tab-a"),
        WorkspacePaneEvent::ChooseSplitTarget {
            pane_id: pane_id("pane-a"),
            direction: SplitDirection::Vertical,
            before: false,
        },
    );
    assert!(cancel.is_err());
    assert!(controller.pending_resource_operation().is_none());

    let stale_source = controller.begin_split_for_target(
        &tab_id("tab-a"),
        &pane_id("pane-missing"),
        WorkspaceTargetRef::Local {
            profile_id: Some("profile:dev".to_owned()),
        },
        "Dev profile".to_owned(),
        SplitDirection::Vertical,
        false,
    );
    assert!(stale_source.is_err());
    assert!(controller.pending_resource_operation().is_none());
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);
}

/// The local default shell and historical targets that are not supported cannot access the "Select Target" split pane, to avoid silently falling back to the default terminal.
#[test]
fn target_split_rejects_default_local_and_unavailable_targets() {
    let snapshot = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let invalid_targets = [
        WorkspaceTargetRef::Local { profile_id: None },
        WorkspaceTargetRef::Unavailable {
            raw: serde_json::json!({"kind": "unknown"}),
            reason: WorkspaceTargetUnavailableReason::UnknownKind,
        },
    ];

    for target in invalid_targets {
        assert!(
            controller
                .begin_split_for_target(
                    &tab_id("tab-a"),
                    &pane_id("pane-a"),
                    target,
                    "Invalid".to_owned(),
                    SplitDirection::Vertical,
                    false,
                )
                .is_err()
        );
        assert!(controller.pending_resource_operation().is_none());
    }
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);
}

/// The recovery plan retains multiple-level panes, transfer functions, workspace files, and groups. It does not create any layouts for those elements that are not part of the terminal interface.
#[test]
fn restore_plan_and_projection_preserve_all_supported_tab_kinds() {
    let pane_a = local_pane("pane-a");
    let pane_b = local_pane("pane-b");
    let pane_c = local_pane("pane-c");
    let layout = TerminalLayoutNode::pane(pane_a.id.clone())
        .split_pane(
            &pane_a.id,
            pane_b.id.clone(),
            SplitDirection::Horizontal,
            "split-a",
            false,
        )
        .unwrap()
        .split_pane(
            &pane_b.id,
            pane_c.id.clone(),
            SplitDirection::Vertical,
            "split-b",
            true,
        )
        .unwrap();
    let group_id = WorkspaceTabGroupId::parse("group-a").unwrap();
    let terminal = WorkspaceSessionTab::Terminal {
        id: tab_id("tab-terminal"),
        tab_group_id: Some(group_id.clone()),
        title: "Terminal".to_owned(),
        machine_id: "machine-local".to_owned(),
        layout,
    };
    let transfer = WorkspaceSessionTab::SftpTransfer {
        id: tab_id("tab-transfer"),
        tab_group_id: Some(group_id.clone()),
        title: "Transfer".to_owned(),
        machine_id: "machine-local".to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: None,
        external_launch_id: None,
        initial_left_path: None,
        initial_right_path: Some("/tmp".to_owned()),
        initial_right_selection: None,
    };
    let file = WorkspaceSessionTab::WorkspaceFile {
        id: tab_id("tab-file"),
        tab_group_id: None,
        title: "settings.toml".to_owned(),
        machine_id: "machine-local".to_owned(),
        target: WorkspaceTargetRef::Local { profile_id: None },
        path: "C:/tmp/settings.toml".to_owned(),
        root_path: Some("C:/tmp".to_owned()),
        access: WorkspaceFileAccess::Editable,
        source: WorkspaceFileSource::Local,
    };
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id("tab-terminal")),
        focused_pane_id: Some(pane_a.id.clone()),
        selected_machine_id: Some("machine-local".to_owned()),
        terminal_tabs: vec![terminal, transfer, file],
        terminal_panes: vec![pane_a.clone(), pane_b, pane_c],
        tab_groups: BTreeMap::from([(
            group_id,
            WorkspaceTabGroup {
                title: "Local".to_owned(),
                color: Some(WorkspaceTabGroupColor::Blue),
                collapsed: false,
            },
        )]),
    };
    let controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    let restore_plan = controller.restore_plan();
    assert_eq!(restore_plan.len(), 5);
    assert!(matches!(
        restore_plan[0],
        WorkspaceRestoreItem::TerminalPane { .. }
    ));
    assert!(matches!(
        restore_plan[3],
        WorkspaceRestoreItem::SftpTransfer { .. }
    ));
    assert!(matches!(
        restore_plan[4],
        WorkspaceRestoreItem::WorkspaceFile { .. }
    ));
    let projections = controller.tab_projections();
    assert_eq!(projections.len(), 3);
    assert!(matches!(&projections[0].kind, WorkspaceTabKind::Terminal));
    assert!(projections[0].layout.is_some());
    assert!(matches!(
        &projections[1].kind,
        WorkspaceTabKind::SftpTransfer
    ));
    assert!(projections[1].layout.is_none());
    assert!(matches!(
        &projections[2].kind,
        WorkspaceTabKind::WorkspaceFile
    ));
    assert!(projections[2].layout.is_none());
}

/// The file workspace reuses the file recovery types, but does not create panes. The activation and renaming are still handled by the same reducer.
/// @author kongweiguang
#[test]
fn file_workspace_restore_projection_and_activation_preserve_owner_identity() {
    use kerminal_application::workspace::{FileWorkspaceItem, FileWorkspaceState};

    let mut snapshot = one_terminal_snapshot();
    let owner_id = tab_id("file-workspace-owner");
    let host_id = HostId::new();
    snapshot
        .terminal_tabs
        .push(WorkspaceSessionTab::FileWorkspace {
            id: owner_id.clone(),
            tab_group_id: None,
            title: "Project files".into(),
            machine_id: "file-host-machine".into(),
            target: WorkspaceTargetRef::Ssh { host_id },
            state: FileWorkspaceState {
                items: vec![FileWorkspaceItem::Directory {
                    id: tab_id("file-workspace-directory"),
                    path: "/srv/project".into(),
                }],
                active_item_id: Some(tab_id("file-workspace-directory")),
                source_tab_ids: Vec::new(),
            },
        });
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("file-workspace-revision"),
    )
    .expect("file workspace snapshot is valid");
    assert!(matches!(
        controller.restore_plan().last(),
        Some(WorkspaceRestoreItem::WorkspaceFile { tab }) if tab.id() == &owner_id,
    ));
    let projections = controller.tab_projections();
    let file = projections
        .iter()
        .find(|tab| tab.id == owner_id)
        .expect("owner tab");
    assert!(matches!(file.kind, WorkspaceTabKind::FileWorkspace));
    assert!(file.layout.is_none());
    assert_eq!(
        controller.restore_status(&WorkspaceRestoreItemId::Tab(owner_id.clone())),
        Some(WorkspaceRestoreStatus::Pending),
    );

    controller
        .apply_tab_event(WorkspaceTabEvent::Activate(owner_id.clone()))
        .expect("activate owner");
    assert_eq!(controller.snapshot().active_tab_id, Some(owner_id.clone()));
    assert_eq!(controller.snapshot().focused_pane_id, None);
    assert_eq!(
        controller.snapshot().selected_machine_id.as_deref(),
        Some("file-host-machine")
    );
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);
    controller
        .apply_tab_event(WorkspaceTabEvent::RenameTab {
            tab_id: owner_id.clone(),
            title: "Server files".into(),
        })
        .expect("rename owner");
    controller
        .apply_tab_event(WorkspaceTabEvent::CreateGroupForTab {
            tab_id: owner_id.clone(),
            title: "Files".into(),
        })
        .expect("group owner");
    let owner = controller
        .snapshot()
        .terminal_tabs
        .iter()
        .find(|tab| tab.id() == &owner_id)
        .expect("owner remains");
    assert_eq!(owner.title(), "Server files");
    assert!(owner.tab_group_id().is_some());
}

/// When the real receipt of the Root is associated with an incorrect pane/tab ID, it is rejected, and expired layout candidates cannot be submitted.
#[test]
fn stale_resource_receipt_cannot_commit_split_candidate() {
    let snapshot = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let WorkspaceControllerEffect::ResourceOperation(operation) = controller
        .apply_pane_event(
            &tab_id("tab-a"),
            WorkspacePaneEvent::Split {
                pane_id: pane_id("pane-a"),
                direction: SplitDirection::Horizontal,
                before: true,
            },
        )
        .unwrap()
    else {
        panic!("split must request a pane resource");
    };

    assert!(
        controller
            .complete_resource_operation("stale-operation", Ok(()))
            .is_err()
    );
    assert_eq!(controller.snapshot().terminal_panes.len(), 1);
    assert_eq!(
        controller
            .pending_resource_operation()
            .map(|pending| pending.operation_id()),
        Some(operation.operation_id())
    );
}

/// Updates the active pane/target with the new label, and sets it in a dirty state. The Root session is not recreated.
#[test]
fn tab_activation_updates_typed_selection_and_save_candidate() {
    let mut snapshot = one_terminal_snapshot();
    let transfer = WorkspaceSessionTab::SftpTransfer {
        id: tab_id("tab-transfer"),
        tab_group_id: None,
        title: "Transfer".to_owned(),
        machine_id: "machine-remote".to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: None,
        external_launch_id: None,
        initial_left_path: None,
        initial_right_path: None,
        initial_right_selection: None,
    };
    snapshot.terminal_tabs.push(transfer);
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    assert!(matches!(
        controller
            .apply_tab_event(WorkspaceTabEvent::Activate(tab_id("tab-transfer")))
            .unwrap(),
        WorkspaceControllerEffect::Changed { .. }
    ));
    assert_eq!(
        controller.snapshot().active_tab_id,
        Some(tab_id("tab-transfer"))
    );
    assert_eq!(controller.snapshot().focused_pane_id, None);
    assert_eq!(
        controller.snapshot().selected_machine_id.as_deref(),
        Some("machine-remote")
    );
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Dirty
    ));
    let request = controller.begin_save().unwrap().unwrap();
    assert_eq!(
        request.expected_revision,
        WorkspaceSessionExpectedRevision::Revision(WorkspaceSessionRevision::new("revision-a"))
    );
}

/// Tag rearrangement and group migration only modify the typed snapshots. The array indices remain consistent with the stable group IDs from version 3.
#[test]
fn tab_reorder_and_group_move_are_persistable_typed_changes() {
    let mut snapshot = one_terminal_snapshot();
    let group_id = WorkspaceTabGroupId::parse("group-a").unwrap();
    snapshot.tab_groups.insert(
        group_id,
        WorkspaceTabGroup {
            title: "Pinned".to_owned(),
            color: Some(WorkspaceTabGroupColor::Mint),
            collapsed: false,
        },
    );
    snapshot
        .terminal_tabs
        .push(WorkspaceSessionTab::SftpTransfer {
            id: tab_id("tab-transfer"),
            tab_group_id: None,
            title: "Transfer".to_owned(),
            machine_id: "machine-remote".to_owned(),
            left_host_id: None,
            locked_left_host_id: None,
            right_host_id: None,
            external_launch_id: None,
            initial_left_path: None,
            initial_right_path: None,
            initial_right_selection: None,
        });
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    controller
        .apply_tab_event(WorkspaceTabEvent::MoveToGroup {
            tab_id: tab_id("tab-a"),
            group_id: Some("group-a".to_owned()),
        })
        .unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::Reorder {
            tab_id: tab_id("tab-a"),
            target_index: 1,
        })
        .unwrap();

    assert_eq!(
        controller.snapshot().terminal_tabs[0].id(),
        &tab_id("tab-transfer")
    );
    assert_eq!(
        controller.snapshot().terminal_tabs[1].id(),
        &tab_id("tab-a")
    );
    assert_eq!(
        controller.snapshot().terminal_tabs[1]
            .tab_group_id()
            .map(WorkspaceTabGroupId::as_str),
        Some("group-a")
    );
    let request = controller.begin_save().unwrap().unwrap();
    let saved = request.candidate_document.workspace_snapshot().unwrap();
    assert_eq!(saved.terminal_tabs[0].id(), &tab_id("tab-transfer"));
    assert_eq!(saved.terminal_tabs[1].id(), &tab_id("tab-a"));
    let expected_group = WorkspaceTabGroupId::parse("group-a").unwrap();
    assert_eq!(saved.terminal_tabs[1].tab_group_id(), Some(&expected_group));
}

/// For both the front and back drop points, the target positions used should be those after the removal of the original tags. This ensures that the direction of dragging does not affect the semantics of the drop points.
///
/// @author kongweiguang
#[test]
fn explicit_tab_drop_placement_is_stable_when_source_is_before_or_after_target() {
    let mut snapshot = one_terminal_snapshot();
    snapshot.terminal_tabs.extend([
        transfer_tab_with("tab-b", "B", None),
        transfer_tab_with("tab-c", "C", None),
        transfer_tab_with("tab-d", "D", None),
    ]);
    snapshot.validate().expect("drop fixture is valid");
    let original_panes = snapshot.terminal_panes.clone();
    let original_active_tab_id = snapshot.active_tab_id.clone();
    let original_focused_pane_id = snapshot.focused_pane_id.clone();
    let original_selected_machine_id = snapshot.selected_machine_id.clone();

    for (source, target, placement, expected_order) in [
        (
            "tab-a",
            "tab-c",
            TabDropPlacement::Before,
            ["tab-b", "tab-a", "tab-c", "tab-d"],
        ),
        (
            "tab-a",
            "tab-c",
            TabDropPlacement::After,
            ["tab-b", "tab-c", "tab-a", "tab-d"],
        ),
        (
            "tab-c",
            "tab-a",
            TabDropPlacement::Before,
            ["tab-c", "tab-a", "tab-b", "tab-d"],
        ),
        (
            "tab-c",
            "tab-a",
            TabDropPlacement::After,
            ["tab-a", "tab-c", "tab-b", "tab-d"],
        ),
    ] {
        let mut controller = WorkspaceController::from_loaded(
            document_for(&snapshot),
            WorkspaceSessionRevision::new("revision-a"),
        )
        .unwrap();

        controller
            .apply_tab_event(WorkspaceTabEvent::DropOnTab {
                tab_id: tab_id(source),
                target_tab_id: tab_id(target),
                placement,
            })
            .unwrap();

        assert_eq!(
            controller
                .snapshot()
                .terminal_tabs
                .iter()
                .map(|tab| tab.id().as_str())
                .collect::<Vec<_>>(),
            expected_order
        );
        assert_eq!(controller.snapshot().terminal_panes, original_panes);
        assert_eq!(controller.snapshot().active_tab_id, original_active_tab_id);
        assert_eq!(
            controller.snapshot().focused_pane_id,
            original_focused_pane_id
        );
        assert_eq!(
            controller.snapshot().selected_machine_id,
            original_selected_machine_id
        );
    }
}

/// The explicit start and end points are determined based on the stable target ID during cross-group operations. The migration targets remain within their respective groups, while maintaining their active status and identity.
///
/// @author kongweiguang
#[test]
fn cross_group_drop_honors_placement_and_preserves_session_identity() {
    let mut snapshot = one_terminal_snapshot();
    let group_a = WorkspaceTabGroupId::parse("group-a").unwrap();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut snapshot.terminal_tabs[0] {
        *tab_group_id = Some(group_a.clone());
    }
    snapshot.terminal_tabs.extend([
        transfer_tab_with("tab-b", "B", Some("group-a")),
        transfer_tab_with("tab-c", "C", Some("group-b")),
        transfer_tab_with("tab-d", "D", Some("group-b")),
        transfer_tab_with("tab-u", "Ungrouped", None),
    ]);
    snapshot.tab_groups.insert(
        group_a.clone(),
        WorkspaceTabGroup {
            title: "A".to_owned(),
            color: Some(WorkspaceTabGroupColor::Blue),
            collapsed: false,
        },
    );
    snapshot.tab_groups.insert(
        WorkspaceTabGroupId::parse("group-b").unwrap(),
        WorkspaceTabGroup {
            title: "B".to_owned(),
            color: Some(WorkspaceTabGroupColor::Mint),
            collapsed: true,
        },
    );
    snapshot.validate().expect("drop fixture is valid");
    let original_panes = snapshot.terminal_panes.clone();
    let original_active_tab_id = snapshot.active_tab_id.clone();
    let original_focused_pane_id = snapshot.focused_pane_id.clone();
    let original_selected_machine_id = snapshot.selected_machine_id.clone();
    let (original_terminal_machine_id, original_terminal_layout) = match &snapshot.terminal_tabs[0]
    {
        WorkspaceSessionTab::Terminal {
            machine_id, layout, ..
        } => (machine_id.clone(), layout.clone()),
        _ => unreachable!("tab-a is the terminal fixture"),
    };

    for (placement, expected_order) in [
        (
            TabDropPlacement::Before,
            ["tab-b", "tab-a", "tab-c", "tab-d", "tab-u"],
        ),
        (
            TabDropPlacement::After,
            ["tab-b", "tab-c", "tab-a", "tab-d", "tab-u"],
        ),
    ] {
        let mut controller = WorkspaceController::from_loaded(
            document_for(&snapshot),
            WorkspaceSessionRevision::new("revision-a"),
        )
        .unwrap();

        assert!(matches!(
            controller
                .apply_tab_event(WorkspaceTabEvent::DropOnTab {
                    tab_id: tab_id("tab-a"),
                    target_tab_id: tab_id("tab-c"),
                    placement,
                })
                .unwrap(),
            WorkspaceControllerEffect::Changed { .. }
        ));

        let updated = controller.snapshot();
        assert_eq!(
            updated
                .terminal_tabs
                .iter()
                .map(|tab| tab.id().as_str())
                .collect::<Vec<_>>(),
            expected_order
        );
        assert_eq!(
            updated
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == &tab_id("tab-a"))
                .and_then(WorkspaceSessionTab::tab_group_id)
                .map(WorkspaceTabGroupId::as_str),
            Some("group-b")
        );
        let moved_terminal = updated
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == &tab_id("tab-a"))
            .expect("moved terminal remains present");
        let WorkspaceSessionTab::Terminal {
            machine_id, layout, ..
        } = moved_terminal
        else {
            unreachable!("drop preserves the tab kind")
        };
        assert_eq!(machine_id, &original_terminal_machine_id);
        assert_eq!(layout, &original_terminal_layout);
        assert!(updated.tab_groups.contains_key(&group_a));
        assert_eq!(updated.terminal_panes, original_panes);
        assert_eq!(updated.active_tab_id, original_active_tab_id);
        assert_eq!(updated.focused_pane_id, original_focused_pane_id);
        assert_eq!(updated.selected_machine_id, original_selected_machine_id);
    }
}

/// If ungrouped tags are dragged in, the source group will be exited. When members leave the group, any group definitions that are no longer visible to users will also be cleared away.
///
/// @author kongweiguang
#[test]
fn drop_on_ungrouped_tab_cleans_the_empty_source_group() {
    let mut snapshot = one_terminal_snapshot();
    let group_id = WorkspaceTabGroupId::parse("group-a").unwrap();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut snapshot.terminal_tabs[0] {
        *tab_group_id = Some(group_id.clone());
    }
    snapshot
        .terminal_tabs
        .push(transfer_tab_with("tab-u", "Ungrouped", None));
    snapshot.tab_groups.insert(
        group_id.clone(),
        WorkspaceTabGroup {
            title: "Last member".to_owned(),
            color: Some(WorkspaceTabGroupColor::Amber),
            collapsed: true,
        },
    );
    snapshot.validate().expect("drop fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    controller
        .apply_tab_event(WorkspaceTabEvent::DropOnTab {
            tab_id: tab_id("tab-a"),
            target_tab_id: tab_id("tab-u"),
            placement: TabDropPlacement::After,
        })
        .unwrap();

    assert_eq!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-u", "tab-a"]
    );
    assert!(controller.snapshot().tab_groups.is_empty());
    assert!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .all(|tab| tab.tab_group_id().is_none())
    );
}

/// The trailing blank space moves all terminals within the group to the end of the ungrouped
/// section, resulting in only one snapshot change and one CAS request. The identity comparison only
/// removes the group references that are expected to be changed, while ensuring that the data of
/// the remaining terminals is not recreated or reattached.
///
/// @author kongweiguang
#[test]
fn trailing_drop_ungroups_and_appends_after_existing_ungrouped_tabs_once() {
    let mut snapshot = one_terminal_snapshot();
    let group_id = WorkspaceTabGroupId::parse("group-a").unwrap();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut snapshot.terminal_tabs[0] {
        *tab_group_id = Some(group_id.clone());
    }
    snapshot
        .terminal_tabs
        .push(transfer_tab_with("tab-b", "B", None));
    snapshot.tab_groups.insert(
        group_id.clone(),
        WorkspaceTabGroup {
            title: "A group".to_owned(),
            color: Some(WorkspaceTabGroupColor::Blue),
            collapsed: false,
        },
    );
    snapshot.validate().expect("tail-drop fixture is valid");
    let original_panes = snapshot.terminal_panes.clone();
    let original_active_tab_id = snapshot.active_tab_id.clone();
    let original_focused_pane_id = snapshot.focused_pane_id.clone();
    let original_selected_machine_id = snapshot.selected_machine_id.clone();
    let mut expected_terminal = snapshot.terminal_tabs[0].clone();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut expected_terminal {
        *tab_group_id = None;
    }
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    let effect = controller
        .apply_tab_event(WorkspaceTabEvent::MoveToUngroupedEnd(tab_id("tab-a")))
        .unwrap();
    let WorkspaceControllerEffect::Changed { generation } = effect else {
        panic!("tail drop must commit its combined reorder and ungrouping")
    };

    let updated = controller.snapshot();
    assert_eq!(
        updated
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-b", "tab-a"]
    );
    assert!(
        updated
            .terminal_tabs
            .iter()
            .all(|tab| tab.tab_group_id().is_none())
    );
    assert!(
        updated.tab_groups.is_empty(),
        "empty source group is removed"
    );
    assert_eq!(updated.terminal_tabs[1], expected_terminal);
    assert_eq!(updated.terminal_panes, original_panes);
    assert_eq!(updated.active_tab_id, original_active_tab_id);
    assert_eq!(updated.focused_pane_id, original_focused_pane_id);
    assert_eq!(updated.selected_machine_id, original_selected_machine_id);

    let save = controller
        .begin_save()
        .unwrap()
        .expect("the combined change produces one save request");
    assert_eq!(save.generation, generation);
    assert_eq!(
        save.candidate_document
            .workspace_snapshot()
            .unwrap()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-b", "tab-a"]
    );
    assert!(
        controller.begin_save().unwrap().is_none(),
        "an in-flight tail drop cannot emit a second CAS request"
    );
}

/// Even when there are no ungrouped tags, the sources still will be placed at the end of the projection list. Additionally, empty source groups will be removed.
///
/// @author kongweiguang
#[test]
fn trailing_drop_works_without_existing_ungrouped_target() {
    let mut snapshot = one_terminal_snapshot();
    let group_a = WorkspaceTabGroupId::parse("group-a").unwrap();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut snapshot.terminal_tabs[0] {
        *tab_group_id = Some(group_a.clone());
    }
    snapshot
        .terminal_tabs
        .push(transfer_tab_with("tab-b", "B", Some("group-b")));
    snapshot.tab_groups.insert(
        group_a.clone(),
        WorkspaceTabGroup {
            title: "A".to_owned(),
            color: Some(WorkspaceTabGroupColor::Blue),
            collapsed: false,
        },
    );
    let group_b = WorkspaceTabGroupId::parse("group-b").unwrap();
    snapshot.tab_groups.insert(
        group_b.clone(),
        WorkspaceTabGroup {
            title: "B".to_owned(),
            color: Some(WorkspaceTabGroupColor::Mint),
            collapsed: false,
        },
    );
    snapshot
        .validate()
        .expect("group-only tail-drop fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    assert!(matches!(
        controller
            .apply_tab_event(WorkspaceTabEvent::MoveToUngroupedEnd(tab_id("tab-a")))
            .unwrap(),
        WorkspaceControllerEffect::Changed { .. }
    ));
    assert_eq!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-b", "tab-a"]
    );
    assert!(
        controller.snapshot().terminal_tabs[1]
            .tab_group_id()
            .is_none()
    );
    assert!(!controller.snapshot().tab_groups.contains_key(&group_a));
    assert!(controller.snapshot().tab_groups.contains_key(&group_b));
}

/// Tags that are not grouped at the end will not generate persistent changes. Expired sources will fail and will not affect the snapshot.
///
/// @author kongweiguang
#[test]
fn trailing_drop_at_end_is_noop_and_stale_source_is_unchanged() {
    let mut snapshot = one_terminal_snapshot();
    let group_id = WorkspaceTabGroupId::parse("group-a").unwrap();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut snapshot.terminal_tabs[0] {
        *tab_group_id = Some(group_id.clone());
    }
    snapshot
        .terminal_tabs
        .push(transfer_tab_with("tab-b", "B", None));
    snapshot.tab_groups.insert(
        group_id,
        WorkspaceTabGroup {
            title: "A group".to_owned(),
            color: Some(WorkspaceTabGroupColor::Blue),
            collapsed: false,
        },
    );
    snapshot.validate().expect("ungrouped fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let original = controller.snapshot().clone();

    assert_eq!(
        controller
            .apply_tab_event(WorkspaceTabEvent::MoveToUngroupedEnd(tab_id("tab-b")))
            .unwrap(),
        WorkspaceControllerEffect::Unchanged
    );
    assert_eq!(controller.snapshot(), &original);
    assert!(controller.begin_save().unwrap().is_none());

    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::MoveToUngroupedEnd(tab_id("tab-stale")))
            .is_err()
    );
    assert_eq!(controller.snapshot(), &original);
    assert_eq!(
        controller.persistence_state(),
        &WorkspacePersistenceState::Clean
    );
    assert!(controller.begin_save().unwrap().is_none());
}

/// Drag-and-drop operations within the same group are sorted based on matching tags. No group definitions that are still in use will be removed, and no changes will be made to the identities of any resources.
///
/// @author kongweiguang
#[test]
fn drop_within_same_group_reorders_without_changing_group_membership() {
    let mut snapshot = grouped_tabs_snapshot();
    snapshot.terminal_tabs[2] = transfer_tab_with("tab-c", "C", Some("group-a"));
    snapshot
        .validate()
        .expect("same-group drop fixture is valid");
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    controller
        .apply_tab_event(WorkspaceTabEvent::DropOnTab {
            tab_id: tab_id("tab-c"),
            target_tab_id: tab_id("tab-a"),
            placement: TabDropPlacement::Before,
        })
        .unwrap();

    assert_eq!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-c", "tab-a", "tab-b", "tab-d"]
    );
    assert!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .take(3)
            .all(|tab| tab
                .tab_group_id()
                .is_some_and(|id| id.as_str() == "group-a"))
    );
    assert!(
        controller
            .snapshot()
            .tab_groups
            .contains_key(&WorkspaceTabGroupId::parse("group-a").unwrap())
    );
}

/// Both self-touch and source/target failures do not affect the snapshot, ensuring that late UI events do not alter the state of the new workspace.
///
/// @author kongweiguang
#[test]
fn self_or_stale_tab_drop_leaves_snapshot_unchanged() {
    let snapshot = grouped_tabs_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let original = controller.snapshot().clone();

    assert_eq!(
        controller
            .apply_tab_event(WorkspaceTabEvent::DropOnTab {
                tab_id: tab_id("tab-a"),
                target_tab_id: tab_id("tab-a"),
                placement: TabDropPlacement::Before,
            })
            .unwrap(),
        WorkspaceControllerEffect::Unchanged
    );
    assert_eq!(controller.snapshot(), &original);
    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::DropOnTab {
                tab_id: tab_id("tab-missing"),
                target_tab_id: tab_id("tab-a"),
                placement: TabDropPlacement::Before,
            })
            .is_err()
    );
    assert_eq!(controller.snapshot(), &original);
    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::DropOnTab {
                tab_id: tab_id("tab-a"),
                target_tab_id: tab_id("tab-missing"),
                placement: TabDropPlacement::Before,
            })
            .is_err()
    );
    assert_eq!(controller.snapshot(), &original);
}

/// Create a new named group. The system will then consider the existing v3 aggregation and CAS candidates for selection. If there are duplicate names, a business error will be reported, and the root node will be used to handle such errors.
#[test]
fn tab_group_creation_is_named_and_persistable() {
    let snapshot = one_terminal_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    assert!(matches!(
        controller
            .apply_tab_event(WorkspaceTabEvent::CreateGroupForTab {
                tab_id: tab_id("tab-a"),
                title: "  远程主机  ".to_owned(),
            })
            .unwrap(),
        WorkspaceControllerEffect::Changed { .. }
    ));
    let (group_id, group) = controller.snapshot().tab_groups.iter().next().unwrap();
    assert!(group_id.as_str().starts_with("group-"));
    assert_eq!(group.title, "远程主机");
    assert_eq!(group.color, Some(WorkspaceTabGroupColor::Blue));
    assert!(!group.collapsed);

    let request = controller.begin_save().unwrap().unwrap();
    let saved = request.candidate_document.workspace_snapshot().unwrap();
    assert_eq!(saved.tab_groups, controller.snapshot().tab_groups);

    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::CreateGroupForTab {
                tab_id: tab_id("tab-a"),
                title: "远程主机".to_owned(),
            })
            .is_err()
    );
}

/// Chrome/Edge Interlaced Groups: The intermediate tags are kept in their original positions when grouped together, and can be moved closer to the target group. The entire group can be moved around by stepping or dragging.
///
/// @author kongweiguang
#[test]
fn chrome_style_interleaved_groups_keep_position_and_support_step_and_tab_drop() {
    let mut snapshot = one_terminal_snapshot();
    snapshot.terminal_tabs.extend([
        transfer_tab_with("tab-b", "B", None),
        transfer_tab_with("tab-c", "C", None),
        transfer_tab_with("tab-d", "D", None),
    ]);
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    // Group the items under the middle tab-b: Group them in place, without moving to the far left.
    controller
        .apply_tab_event(WorkspaceTabEvent::CreateGroupForTab {
            tab_id: tab_id("tab-b"),
            title: "Middle".to_owned(),
        })
        .unwrap();
    let middle_group_id = controller.tab_group_projections()[0].id.clone();
    assert_eq!(
        controller
            .tab_projections()
            .iter()
            .map(|tab| (tab.id.as_str(), tab.group_id.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("tab-a", None),
            ("tab-b", Some(middle_group_id.as_str())),
            ("tab-c", None),
            ("tab-d", None),
        ]
    );

    // Move the regular tab “tab-a” on the left side to the Middle group: It should be added at the end of the group, rather than being moved to the far left.
    controller
        .apply_tab_event(WorkspaceTabEvent::MoveToGroup {
            tab_id: tab_id("tab-a"),
            group_id: Some(middle_group_id.clone()),
        })
        .unwrap();
    assert_eq!(
        controller
            .tab_projections()
            .iter()
            .map(|tab| (tab.id.as_str(), tab.group_id.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("tab-b", Some(middle_group_id.as_str())),
            ("tab-a", Some(middle_group_id.as_str())),
            ("tab-c", None),
            ("tab-d", None),
        ]
    );

    // Move the entire group to the right, so that it overlaps with the area on the right side of tab-c.
    controller
        .apply_tab_event(WorkspaceTabEvent::MoveGroupStep {
            group_id: middle_group_id.clone(),
            direction: kerminal_ui::features::workspace_tabs::GroupTabMoveDirection::Later,
        })
        .unwrap();
    assert_eq!(
        controller
            .tab_projections()
            .iter()
            .map(|tab| tab.id.as_str())
            .collect::<Vec<_>>(),
        vec!["tab-c", "tab-b", "tab-a", "tab-d"]
    );

    // Drag and drop the entire group to the end of the ordinary tabs, under the tab-d label.
    controller
        .apply_tab_event(WorkspaceTabEvent::DropGroupOnTab {
            group_id: middle_group_id,
            target_tab_id: tab_id("tab-d"),
            placement: TabDropPlacement::After,
        })
        .unwrap();
    assert_eq!(
        controller
            .tab_projections()
            .iter()
            .map(|tab| tab.id.as_str())
            .collect::<Vec<_>>(),
        vec!["tab-c", "tab-d", "tab-b", "tab-a"]
    );
}

/// When a menu item is removed, moved to another group, reorganized into a new group, or the member who last used that item is no longer part of the group, the empty group will be automatically cleared. Additionally, when creating a new group, items will be randomly assigned to avoid color conflicts.
///
/// @author kongweiguang
#[test]
fn all_group_exit_paths_prune_empty_groups_and_custom_hex_color_is_validated() {
    let mut snapshot = one_terminal_snapshot();
    snapshot
        .terminal_tabs
        .push(transfer_tab_with("tab-b", "B", None));
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    // Creating the first group (automatically assigned to “Blue”).
    controller
        .apply_tab_event(WorkspaceTabEvent::CreateGroupForTab {
            tab_id: tab_id("tab-a"),
            title: "First".to_owned(),
        })
        .unwrap();
    let first_id = controller.tab_group_projections()[0].id.clone();
    assert_eq!(
        controller.tab_group_projections()[0].color,
        Some(WorkspaceTabGroupColor::Blue)
    );

    // Create a second group (automatically avoid Blue, choose Mint).
    controller
        .apply_tab_event(WorkspaceTabEvent::CreateGroupForTab {
            tab_id: tab_id("tab-b"),
            title: "Second".to_owned(),
        })
        .unwrap();
    let second = controller
        .tab_group_projections()
        .into_iter()
        .find(|group| group.title.as_ref() == "Second")
        .unwrap();
    assert_eq!(second.color, Some(WorkspaceTabGroupColor::Mint));

    // The custom hexadecimal color specification must be in lowercase. Invalid values will be rejected.
    controller
        .apply_tab_event(WorkspaceTabEvent::SetGroupColor {
            group_id: second.id.clone(),
            color: Some(WorkspaceTabGroupColor::Custom("#FF66AA".to_owned())),
        })
        .unwrap();
    assert_eq!(
        controller.snapshot().tab_groups[&WorkspaceTabGroupId::parse(&second.id).unwrap()].color,
        Some(WorkspaceTabGroupColor::Custom("#ff66aa".to_owned()))
    );
    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::SetGroupColor {
                group_id: second.id.clone(),
                color: Some(WorkspaceTabGroupColor::Custom("not-a-hex".to_owned())),
            })
            .is_err()
    );

    // The "Move to Group" menu option empties the First folder -> Automatically clears First folder.
    controller
        .apply_tab_event(WorkspaceTabEvent::MoveToGroup {
            tab_id: tab_id("tab-a"),
            group_id: Some(second.id.clone()),
        })
        .unwrap();
    assert!(
        !controller
            .snapshot()
            .tab_groups
            .contains_key(&WorkspaceTabGroupId::parse(&first_id).unwrap())
    );

    // The "Move out of group" option allows members to leave one by one. When the last member leaves, Second will be automatically cleared away.
    controller
        .apply_tab_event(WorkspaceTabEvent::MoveToGroup {
            tab_id: tab_id("tab-a"),
            group_id: None,
        })
        .unwrap();
    assert!(
        controller
            .snapshot()
            .tab_groups
            .contains_key(&WorkspaceTabGroupId::parse(&second.id).unwrap())
    );
    controller
        .apply_tab_event(WorkspaceTabEvent::MoveToGroup {
            tab_id: tab_id("tab-b"),
            group_id: None,
        })
        .unwrap();
    assert!(controller.snapshot().tab_groups.is_empty());

    // Closing empty groups after the last tag is removed from a single-member group – submitting the cancellation request will automatically clean up those empty groups.
    controller
        .apply_tab_event(WorkspaceTabEvent::CreateGroupForTab {
            tab_id: tab_id("tab-b"),
            title: "Closing".to_owned(),
        })
        .unwrap();
    let effect = controller
        .apply_tab_event(WorkspaceTabEvent::Close(tab_id("tab-b")))
        .unwrap();
    let WorkspaceControllerEffect::ResourceOperation(
        kerminal_ui::features::workspace_controller::WorkspaceResourceOperation::CloseTab {
            operation_id,
            ..
        },
    ) = effect
    else {
        panic!("closing last group tab should emit CloseTab resource operation");
    };
    controller
        .complete_resource_operation(&operation_id, Ok(()))
        .unwrap();
    assert!(controller.snapshot().tab_groups.is_empty());
}

/// In v3, the order of grouping is determined by the order in which the tags appear. Any rearrangements will result in a standardization of the array structure, while the order of tags within each group remains unchanged.
#[test]
fn group_order_is_derived_from_tabs_and_reordering_is_persistable() {
    let mut snapshot = one_terminal_snapshot();
    let group_a = WorkspaceTabGroupId::parse("group-a").unwrap();
    let group_b = WorkspaceTabGroupId::parse("group-b").unwrap();
    if let WorkspaceSessionTab::Terminal { tab_group_id, .. } = &mut snapshot.terminal_tabs[0] {
        *tab_group_id = Some(group_b.clone());
    }
    snapshot.terminal_tabs.extend([
        transfer_tab_with("tab-b", "B", Some("group-a")),
        transfer_tab_with("tab-c", "C", Some("group-b")),
        transfer_tab_with("tab-d", "D", None),
    ]);
    snapshot.tab_groups.insert(
        group_a.clone(),
        WorkspaceTabGroup {
            title: "A".to_owned(),
            color: None,
            collapsed: false,
        },
    );
    snapshot.tab_groups.insert(
        group_b.clone(),
        WorkspaceTabGroup {
            title: "B".to_owned(),
            color: Some(WorkspaceTabGroupColor::Teal),
            collapsed: true,
        },
    );
    snapshot.tab_groups.insert(
        WorkspaceTabGroupId::parse("group-empty").unwrap(),
        WorkspaceTabGroup {
            title: "Empty".to_owned(),
            color: None,
            collapsed: false,
        },
    );
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    assert_eq!(
        controller
            .tab_projections()
            .iter()
            .map(|tab| tab.id.clone())
            .collect::<Vec<_>>(),
        [
            tab_id("tab-a"),
            tab_id("tab-c"),
            tab_id("tab-b"),
            tab_id("tab-d")
        ]
    );
    assert_eq!(
        controller
            .tab_group_projections()
            .iter()
            .map(|group| group.id.as_str())
            .collect::<Vec<_>>(),
        ["group-b", "group-a", "group-empty"]
    );

    controller
        .apply_tab_event(WorkspaceTabEvent::MoveGroup {
            group_id: "group-a".to_owned(),
            before_group_id: Some("group-b".to_owned()),
        })
        .unwrap();

    assert_eq!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().clone())
            .collect::<Vec<_>>(),
        [
            tab_id("tab-b"),
            tab_id("tab-a"),
            tab_id("tab-c"),
            tab_id("tab-d")
        ]
    );
    assert_eq!(
        controller
            .tab_group_projections()
            .iter()
            .map(|group| group.id.as_str())
            .collect::<Vec<_>>(),
        ["group-a", "group-b", "group-empty"]
    );
    assert_eq!(
        controller.snapshot().tab_groups[&group_b].color,
        Some(WorkspaceTabGroupColor::Teal)
    );
    assert!(controller.snapshot().tab_groups[&group_b].collapsed);
}

/// Tag renaming, group metadata editing, and ungrouping only affect the fields known to the snapshot, without causing any loss of other group attributes or member tags.
#[test]
fn tab_group_metadata_and_ungroup_are_complete_typed_operations() {
    let snapshot = grouped_tabs_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    controller
        .apply_tab_event(WorkspaceTabEvent::RenameTab {
            tab_id: tab_id("tab-b"),
            title: "Build host".to_owned(),
        })
        .unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::RenameGroup {
            group_id: "group-a".to_owned(),
            title: "Production".to_owned(),
        })
        .unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::SetGroupColor {
            group_id: "group-a".to_owned(),
            color: Some(WorkspaceTabGroupColor::Amber),
        })
        .unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::SetGroupCollapsed {
            group_id: "group-a".to_owned(),
            collapsed: true,
        })
        .unwrap();

    let group_id = WorkspaceTabGroupId::parse("group-a").unwrap();
    let group = &controller.snapshot().tab_groups[&group_id];
    assert_eq!(group.title, "Production");
    assert_eq!(group.color, Some(WorkspaceTabGroupColor::Amber));
    assert!(group.collapsed);
    assert_eq!(controller.snapshot().terminal_tabs[1].title(), "Build host");

    controller
        .apply_tab_event(WorkspaceTabEvent::Ungroup("group-a".to_owned()))
        .unwrap();
    assert!(!controller.snapshot().tab_groups.contains_key(&group_id));
    assert!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .all(|tab| tab.tab_group_id().is_none())
    );
}

/// The batch processing failed at the current stage. Only those items with valid click semantics and remaining IDs will be processed. If the retry succeeds, the next task will be initiated.
#[test]
fn close_batch_stops_on_failure_and_retries_only_the_fixed_remainder() {
    let snapshot = grouped_tabs_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let original = WorkspaceCloseBatchIntent::Group {
        group_id: "group-a".to_owned(),
        tab_ids: vec![tab_id("tab-a"), tab_id("tab-b"), tab_id("tab-c")],
    };
    let WorkspaceControllerEffect::ResourceOperation(first) = controller
        .apply_tab_event(WorkspaceTabEvent::CloseBatch(original.clone()))
        .unwrap()
    else {
        panic!("closing a populated group must wait for tab resource acknowledgement");
    };
    assert!(matches!(
        &first,
        WorkspaceResourceOperation::CloseTab {
            tab_id: actual_tab_id,
            ..
        } if actual_tab_id == &tab_id("tab-a")
    ));
    controller
        .complete_resource_operation(first.operation_id(), Ok(()))
        .unwrap();
    let second = controller
        .advance_close_batch()
        .unwrap()
        .expect("the next fixed target must start only after the first close ACK");
    assert!(matches!(
        &second,
        WorkspaceResourceOperation::CloseTab {
            tab_id: actual_tab_id,
            ..
        } if actual_tab_id == &tab_id("tab-b")
    ));
    assert!(matches!(
        controller
            .complete_resource_operation(
                second.operation_id(),
                Err(WorkspaceRestoreFailure::ResourceFailure),
            )
            .unwrap(),
        WorkspaceControllerEffect::Unchanged
    ));
    assert_eq!(controller.pending_close_batch_remaining_count(), Some(2));
    assert_eq!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().clone())
            .collect::<Vec<_>>(),
        [tab_id("tab-b"), tab_id("tab-c"), tab_id("tab-d")]
    );

    assert!(controller.retry_pending_close_batch(&original).is_none());
    let remainder = WorkspaceCloseBatchIntent::Group {
        group_id: "group-a".to_owned(),
        tab_ids: vec![tab_id("tab-b"), tab_id("tab-c")],
    };
    assert_eq!(
        controller.retry_pending_close_batch(&remainder),
        Some(second.clone())
    );
    let expanded_remainder = WorkspaceCloseBatchIntent::Group {
        group_id: "group-a".to_owned(),
        tab_ids: vec![tab_id("tab-b"), tab_id("tab-c"), tab_id("tab-d")],
    };
    assert!(
        controller
            .retry_pending_close_batch(&expanded_remainder)
            .is_none()
    );
    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::Close(tab_id("tab-d")))
            .is_err(),
        "a failed batch holds the reducer until the current resource is retried"
    );

    controller
        .complete_resource_operation(second.operation_id(), Ok(()))
        .unwrap();
    let third = controller.advance_close_batch().unwrap().unwrap();
    assert!(matches!(
        &third,
        WorkspaceResourceOperation::CloseTab {
            tab_id: actual_tab_id,
            ..
        } if actual_tab_id == &tab_id("tab-c")
    ));
    controller
        .complete_resource_operation(third.operation_id(), Ok(()))
        .unwrap();
    assert!(controller.advance_close_batch().unwrap().is_none());
    assert_eq!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().clone())
            .collect::<Vec<_>>(),
        [tab_id("tab-d")]
    );
    assert!(
        !controller
            .snapshot()
            .tab_groups
            .contains_key(&WorkspaceTabGroupId::parse("group-a").unwrap())
    );
}

/// An empty group does not create orphaned objects. To delete the directory metadata associated with it, simply disable the group.
#[test]
fn closing_an_empty_group_deletes_its_metadata_without_resource_work() {
    let mut snapshot = grouped_tabs_snapshot();
    let empty_group = WorkspaceTabGroupId::parse("group-empty").unwrap();
    snapshot.tab_groups.insert(
        empty_group.clone(),
        WorkspaceTabGroup {
            title: "Empty".to_owned(),
            color: None,
            collapsed: false,
        },
    );
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    assert!(matches!(
        controller
            .apply_tab_event(WorkspaceTabEvent::CloseBatch(
                WorkspaceCloseBatchIntent::Group {
                    group_id: "group-empty".to_owned(),
                    tab_ids: Vec::new(),
                },
            ))
            .unwrap(),
        WorkspaceControllerEffect::Changed { .. }
    ));
    assert!(!controller.snapshot().tab_groups.contains_key(&empty_group));
    assert!(controller.pending_resource_operation().is_none());
}

/// After confirming that the popover is open, if the group members change, the controller will reject the old click snapshot without closing any tags.
#[test]
fn stale_close_group_snapshot_is_rejected_after_membership_changes() {
    let snapshot = grouped_tabs_snapshot();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::MoveToGroup {
            tab_id: tab_id("tab-d"),
            group_id: Some("group-a".to_owned()),
        })
        .unwrap();
    let stale_intent = WorkspaceCloseBatchIntent::Group {
        group_id: "group-a".to_owned(),
        tab_ids: vec![tab_id("tab-a"), tab_id("tab-b"), tab_id("tab-c")],
    };

    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::CloseBatch(stale_intent))
            .is_err()
    );
    assert_eq!(controller.snapshot().terminal_tabs.len(), 4);
    assert!(controller.pending_resource_operation().is_none());
}

/// To close the right side and other areas, it is necessary to use the exact anchor snapshot in the display order. The target cannot be expanded by the controller.
#[test]
fn close_right_and_close_others_require_exact_anchor_snapshots() {
    let snapshot = grouped_tabs_snapshot();
    let new_controller = || {
        WorkspaceController::from_loaded(
            document_for(&snapshot),
            WorkspaceSessionRevision::new("revision-a"),
        )
        .unwrap()
    };
    let close_right = WorkspaceCloseBatchIntent::ToRight {
        anchor_tab_id: tab_id("tab-a"),
        tab_ids: vec![tab_id("tab-b"), tab_id("tab-c"), tab_id("tab-d")],
    };
    let mut controller = new_controller();
    let WorkspaceControllerEffect::ResourceOperation(first_right) = controller
        .apply_tab_event(WorkspaceTabEvent::CloseBatch(close_right.clone()))
        .unwrap()
    else {
        panic!("a non-empty right-side close must start the first exact target");
    };
    assert!(matches!(
        &first_right,
        WorkspaceResourceOperation::CloseTab {
            tab_id: actual_tab_id,
            ..
        } if actual_tab_id == &tab_id("tab-b")
    ));

    let mut stale_right = new_controller();
    assert!(
        stale_right
            .apply_tab_event(WorkspaceTabEvent::CloseBatch(
                WorkspaceCloseBatchIntent::ToRight {
                    anchor_tab_id: tab_id("tab-a"),
                    tab_ids: vec![tab_id("tab-b"), tab_id("tab-c")],
                }
            ))
            .is_err()
    );
    assert!(stale_right.pending_resource_operation().is_none());

    let close_others = WorkspaceCloseBatchIntent::Others {
        keep_tab_id: tab_id("tab-b"),
        tab_ids: vec![tab_id("tab-a"), tab_id("tab-c"), tab_id("tab-d")],
    };
    let mut controller = new_controller();
    let WorkspaceControllerEffect::ResourceOperation(first_others) = controller
        .apply_tab_event(WorkspaceTabEvent::CloseBatch(close_others))
        .unwrap()
    else {
        panic!("a non-empty close-others action must start the first exact target");
    };
    assert!(matches!(
        &first_others,
        WorkspaceResourceOperation::CloseTab {
            tab_id: actual_tab_id,
            ..
        } if actual_tab_id == &tab_id("tab-a")
    ));
}

/// In the layout, moving menus involves exchanging adjacent members based on stable identities. The boundaries or expiration targets of groups remain unchanged, as does the session and layout owner.
///
/// @author kongweiguang
#[test]
fn move_within_group_uses_stable_id_and_preserves_terminal_resources() {
    let snapshot = grouped_tabs_snapshot();
    let original_panes = snapshot.terminal_panes.clone();
    let original_active_tab_id = snapshot.active_tab_id.clone();
    let original_focused_pane_id = snapshot.focused_pane_id.clone();
    let original_selected_machine_id = snapshot.selected_machine_id.clone();
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    assert!(matches!(
        controller
            .apply_tab_event(WorkspaceTabEvent::MoveWithinGroup {
                tab_id: tab_id("tab-b"),
                group_id: "group-a".to_owned(),
                direction: GroupTabMoveDirection::Earlier,
            })
            .unwrap(),
        WorkspaceControllerEffect::Changed { .. }
    ));
    assert_eq!(
        controller
            .snapshot()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-b", "tab-a", "tab-c", "tab-d"]
    );
    assert_eq!(controller.snapshot().terminal_panes, original_panes);
    assert_eq!(controller.snapshot().active_tab_id, original_active_tab_id);
    assert_eq!(
        controller.snapshot().focused_pane_id,
        original_focused_pane_id
    );
    assert_eq!(
        controller.snapshot().selected_machine_id,
        original_selected_machine_id
    );

    assert!(matches!(
        controller
            .apply_tab_event(WorkspaceTabEvent::MoveWithinGroup {
                tab_id: tab_id("tab-b"),
                group_id: "group-a".to_owned(),
                direction: GroupTabMoveDirection::Later,
            })
            .unwrap(),
        WorkspaceControllerEffect::Changed { .. }
    ));
    assert_eq!(
        controller.snapshot().terminal_tabs[0].id(),
        &tab_id("tab-a")
    );

    controller
        .apply_tab_event(WorkspaceTabEvent::MoveToGroup {
            tab_id: tab_id("tab-b"),
            group_id: None,
        })
        .unwrap();
    assert!(
        controller
            .apply_tab_event(WorkspaceTabEvent::MoveWithinGroup {
                tab_id: tab_id("tab-b"),
                group_id: "group-a".to_owned(),
                direction: GroupTabMoveDirection::Earlier,
            })
            .is_err()
    );
}

/// Batchly disable reused resources within the group scope, and reject any changes or forged retention group snapshots.
///
/// @author kongweiguang
#[test]
fn group_scoped_close_batches_validate_membership_and_start_exact_targets() {
    let snapshot = grouped_tabs_snapshot();
    let close_outside = WorkspaceCloseBatchIntent::OutsideGroup {
        group_id: "group-a".to_owned(),
        keep_tab_ids: vec![tab_id("tab-a"), tab_id("tab-b"), tab_id("tab-c")],
        tab_ids: vec![tab_id("tab-d")],
    };
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let WorkspaceControllerEffect::ResourceOperation(outside_operation) = controller
        .apply_tab_event(WorkspaceTabEvent::CloseBatch(close_outside.clone()))
        .unwrap()
    else {
        panic!("close outside group must use the existing resource close pipeline");
    };
    assert!(matches!(
        &outside_operation,
        WorkspaceResourceOperation::CloseTab { tab_id: actual, .. }
            if actual == &tab_id("tab-d")
    ));
    controller
        .complete_resource_operation(
            outside_operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();
    assert_eq!(
        controller.retry_pending_close_batch(&close_outside),
        Some(outside_operation.clone()),
        "retry must preserve the same group identity and exact remaining target"
    );

    let stale_outside = WorkspaceCloseBatchIntent::OutsideGroup {
        group_id: "group-a".to_owned(),
        keep_tab_ids: vec![tab_id("tab-a"), tab_id("tab-b")],
        tab_ids: vec![tab_id("tab-c"), tab_id("tab-d")],
    };
    let mut stale_controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    assert!(
        stale_controller
            .apply_tab_event(WorkspaceTabEvent::CloseBatch(stale_outside))
            .is_err()
    );
    assert!(stale_controller.pending_resource_operation().is_none());

    let close_group_others = WorkspaceCloseBatchIntent::GroupOthers {
        group_id: "group-a".to_owned(),
        keep_tab_id: tab_id("tab-b"),
        tab_ids: vec![tab_id("tab-a"), tab_id("tab-c")],
    };
    let mut controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    let WorkspaceControllerEffect::ResourceOperation(group_operation) = controller
        .apply_tab_event(WorkspaceTabEvent::CloseBatch(close_group_others.clone()))
        .unwrap()
    else {
        panic!("close same-group others must use the existing resource close pipeline");
    };
    assert!(matches!(
        &group_operation,
        WorkspaceResourceOperation::CloseTab { tab_id: actual, .. }
            if actual == &tab_id("tab-a")
    ));
    controller
        .complete_resource_operation(
            group_operation.operation_id(),
            Err(WorkspaceRestoreFailure::ResourceFailure),
        )
        .unwrap();
    assert_eq!(
        controller.retry_pending_close_batch(&close_group_others),
        Some(group_operation.clone()),
        "group-others retry must retain its group and keep-tab anchors"
    );

    let invalid_group_anchor = WorkspaceCloseBatchIntent::GroupOthers {
        group_id: "group-a".to_owned(),
        keep_tab_id: tab_id("tab-d"),
        tab_ids: vec![tab_id("tab-a"), tab_id("tab-c")],
    };
    let mut stale_controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();
    assert!(
        stale_controller
            .apply_tab_event(WorkspaceTabEvent::CloseBatch(invalid_group_anchor))
            .is_err()
    );
    assert!(stale_controller.pending_resource_operation().is_none());
}

/// The drag-and-drop candidates still reuse the CAS for saving the gate status; unknown submissions must be explicitly read-back. Only after confirming that no submission has been made can a retry be allowed.
#[test]
fn unknown_save_requires_readback_before_explicit_retry() {
    let mut controller = WorkspaceController::from_missing().unwrap();
    let mut snapshot = one_terminal_snapshot();
    snapshot
        .terminal_tabs
        .push(transfer_tab_with("tab-b", "B", None));
    controller.synchronize_snapshot(snapshot.clone()).unwrap();
    controller
        .apply_tab_event(WorkspaceTabEvent::DropOnTab {
            tab_id: tab_id("tab-a"),
            target_tab_id: tab_id("tab-b"),
            placement: TabDropPlacement::After,
        })
        .unwrap();
    let request = controller.begin_save().unwrap().unwrap();
    assert_eq!(
        request
            .candidate_document
            .workspace_snapshot()
            .unwrap()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-b", "tab-a"]
    );
    controller
        .finish_save(
            &request.request_id,
            WorkspaceSessionSaveOutcome::OutcomeUnknown,
        )
        .unwrap();

    assert!(controller.begin_save().unwrap().is_none());
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::OutcomeUnknown { .. }
    ));
    controller
        .resolve_unknown_readback(WorkspaceSessionLoad::Missing)
        .unwrap();
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
    ));
    controller.retry_after_readback().unwrap();
    let retry = controller.begin_save().unwrap().unwrap();
    assert_eq!(
        retry.expected_revision,
        WorkspaceSessionExpectedRevision::Missing
    );
    assert_eq!(
        retry
            .candidate_document
            .workspace_snapshot()
            .unwrap()
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().as_str())
            .collect::<Vec<_>>(),
        ["tab-b", "tab-a"]
    );
}

/// The missing target clearly failed during loading; the Root cannot be used as a default local target for reconnection.
#[test]
fn restore_status_preserves_unavailable_target_failure() {
    let mut snapshot = one_terminal_snapshot();
    snapshot.terminal_panes[0].target = None;
    let controller = WorkspaceController::from_loaded(
        document_for(&snapshot),
        WorkspaceSessionRevision::new("revision-a"),
    )
    .unwrap();

    assert_eq!(
        controller.restore_status(&WorkspaceRestoreItemId::Pane(pane_id("pane-a"))),
        Some(WorkspaceRestoreStatus::Failed(
            WorkspaceRestoreFailure::MissingTarget
        ))
    );
}
