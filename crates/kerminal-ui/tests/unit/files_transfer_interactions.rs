//! The waiting feedback for the transfer button, source switching, and empty queue layout have returned to normal.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use gpui_kit::{MouseButton, TestAppContext, VisualTestContext, px, size};
use kerminal_application::{
    AppError, AppResult,
    transfers::{
        InMemoryTransferRecoveryRepository, TransferBackend, TransferCleanupState,
        TransferExecutionContext, TransferExecutionError, TransferExecutionFailure,
        TransferExecutionResult, TransferOrigin, TransferQueueOptions, TransferRecoveryInspection,
        TransferRecoveryRecord, TransferRecoveryRepository, TransferResourceCleanup,
        TransferService, TransferStagingOwnership,
    },
};
use kerminal_domain::{
    files::{
        ConflictPolicy, DirectoryListing, FileEndpoint, FileEntryKind, TransferFailureKind,
        TransferKind, TransferRequest, TransferStatus, TransferTask,
    },
    identity::{HostId, TransferId},
};
use tokio::runtime::Runtime;

use super::action_test_support as support;

/// Proceed with the independent runtime and UI frames until the authoritative confirmation is visible. If the timeout occurs, the process will fail directly, without pretending to complete due to a fixed delay.
///
/// @author kongweiguang
fn wait_until(
    runtime: &Runtime,
    visual: &mut VisualTestContext,
    mut ready: impl FnMut(&mut VisualTestContext) -> bool,
) {
    for _ in 0..200 {
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
        support::draw(visual);
        if ready(visual) {
            return;
        }
    }
    panic!("transfer UI receipt did not settle");
}

/// Use the actual button placement to trigger clicks, ensuring that tests cover both drawing-related actions and event-based interactions.
///
/// @author kongweiguang
fn click_button(visual: &mut VisualTestContext, id: &str) {
    let bounds = visual.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id.to_owned().into())
            .filter(|button| button.visible())
            .expect("transfer button is visible")
            .bounds()
    });
    visual.simulate_mouse_move(bounds.center(), None, Default::default());
    visual.simulate_mouse_down(bounds.center(), MouseButton::Left, Default::default());
    visual.simulate_mouse_up(bounds.center(), MouseButton::Left, Default::default());
    support::draw(visual);
}

