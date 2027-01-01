//! Workspace CAS use cases covering safe merge, concurrent conflicts, and unknown commit outcomes.
//!
//! @author kongweiguang

use std::{collections::VecDeque, sync::Arc};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    workspace::{
        WorkspaceMachineStatus, WorkspacePaneMode, WorkspaceSessionDocument,
        WorkspaceSessionExpectedRevision, WorkspaceSessionLoad, WorkspaceSessionPane,
        WorkspaceSessionRepository, WorkspaceSessionRevision, WorkspaceSessionSaveOutcome,
        WorkspaceSessionService, WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    identity::{PaneId, TabId},
    workspace::TerminalLayoutNode,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
enum SaveResponse {
    Conflict,
    Saved(WorkspaceSessionRevision),
    OutcomeUnknown,
}

#[derive(Clone)]
struct SaveRecord {
    document: WorkspaceSessionDocument,
    expected: WorkspaceSessionExpectedRevision,
}

struct FakeRepository {
    latest: WorkspaceSessionLoad,
    responses: Mutex<VecDeque<SaveResponse>>,
    saves: Mutex<Vec<SaveRecord>>,
    load_count: Mutex<usize>,
}

impl FakeRepository {
    /// Save explicit load snapshots and per-write acknowledgements; tests never touch disk or user configuration directories.
    fn new(latest: WorkspaceSessionLoad, responses: Vec<SaveResponse>) -> Self {
        Self {
            latest,
            responses: Mutex::new(responses.into()),
            saves: Mutex::new(Vec::new()),
            load_count: Mutex::new(0),
        }
    }
}

#[async_trait]
impl WorkspaceSessionRepository for FakeRepository {
    /// Return the post-conflict snapshot preset by the use case, simulating data written by another process between CAS attempts.
    async fn load(&self, cancellation: CancellationToken) -> AppResult<WorkspaceSessionLoad> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test cancelled"));
        }
        *self.load_count.lock().await += 1;
        Ok(self.latest.clone())
    }

    /// Record the full candidate and CAS baseline, then return a definite conflict, save, or unknown result per scenario.
    async fn save(
        &self,
        cancellation: CancellationToken,
        document: &WorkspaceSessionDocument,
        expected_revision: WorkspaceSessionExpectedRevision,
    ) -> AppResult<WorkspaceSessionRevision> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test cancelled"));
        }
        self.saves.lock().await.push(SaveRecord {
            document: document.clone(),
            expected: expected_revision,
        });
        match self.responses.lock().await.pop_front() {
            Some(SaveResponse::Conflict) => Err(AppError::conflict("test CAS conflict")),
            Some(SaveResponse::Saved(revision)) => Ok(revision),
            Some(SaveResponse::OutcomeUnknown) => {
                Err(AppError::outcome_unknown("test commit unknown"))
            }
            None => Err(AppError::conflict("unexpected extra save")),
        }
    }
}

/// Build formal application documents; all tests verify CAS state transitions in the in-memory repository.
fn document(value: Value) -> WorkspaceSessionDocument {
    WorkspaceSessionDocument::try_from_value(value).expect("test document should be valid v3")
}

/// Append one local terminal after the given typed snapshot so consecutive saves pass through the real v3 pane codec.
fn append_local_terminal(snapshot: &mut WorkspaceSessionSnapshot, suffix: &str, prompt: &str) {
    let pane_id = PaneId::parse(&format!("pane-{suffix}")).expect("valid pane ID");
    let tab_id = TabId::parse(&format!("tab-{suffix}")).expect("valid tab ID");
    let title = format!("Terminal {suffix}");
    snapshot.terminal_panes.push(WorkspaceSessionPane {
        id: pane_id.clone(),
        title: title.clone(),
        machine_id: "local".to_owned(),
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
        prompt: prompt.to_owned(),
        status: WorkspaceMachineStatus::Online,
        latency_ms: None,
        local_machine_scope: None,
        output_history: None,
    });
    snapshot.terminal_tabs.push(WorkspaceSessionTab::Terminal {
        id: tab_id.clone(),
        tab_group_id: None,
        title,
        machine_id: "local".to_owned(),
        layout: TerminalLayoutNode::Pane {
            pane_id: pane_id.clone(),
        },
    });
    snapshot.active_tab_id = Some(tab_id);
    snapshot.focused_pane_id = Some(pane_id);
    snapshot
        .validate()
        .expect("fixture snapshot should be valid");
}