/// When the target in the same directory is missing, remove the old selections. After publishing, you can then select the target. If the directory reading fails, the actual error message will still be displayed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn locate_destination_selects_only_existing_target_and_keeps_read_errors(app: &mut TestAppContext) {
    let parent = support::remote_endpoint(&HostId::new(), "/srv/uploads");
    let first = support::remote_entry(&parent, "old-one", FileEntryKind::File);
    let second = support::remote_entry(&parent, "old-two", FileEntryKind::File);
    let target = support::remote_entry(&parent, "jdk-21.0.2", FileEntryKind::Directory);
    let id = TransferId::new();
    let mut summary = TransferTask::queued(
        id.clone(),
        TransferRequest {
            source: FileEndpoint::Local {
                path: "jdk-21.0.2".into(),
            },
            destination: target.endpoint.clone(),
            kind: TransferKind::Directory,
            conflict_policy: ConflictPolicy::Rename,
            idle_timeout_seconds: None,
        },
    )
    .expect("valid transfer request")
    .summary();
    summary.status = TransferStatus::Transferring;
    let initial_first = first.clone();
    let initial_second = second.clone();
    let (runtime, pane, mutations, visual) =
        support::window_fixture(app, parent.clone(), move |pane| {
            pane.compact_layout = true;
            pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
            pane.queue_watch_started = true;
            pane.transfer_rows = vec![summary];
            support::seed_listing(pane, 1, 1, vec![initial_first.clone(), initial_second]);
            pane.panels[1].selected = Some(initial_first);
            pane.panels[1]
                .selection
                .select_all(&["old-one".into(), "old-two".into()]);
        });
    *mutations.directory_listing.lock().unwrap() = Some(DirectoryListing {
        directory: parent.clone(),
        entries: vec![first.clone(), second.clone()],
    });
    let button = format!("files-locate-destination-{id}");
    click_button(visual, &button);
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            pane.read(cx).panels[1].generation > 1 && !pane.read(cx).panels[1].loading
        })
    });
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        let panel = &pane.panels[1];
        assert_eq!(panel.endpoint, parent);
        assert!(panel.selected.is_none());
        assert!(!panel.selection.contains("old-one"));
        assert!(!panel.selection.contains("old-two"));
        assert!(pane.status.is_none());
    });

    *mutations.directory_listing.lock().unwrap() = Some(DirectoryListing {
        directory: parent.clone(),
        entries: vec![first, second, target.clone()],
    });
    let generation = visual.update(|_, cx| pane.read(cx).panels[1].generation);
    click_button(visual, &button);
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            pane.read(cx).panels[1].generation > generation && !pane.read(cx).panels[1].loading
        })
    });
    visual.update(|_, cx| {
        let panel = &pane.read(cx).panels[1];
        assert_eq!(
            panel.selected.as_ref().map(|entry| &entry.endpoint),
            Some(&target.endpoint)
        );
        assert!(panel.selection.contains("jdk-21.0.2"));
        assert!(!panel.selection.contains("old-one"));
        assert!(!panel.selection.contains("old-two"));
    });

    *mutations.directory_listing.lock().unwrap() = None;
    let generation = visual.update(|_, cx| pane.read(cx).panels[1].generation);
    click_button(visual, &button);
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            pane.read(cx).panels[1].generation > generation && !pane.read(cx).panels[1].loading
        })
    });
    visual.update(|_, cx| {
        let panel = &pane.read(cx).panels[1];
        assert!(panel.directory_error.is_some());
        assert_eq!(panel.failed_directory.as_ref(), Some(&parent));
    });
}

/// The workspace restoration still requires selecting the saved items. If the target is missing, the original restoration prompt will be retained.
///
/// @author kongweiguang
#[gpui_kit::test]
fn missing_restored_selection_still_reports_unavailable(app: &mut TestAppContext) {
    let parent = support::remote_endpoint(&HostId::new(), "/srv/restored");
    let (runtime, pane, mutations, visual) = support::window_fixture(app, parent.clone(), |_| {});
    *mutations.directory_listing.lock().unwrap() = Some(DirectoryListing {
        directory: parent.clone(),
        entries: Vec::new(),
    });
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.open_workspace_transfer(
                FileEndpoint::Local {
                    path: "left".into(),
                },
                Some(parent),
                None,
                Some("missing".into()),
                cx,
            )
            .expect("restore valid workspace");
        });
    });
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).panels[1].loading)
    });
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert!(matches!(
            pane.status.as_deref(),
            Some("恢复的选择项当前不可用。" | "The restored selection is no longer available.")
        ));
    });
}

/// The "Controllable Cleanup" owner allows for retries after test failures, without accessing actual connections or files.
struct RetryCleanupOwner {
    allowed: AtomicBool,
    attempts: AtomicUsize,
    released: AtomicBool,
}

#[async_trait::async_trait]
impl TransferResourceCleanup for RetryCleanupOwner {
    /// After the first failure, if the same owner is still used, the resource will only be confirmed to have been released when explicit permission is granted.
    ///
    /// @author kongweiguang
    async fn cleanup_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        if !self.allowed.load(Ordering::Acquire) {
            return Err(AppError::timeout("fixture cleanup"));
        }
        self.released.store(true, Ordering::Release);
        Ok(())
    }
}

/// The first transmission should carry the owner information that needs to be cleared. Subsequent operations must ensure that the owner has been released by then.
struct RetryCleanupBackend {
    owner: Arc<RetryCleanupOwner>,
    attempts: AtomicUsize,
    retryable: bool,
}

#[async_trait::async_trait]
impl TransferBackend for RetryCleanupBackend {
    /// The independent testing queue only uses local placeholder endpoints and does not access system files.
    ///
    /// @author kongweiguang
    fn supports(&self, _: &TransferRequest) -> bool {
        true
    }

    /// Each attempt may fail and need to be retried. This is used to verify that the actions after clearing the previous gate are transferred to the latest successor.
    ///
    /// @author kongweiguang
    async fn execute(
        &self,
        context: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        let attempt = self.attempts.fetch_add(1, Ordering::AcqRel);
        let cleanup = if attempt == 0 {
            TransferCleanupState::pending(self.owner.clone())
        } else {
            if self.retryable {
                assert!(self.owner.released.load(Ordering::Acquire));
            }
            TransferCleanupState::Released
        };
        Err(TransferExecutionError::Failed(
            TransferExecutionFailure::new(
                TransferFailureKind::Connection,
                self.retryable,
                false,
                None,
                Some(context.request.destination),
                cleanup,
            )
            .with_safe_message("fixture transfer failure"),
        ))
    }
}

/// If the cleanup fails, no subsequent buttons can be created. Once the cleanup is successful, the old buttons will disappear. If the cleanup fails again in the future, users can try again from their own cards.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_transfer_retry_waits_for_cleanup_and_can_retry_after_cleanup_failure(
    app: &mut TestAppContext,
) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/retry-cleanup");
    let (runtime, pane, _, visual) = support::window_fixture(app, directory, |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.queue_watch_started = true;
    });
    let owner = Arc::new(RetryCleanupOwner {
        allowed: AtomicBool::new(false),
        attempts: AtomicUsize::new(0),
        released: AtomicBool::new(false),
    });
    let backend = Arc::new(RetryCleanupBackend {
        owner: owner.clone(),
        attempts: AtomicUsize::new(0),
        retryable: true,
    });
    let transfers = TransferService::new(
        vec![backend.clone()],
        runtime.handle().clone(),
        TransferQueueOptions::default(),
    )
    .expect("isolated transfer queue");
    let origin = TransferOrigin::SharedWorkbench;
    let failed = runtime.block_on(async {
        let task = transfers
            .enqueue_for_origin(
                TransferRequest {
                    source: FileEndpoint::Local {
                        path: "source".into(),
                    },
                    destination: FileEndpoint::Local {
                        path: "destination".into(),
                    },
                    kind: TransferKind::File,
                    conflict_policy: ConflictPolicy::Rename,
                    idle_timeout_seconds: None,
                },
                origin.clone(),
                None,
            )
            .await
            .expect("enqueue fixture");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(summary) = transfers.get_settled(&task.id).await.unwrap() {
                    break summary;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("fixture transfer settles")
    });
    assert!(failed.retryable && failed.cleanup_pending);
    let id = failed.id.clone();
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.transfers = transfers.clone();
            pane.transfer_origin = Some(origin);
            pane.transfer_rows = vec![failed];
            cx.notify();
        });
    });
    support::draw(visual);
    let retry = format!("files-retry-{id}");
    click_button(visual, &retry);
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).queue.is_retrying_transfer(&id))
    });
    assert_eq!(owner.attempts.load(Ordering::Acquire), 1);
    assert_eq!(backend.attempts.load(Ordering::Acquire), 1);
    let failed_again = runtime.block_on(transfers.get(&id)).unwrap();
    assert!(failed_again.cleanup_pending);
    assert!(failed_again.retry_successor.is_none());

    owner.allowed.store(true, Ordering::Release);
    click_button(visual, &retry);
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).queue.is_retrying_transfer(&id))
    });
    assert!(owner.released.load(Ordering::Acquire));
    let original = runtime.block_on(transfers.get(&id)).unwrap();
    assert!(!original.cleanup_pending);
    let successor = original.retry_successor.expect("retry creates successor");
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while transfers.get_settled(&successor).await.unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("successor settles");
    });
    visual.update(|_, cx| pane.update(cx, |pane, cx| pane.reload_transfers(cx)));
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            pane.read(cx)
                .transfer_rows
                .iter()
                .any(|row| row.id == successor && row.status == TransferStatus::Failed)
        })
    });
    visual.update(|window, _| {
        assert!(gpui_kit::base::test_support::find(window, &[], &retry.into()).is_none());
    });
    click_button(visual, &format!("files-retry-{successor}"));
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).queue.is_retrying_transfer(&successor))
    });
    assert_eq!(backend.attempts.load(Ordering::Acquire), 3);
}