/// First creation only uses Missing CAS; when externally only root extensions are added, retry merges extensions and keeps the new revision.
/// @author kongweiguang
#[tokio::test]
async fn first_save_safely_merges_unknown_fields_after_missing_cas_conflict() {
    let base = WorkspaceSessionDocument::empty_v3();
    let base_snapshot = base.workspace_snapshot().unwrap();
    let mut desired = base_snapshot.clone();
    desired.selected_machine_id = Some("machine-a".to_owned());

    let mut latest_value = WorkspaceSessionDocument::empty_v3().into_value();
    latest_value["futureRoot"] = json!({"writer": "other process"});
    let latest_revision = WorkspaceSessionRevision::new("revision-latest");
    let repository = Arc::new(FakeRepository::new(
        WorkspaceSessionLoad::Loaded {
            document: document(latest_value),
            revision: latest_revision.clone(),
        },
        vec![
            SaveResponse::Conflict,
            SaveResponse::Saved(WorkspaceSessionRevision::new("revision-saved")),
        ],
    ));
    let service = WorkspaceSessionService::new(repository.clone());

    let outcome = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &base,
            WorkspaceSessionExpectedRevision::Missing,
            &base_snapshot,
            &desired,
        )
        .await
        .unwrap();

    let WorkspaceSessionSaveOutcome::Saved {
        revision,
        document: committed,
    } = outcome
    else {
        panic!("the merged write must report its committed document");
    };
    assert_eq!(revision, WorkspaceSessionRevision::new("revision-saved"));
    let saves = repository.saves.lock().await;
    assert_eq!(committed, saves[1].document);
    assert_eq!(saves.len(), 2);
    assert_eq!(saves[0].expected, WorkspaceSessionExpectedRevision::Missing);
    assert_eq!(
        saves[1].expected,
        WorkspaceSessionExpectedRevision::Revision(latest_revision)
    );
    assert_eq!(
        saves[1].document.as_value()["futureRoot"]["writer"],
        json!("other process")
    );
    assert_eq!(
        saves[1].document.as_value()["selectedMachineId"],
        json!("machine-a")
    );
}

/// Latest owned field changes represent a real layout conflict; the application must preserve runtime state and stop after one write.
#[tokio::test]
async fn owned_snapshot_change_is_reported_as_conflict_without_retry() {
    let base = WorkspaceSessionDocument::empty_v3();
    let base_snapshot = base.workspace_snapshot().unwrap();
    let mut desired = base_snapshot.clone();
    desired.selected_machine_id = Some("machine-local".to_owned());

    let mut latest_value = WorkspaceSessionDocument::empty_v3().into_value();
    latest_value["selectedMachineId"] = json!("machine-external");
    let repository = Arc::new(FakeRepository::new(
        WorkspaceSessionLoad::Loaded {
            document: document(latest_value),
            revision: WorkspaceSessionRevision::new("revision-external"),
        },
        vec![SaveResponse::Conflict],
    ));
    let service = WorkspaceSessionService::new(repository.clone());

    let outcome = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &base,
            WorkspaceSessionExpectedRevision::Missing,
            &base_snapshot,
            &desired,
        )
        .await
        .unwrap();

    assert!(matches!(
        outcome,
        WorkspaceSessionSaveOutcome::Conflict {
            latest: WorkspaceSessionLoad::Loaded { .. }
        }
    ));
    assert_eq!(repository.saves.lock().await.len(), 1);
    assert_eq!(*repository.load_count.lock().await, 1);
}

/// Unknown commit outcome goes directly to the readback state machine; no post-load auto-decision or retry is executed.
#[tokio::test]
async fn unknown_commit_is_returned_without_blind_retry() {
    let base = WorkspaceSessionDocument::empty_v3();
    let base_snapshot = base.workspace_snapshot().unwrap();
    let mut desired = base_snapshot.clone();
    desired.selected_machine_id = Some("machine-a".to_owned());
    let repository = Arc::new(FakeRepository::new(
        WorkspaceSessionLoad::Missing,
        vec![SaveResponse::OutcomeUnknown],
    ));
    let service = WorkspaceSessionService::new(repository.clone());

    let outcome = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &base,
            WorkspaceSessionExpectedRevision::Missing,
            &base_snapshot,
            &desired,
        )
        .await
        .unwrap();

    assert_eq!(outcome, WorkspaceSessionSaveOutcome::OutcomeUnknown);
    assert_eq!(repository.saves.lock().await.len(), 1);
    assert_eq!(*repository.load_count.lock().await, 0);
}