/// The cleanup failed and the original owner was retained. If it succeeded, only the source data was removed, and no more renders were performed to restore the copy. The complete evidence remains archived.
///
/// @author kongweiguang
#[gpui_kit::test]
fn history_clear_retries_terminal_cleanup_and_preserves_other_origins(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/history-cleanup");
    let (runtime, pane, _, visual) = support::window_fixture(app, directory, |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.queue_watch_started = true;
    });
    let owner = Arc::new(RetryCleanupOwner {
        allowed: AtomicBool::new(false),
        attempts: AtomicUsize::new(0),
        released: AtomicBool::new(false),
    });
    let backend = Arc::new(RetryCleanupBackend {
        owner: owner.clone(),
        attempts: AtomicUsize::new(0),
        retryable: false,
    });
    let transfers = TransferService::new(
        vec![backend],
        runtime.handle().clone(),
        TransferQueueOptions::default(),
    )
    .expect("isolated transfer queue");
    let origin = TransferOrigin::SharedWorkbench;
    let (failed, other) = runtime.block_on(async {
        let request = TransferRequest {
            source: FileEndpoint::Local {
                path: "source".into(),
            },
            destination: FileEndpoint::Local {
                path: "destination".into(),
            },
            kind: TransferKind::File,
            conflict_policy: ConflictPolicy::Rename,
            idle_timeout_seconds: None,
        };
        let task = transfers
            .enqueue_for_origin(request.clone(), origin.clone(), None)
            .await
            .expect("enqueue fixture");
        let settled = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(summary) = transfers.get_settled(&task.id).await.unwrap() {
                    break summary;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("fixture settles");
        // Another source continues to use the placeholder backend without IO. This cleanup should avoid selecting it due to the same endpoint.
        let other = transfers
            .enqueue(request)
            .await
            .expect("enqueue other origin");
        (settled, other)
    });
    assert!(!failed.retryable && failed.cleanup_pending);
    let id = failed.id.clone();
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.transfers = transfers.clone();
            pane.transfer_origin = Some(origin.clone());
            pane.transfer_rows = vec![failed];
            cx.notify();
        });
    });
    support::draw(visual);
    click_button(visual, "files-transfer-clear-completed");
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).queue.is_clearing_for_origin(Some(&origin)))
    });
    assert_eq!(owner.attempts.load(Ordering::Acquire), 1);
    assert!(
        runtime
            .block_on(transfers.get(&id))
            .unwrap()
            .cleanup_pending
    );
    visual.update(|_, cx| assert!(pane.read(cx).status.is_some()));

    owner.allowed.store(true, Ordering::Release);
    click_button(visual, "files-transfer-clear-completed");
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            !pane.queue.is_clearing_for_origin(Some(&origin)) && !pane.queue.recovery_list_loading
        })
    });
    assert!(owner.released.load(Ordering::Acquire));
    assert!(runtime.block_on(transfers.get(&id)).is_err());
    assert!(runtime.block_on(transfers.get(&other.id)).is_ok());
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert!(pane.status.is_none());
        assert!(pane.transfer_rows.is_empty());
        assert!(pane.transfer_recovery_rows.is_empty());
    });
    let archived = runtime
        .block_on(transfers.list_archived_recovery(
            None,
            10,
            tokio_util::sync::CancellationToken::new(),
        ))
        .unwrap();
    assert_eq!(archived.records.len(), 1);
    assert_eq!(archived.records[0].id, id);
    assert!(!archived.records[0].cleanup_pending);

    // It is compatible with the previous approach, which only removed the cleanup paths related to Live versions. In other words, backups of evidence that were not yet processed can still be retrieved from the same top-level entry point.
    let orphan = runtime.block_on(async {
        let task = transfers
            .enqueue_for_origin(archived.records[0].request.clone(), origin.clone(), None)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while transfers.get_settled(&task.id).await.unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        transfers
            .clear_completed_for_origin(&origin, tokio_util::sync::CancellationToken::new())
            .await
            .unwrap();
        task.id
    });
    visual.update(|_, cx| pane.update(cx, |pane, cx| pane.reload_transfers(cx)));
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).queue.recovery_list_loading)
    });
    visual.update(|_, cx| assert_eq!(pane.read(cx).transfer_recovery_rows[0].id, orphan));
    click_button(visual, "files-transfer-clear-completed");
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            !pane.queue.is_clearing_history() && !pane.queue.recovery_list_loading
        })
    });
    visual.update(|_, cx| assert!(pane.read(cx).transfer_recovery_rows.is_empty()));
}