/// A cancelled first creation terminates before the repository entry, keeping no-clobber file state unchanged.
#[tokio::test]
async fn cancelled_save_does_not_call_repository() {
    let base = WorkspaceSessionDocument::empty_v3();
    let base_snapshot = base.workspace_snapshot().unwrap();
    let mut desired = base_snapshot.clone();
    desired.selected_machine_id = Some("machine-a".to_owned());
    let repository = Arc::new(FakeRepository::new(
        WorkspaceSessionLoad::Missing,
        vec![SaveResponse::Saved(WorkspaceSessionRevision::new("unused"))],
    ));
    let service = WorkspaceSessionService::new(repository.clone());
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    assert!(
        service
            .save_workspace_snapshot(
                cancellation,
                &base,
                WorkspaceSessionExpectedRevision::Missing,
                &base_snapshot,
                &desired,
            )
            .await
            .is_err()
    );
    assert!(repository.saves.lock().await.is_empty());
}

/// A missing revision may only pair with the canonical missing baseline, never borrowed to overwrite a loaded document.
#[tokio::test]
async fn missing_revision_rejects_nonempty_baseline_before_repository_write() {
    let mut value = WorkspaceSessionDocument::empty_v3().into_value();
    value["futureRoot"] = json!({"preserve": true});
    let base = document(value);
    let base_snapshot = base.workspace_snapshot().unwrap();
    let mut desired = base_snapshot.clone();
    desired.selected_machine_id = Some("machine-a".to_owned());
    let repository = Arc::new(FakeRepository::new(
        WorkspaceSessionLoad::Missing,
        vec![SaveResponse::Saved(WorkspaceSessionRevision::new("unused"))],
    ));
    let service = WorkspaceSessionService::new(repository.clone());

    let error = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &base,
            WorkspaceSessionExpectedRevision::Missing,
            &base_snapshot,
            &desired,
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    assert!(repository.saves.lock().await.is_empty());
}

/// The candidate document after a save acknowledgement must serve as the baseline of the next CAS, including explicit empty prompts used by the UI.
/// @author kongweiguang
#[tokio::test]
async fn saved_candidate_with_empty_prompt_can_be_reused_as_next_baseline() {
    let base = WorkspaceSessionDocument::empty_v3();
    let base_snapshot = base.workspace_snapshot().unwrap();
    let mut first_desired = base_snapshot.clone();
    append_local_terminal(&mut first_desired, "first", "");
    let first_revision = WorkspaceSessionRevision::new("revision-first");
    let second_revision = WorkspaceSessionRevision::new("revision-second");
    let repository = Arc::new(FakeRepository::new(
        WorkspaceSessionLoad::Missing,
        vec![
            SaveResponse::Saved(first_revision.clone()),
            SaveResponse::Saved(second_revision.clone()),
        ],
    ));
    let service = WorkspaceSessionService::new(repository.clone());

    let first_outcome = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &base,
            WorkspaceSessionExpectedRevision::Missing,
            &base_snapshot,
            &first_desired,
        )
        .await
        .unwrap();
    let WorkspaceSessionSaveOutcome::Saved {
        revision,
        document: saved_document,
    } = first_outcome
    else {
        panic!("the first write must return the committed document");
    };
    assert_eq!(revision, first_revision);
    assert_eq!(saved_document, repository.saves.lock().await[0].document);
    assert_eq!(saved_document.workspace_snapshot().unwrap(), first_desired);

    let mut second_desired = first_desired.clone();
    append_local_terminal(&mut second_desired, "second", "");
    let second_outcome = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &saved_document,
            WorkspaceSessionExpectedRevision::Revision(first_revision),
            &first_desired,
            &second_desired,
        )
        .await
        .unwrap();

    let WorkspaceSessionSaveOutcome::Saved { revision, document } = second_outcome else {
        panic!("the second write must return the committed document");
    };
    assert_eq!(revision, second_revision);
    let saves = repository.saves.lock().await;
    assert_eq!(saves.len(), 2);
    assert_eq!(document, saves[1].document);
}