/// The records related to orphans must be deleted from their respective directories. Similarly, old records that contain pending cleanup tasks can also be manually archived.
///
/// @author kongweiguang
#[gpui_kit::test]
fn orphan_recovery_row_deletes_through_its_own_action(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/recovery-delete");
    let (runtime, pane, _, visual) = support::window_fixture(app, directory, |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.queue_watch_started = true;
    });
    let origin = TransferOrigin::SharedWorkbench;
    let id = TransferId::new();
    let request = TransferRequest {
        source: FileEndpoint::Local {
            path: "source".into(),
        },
        destination: FileEndpoint::Local {
            path: "destination".into(),
        },
        kind: TransferKind::File,
        conflict_policy: ConflictPolicy::Rename,
        idle_timeout_seconds: None,
    };
    // The placeholder will no longer keep the results that have not been confirmed or cleared from occupying permanent positions; all evidence will still be archived manually.
    let record = TransferRecoveryRecord {
        id: id.clone(),
        origin: Some(origin.clone()),
        request: request.clone(),
        drag_staging: false,
        actual_destination: Some(request.destination.clone()),
        checkpoint: None,
        staging_ownership: vec![TransferStagingOwnership {
            staging_destination: FileEndpoint::Local {
                path: "staging.partial".into(),
            },
            actual_destination: request.destination.clone(),
            staging_owner: id.clone(),
            staging_token: "fixture".into(),
        }],
        cleanup_pending: true,
        commit_unknown: false,
        inspection: TransferRecoveryInspection::Insufficient,
        archived: false,
    };
    let repository = Arc::new(InMemoryTransferRecoveryRepository::default());
    runtime
        .block_on(repository.upsert(record, tokio_util::sync::CancellationToken::new()))
        .expect("fixture recovery record is stored");
    let owner = Arc::new(RetryCleanupOwner {
        allowed: AtomicBool::new(true),
        attempts: AtomicUsize::new(0),
        released: AtomicBool::new(false),
    });
    let policy = kerminal_application::transfers::SftpTransferPolicyStore::new(
        kerminal_application::preferences::SftpPerformanceSettings::default(),
    )
    .expect("fixture policy store");
    let transfers = TransferService::new_with_recovery_repository(
        vec![Arc::new(RetryCleanupBackend {
            owner,
            attempts: AtomicUsize::new(0),
            retryable: true,
        })],
        runtime.handle().clone(),
        TransferQueueOptions::default(),
        policy,
        repository.clone(),
        None,
    )
    .expect("isolated transfer queue");
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.transfers = transfers.clone();
            pane.transfer_origin = Some(origin.clone());
            pane.queue_watch_started = true;
            pane.reload_transfers(cx);
        });
    });
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            !pane.queue.recovery_list_loading
                && pane.transfer_rows.is_empty()
                && pane.transfer_recovery_rows.iter().any(|row| row.id == id)
        })
    });
    click_button(visual, &format!("files-transfer-dismiss-{id}"));
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            !pane.queue.is_dismissing_recovery(&id) && pane.transfer_recovery_rows.is_empty()
        })
    });
    visual.update(|_, cx| assert!(pane.read(cx).status.is_none()));
    let archived = runtime
        .block_on(transfers.list_archived_recovery(
            None,
            10,
            tokio_util::sync::CancellationToken::new(),
        ))
        .expect("archive remains readable");
    assert_eq!(archived.records.len(), 1);
    assert_eq!(archived.records[0].id, id);
    assert!(archived.records[0].cleanup_pending);
    assert_eq!(archived.records[0].staging_ownership.len(), 1);
}

/// Failed cards only indicate the number of retries that are available. For cases where the submission is unknown, no retry options or recovery measures can be displayed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_card_hides_maintenance_actions_and_unknown_commit_retry(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/failed-card");
    let id = TransferId::new();
    let request = TransferRequest {
        source: FileEndpoint::Local {
            path: "source".into(),
        },
        destination: support::remote_endpoint(&HostId::new(), "/srv/failed-card/target"),
        kind: TransferKind::File,
        conflict_policy: ConflictPolicy::Rename,
        idle_timeout_seconds: None,
    };
    let mut summary = TransferTask::queued(id.clone(), request.clone())
        .unwrap()
        .summary();
    summary.status = TransferStatus::Failed;
    summary.retryable = true;
    summary.cleanup_pending = true;
    summary.safe_error = Some("fixture transfer failure".into());
    let recovery = TransferRecoveryRecord {
        id: id.clone(),
        origin: Some(TransferOrigin::SharedWorkbench),
        request,
        drag_staging: false,
        actual_destination: None,
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: true,
        commit_unknown: false,
        inspection: TransferRecoveryInspection::Insufficient,
        archived: false,
    };
    let (runtime, pane, _, visual) = support::window_fixture(app, directory, move |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.queue_watch_started = true;
        pane.transfer_rows = vec![summary];
        pane.transfer_recovery_rows = vec![recovery];
    });
    visual.simulate_resize(size(px(800.), px(600.)));
    support::draw(visual);
    visual.update(|window, _| {
        let visible = |id: String| {
            gpui_kit::base::test_support::find(window, &[], &id.into())
                .filter(|element| element.visible())
                .is_some()
        };
        assert!(visible(format!("files-retry-{id}")));
        for removed in [
            format!("files-retry-cleanup-{id}"),
            format!("files-locate-destination-{id}"),
            format!("recovery-inspect-{id}"),
            format!("recovery-locate-{id}"),
            format!("recovery-archive-{id}"),
            format!("recovery-staging-{id}"),
        ] {
            assert!(!visible(removed));
        }
    });
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.transfer_rows[0].failure_kind = Some(TransferFailureKind::CommitUnknown);
            pane.transfer_recovery_rows[0].commit_unknown = true;
            cx.notify();
        });
    });
    support::draw(visual);
    visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &format!("files-retry-{id}").into(),)
                .is_none()
        );
    });
    let _runtime = runtime;
}