/// The actual auto-merged document is the only correct baseline of the next CAS; root, tab, and pane extensions must never vanish on the second save.
///
/// @author kongweiguang
#[tokio::test]
async fn merged_unknown_fields_survive_the_next_save_using_the_receipt_document() {
    let mut base = WorkspaceSessionDocument::empty_v3();
    let mut base_snapshot = base.workspace_snapshot().unwrap();
    append_local_terminal(&mut base_snapshot, "shared", "");
    base.update_known_fields(&base_snapshot).unwrap();
    let mut external = base.clone().into_value();
    external["futureRoot"] = json!({"writer": "other"});
    external["terminalTabs"][0]["futureTab"] = json!({"keep": 1});
    external["terminalPanes"][0]["futurePane"] = json!({"keep": 2});
    let first_revision = WorkspaceSessionRevision::new("merged-revision");
    let second_revision = WorkspaceSessionRevision::new("next-revision");
    let repository = Arc::new(FakeRepository::new(
        WorkspaceSessionLoad::Loaded {
            document: document(external),
            revision: WorkspaceSessionRevision::new("external-revision"),
        },
        vec![
            SaveResponse::Conflict,
            SaveResponse::Saved(first_revision.clone()),
            SaveResponse::Saved(second_revision.clone()),
        ],
    ));
    let service = WorkspaceSessionService::new(repository.clone());
    let mut first_desired = base_snapshot.clone();
    first_desired.selected_machine_id = Some("first".to_owned());
    let first_outcome = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &base,
            WorkspaceSessionExpectedRevision::Revision(WorkspaceSessionRevision::new("base")),
            &base_snapshot,
            &first_desired,
        )
        .await
        .unwrap();
    let WorkspaceSessionSaveOutcome::Saved {
        revision,
        document: committed,
    } = first_outcome
    else {
        panic!("the merged save must return its exact committed document");
    };
    assert_eq!(revision, first_revision);
    assert_eq!(committed.workspace_snapshot().unwrap(), first_desired);
    assert_eq!(committed, repository.saves.lock().await[1].document);

    let mut second_desired = first_desired.clone();
    second_desired.selected_machine_id = Some("second".to_owned());
    let second_outcome = service
        .save_workspace_snapshot(
            CancellationToken::new(),
            &committed,
            WorkspaceSessionExpectedRevision::Revision(revision),
            &first_desired,
            &second_desired,
        )
        .await
        .unwrap();
    let WorkspaceSessionSaveOutcome::Saved {
        revision,
        document: next,
    } = second_outcome
    else {
        panic!("the next save must return its exact committed document");
    };
    assert_eq!(revision, second_revision);
    assert_eq!(next.workspace_snapshot().unwrap(), second_desired);
    assert_eq!(next.as_value()["futureRoot"]["writer"], json!("other"));
    assert_eq!(
        next.as_value()["terminalTabs"][0]["futureTab"]["keep"],
        json!(1)
    );
    assert_eq!(
        next.as_value()["terminalPanes"][0]["futurePane"]["keep"],
        json!(2)
    );
    let saves = repository.saves.lock().await;
    assert_eq!(saves.len(), 3);
    assert_eq!(next, saves[2].document);
    assert_eq!(
        saves[2].expected,
        WorkspaceSessionExpectedRevision::Revision(first_revision)
    );
}

/// The current reader no longer fabricates values for missing/null prompts, avoiding treating incomplete sessions as saveable state after load.
///
/// @author kongweiguang
#[test]
fn missing_or_null_prompt_is_rejected_by_current_reader() {
    let base = WorkspaceSessionDocument::empty_v3();
    let mut snapshot = base.workspace_snapshot().unwrap();
    append_local_terminal(&mut snapshot, "legacy", "");
    let mut candidate = base;
    candidate.update_known_fields(&snapshot).unwrap();

    let mut missing = candidate.clone().into_value();
    missing["terminalPanes"][0]
        .as_object_mut()
        .unwrap()
        .remove("prompt");
    assert!(WorkspaceSessionDocument::try_from_value(missing).is_err());

    let mut null = candidate.into_value();
    null["terminalPanes"][0]["prompt"] = Value::Null;
    assert!(WorkspaceSessionDocument::try_from_value(null).is_err());
}