/// Refreshing and clearing empty queues only changes the button's state. There should be no additional text messages, and any subsequent errors should not automatically reveal old details.
///
/// @author kongweiguang
#[gpui_kit::test]
fn empty_transfer_refresh_and_cleanup_keep_header_height(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/empty-transfer-queue");
    let (runtime, pane, _, visual) = support::window_fixture(app, directory, |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.queue_watch_started = true;
    });
    for width in [800., 1400.] {
        visual.simulate_resize(size(px(width), px(600.)));
        support::draw(visual);
        let idle = visual.debug_bounds("files-transfer-queue").unwrap();
        visual.update(|_, cx| {
            pane.update(cx, |pane, cx| {
                pane.queue.recovery_list_loading = true;
                cx.notify();
            });
        });
        support::draw(visual);
        let refreshing = visual.debug_bounds("files-transfer-queue").unwrap();
        assert_eq!(refreshing.size.height, idle.size.height);
        visual.update(|_, cx| {
            pane.update(cx, |pane, cx| {
                pane.queue.recovery_list_loading = false;
                cx.notify();
            });
        });
        support::draw(visual);
    }
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.status = Some("previous cleanup details".into());
            pane.status_details_expanded = true;
            pane.clear_completed_transfer_history(cx);
        });
    });
    support::draw(visual);
    let clearing = visual.debug_bounds("files-transfer-queue").unwrap();
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            !pane
                .queue
                .is_clearing_for_origin(pane.transfer_origin.as_ref())
                && !pane.queue.recovery_list_loading
        })
    });
    assert_eq!(
        clearing.size.height,
        visual
            .debug_bounds("files-transfer-queue")
            .unwrap()
            .size
            .height
    );
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert!(pane.status.is_none());
        assert!(!pane.status_details_expanded);
        assert!(pane.transfer_rows.is_empty());
    });
}

/// Click the gate twice before the service receipt, then switch the source. Old failures should not affect the new page; the original button must be released.
///
/// @author kongweiguang
#[gpui_kit::test]
fn retry_button_is_busy_until_receipt_even_after_origin_changes(app: &mut TestAppContext) {
    let id = TransferId::new();
    let mut summary = TransferTask::queued(
        id.clone(),
        TransferRequest {
            source: FileEndpoint::Local {
                path: "source".into(),
            },
            destination: FileEndpoint::Local {
                path: "destination".into(),
            },
            kind: TransferKind::File,
            conflict_policy: ConflictPolicy::Rename,
            idle_timeout_seconds: None,
        },
    )
    .unwrap()
    .summary();
    // Only the projection button is involved; the application queue does not have this ID. In actual use cases, observable failures will occur instead of executing file IO operations.
    summary.status = TransferStatus::Cancelled;
    summary.resumable = true;
    let directory = support::remote_endpoint(&HostId::new(), "/srv/retry-button");
    let (runtime, pane, _, visual) = support::window_fixture(app, directory, move |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.queue_watch_started = true;
        pane.transfer_rows = vec![summary];
    });
    let button_id = format!("files-retry-{id}");
    for _ in 0..2 {
        let bounds = visual.update(|window, _| {
            gpui_kit::base::test_support::find(window, &[], &button_id.clone().into())
                .filter(|button| button.visible())
                .unwrap()
                .bounds()
        });
        visual.simulate_mouse_move(bounds.center(), None, Default::default());
        visual.simulate_mouse_down(bounds.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_up(bounds.center(), MouseButton::Left, Default::default());
        support::draw(visual);
        visual.update(|_, cx| assert!(pane.read(cx).queue.is_retrying_transfer(&id)));
    }
    visual.update(|_, cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.queue.begin_transfer_retry(id.clone()));
            pane.transfer_origin = None;
            pane.status = Some("new source feedback".into());
        });
    });
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).queue.is_retrying_transfer(&id))
    });
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            assert_eq!(pane.status.as_deref(), Some("new source feedback"));
            pane.transfer_origin = Some(TransferOrigin::SharedWorkbench);
            pane.retry_transfer(id.clone(), true, cx);
            assert!(pane.queue.is_retrying_transfer(&id));
        });
    });
    wait_until(&runtime, visual, |visual| {
        visual.update(|_, cx| !pane.read(cx).queue.is_retrying_transfer(&id))
    });
    visual.update(|_, cx| {
        assert!(pane.read(cx).status.is_some());
        assert_ne!(pane.read(cx).status.as_deref(), Some("new source feedback"));
    });
}
