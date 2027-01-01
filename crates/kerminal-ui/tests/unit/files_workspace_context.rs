//! The isolation of file workspace sources, single directory shells, and task queries during regression.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::{MouseButton, TestAppContext, px, size};
use kerminal_core::model::{
    files::{
        ConflictPolicy, ContainerRuntime, FileEndpoint, RemotePath, TransferKind, TransferRequest,
    },
    identity::{HostId, TabId, TransferId},
};
use kerminal_core::transfers::{
    InMemoryTransferRecoveryRepository, SftpTransferPolicyStore, TransferBackend,
    TransferExecutionContext, TransferExecutionError, TransferExecutionResult, TransferOrigin,
    TransferQueryScope, TransferQueueOptions, TransferRecoveryInspection, TransferRecoveryPage,
    TransferRecoveryRecord, TransferRecoveryRepository, TransferService,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::features::files::action_test_support as support;

/// The list of already submitted requests will be retained, and the operation on the old directory will be canceled only for instances on different hosts.
///
/// @author kongweiguang
#[gpui_kit::test]
fn file_workspace_preserves_same_filesystem_and_invalidates_cross_host(app: &mut TestAppContext) {
    let host = HostId::new();
    let directory = support::remote_endpoint(&host, "/manual");
    let item = support::remote_entry(
        &directory,
        "selected",
        kerminal_core::model::files::FileEntryKind::File,
    );
    let fixture = support::entity_fixture(app, directory.clone(), move |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        support::seed_listing(pane, 1, 7, vec![item.clone()]);
        pane.panels[1].selection.select_only(&item.name);
        pane.panels[1].selected = Some(item);
    });
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            let workspace = TabId::new();
            pane.set_file_workspace_target(
                workspace.clone(),
                support::remote_endpoint(&host, "/other-parent"),
                None,
                cx,
            );
            assert_eq!(pane.panels[1].generation, 7);
            assert_eq!(pane.current_directory_endpoint(), &directory);
            assert!(pane.panels[1].selection.contains("selected"));
            assert!(pane.panels[1].selected.is_some());
            assert!(pane.panels[1].listing.is_some());
            let other = support::remote_endpoint(&HostId::new(), "/new");
            pane.set_file_workspace_target(workspace, other.clone(), None, cx);
            assert!(pane.panels[1].generation > 7);
            assert!(pane.panels[1].listing.is_none());
            assert!(pane.panels[1].selected.is_none());
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&other));
        })
    });
}

/// The container must maintain its own endpoint. The switch between the host and the container cannot rely on retaining the browsing cache string target.
///
/// @author kongweiguang
#[gpui_kit::test]
fn container_workspace_never_maps_to_its_host(app: &mut TestAppContext) {
    let host = HostId::new();
    let directory = support::remote_endpoint(&host, "/srv");
    let fixture = support::entity_fixture(app, directory, |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        support::seed_listing(pane, 1, 4, Vec::new());
    });
    let container = FileEndpoint::Container {
        host_id: Some(host),
        runtime: ContainerRuntime::Docker,
        container_id: "workspace-container".into(),
        path: RemotePath::parse("/srv").unwrap(),
    };
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.set_file_workspace_target(TabId::new(), container.clone(), None, cx);
            assert_eq!(pane.current_terminal_endpoint.as_ref(), Some(&container));
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&container));
            assert!(pane.compact_target_is_available());
            assert!(pane.current_terminal_binding.is_none());
        })
    });
}

/// The "Real Generation" button only affects the query; the generation of source and directory readings that are currently being prepared cannot be switched with this button.
///
/// @author kongweiguang
#[gpui_kit::test]
fn scope_buttons_keep_creation_origin_and_directory(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv");
    let (_runtime, pane, mutations, visual) =
        support::window_fixture(app, directory.clone(), |pane| {
            pane.queue_watch_started = true;
            support::seed_listing(pane, 0, 2, Vec::new());
            support::seed_listing(pane, 1, 3, Vec::new());
        });
    visual.simulate_resize(size(px(1200.), px(800.)));
    support::draw(visual);
    for (selector, all) in [
        ("files-transfer-scope-all", true),
        ("files-transfer-scope-current", false),
    ] {
        let bounds = visual
            .debug_bounds(selector)
            .expect("scope button must be rendered");
        visual.simulate_mouse_move(bounds.center(), None, Default::default());
        visual.simulate_mouse_down(bounds.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_up(bounds.center(), MouseButton::Left, Default::default());
        support::draw(visual);
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            assert_eq!(
                matches!(pane.transfer_query_scope, TransferQueryScope::All),
                all
            );
            assert_eq!(pane.transfer_origin, Some(TransferOrigin::SharedWorkbench));
            assert_eq!(pane.panels[1].endpoint, directory);
            assert_eq!(pane.panels[1].generation, 3);
            assert_eq!(pane.panels[0].generation, 2);
        });
    }
    assert_eq!(
        mutations
            .list_directory
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// The central directory only mounts the same BrowserPanel, and does not display hidden sides or transfer lists, to avoid duplicate internal labels.
///
/// @author kongweiguang
#[gpui_kit::test]
fn central_directory_renders_one_browser_without_transfer_chrome(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv");
    let (_runtime, pane, _, visual) = support::window_fixture(app, directory.clone(), |pane| {
        pane.queue_watch_started = true;
    });
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.configure_file_workspace(
                directory,
                None,
                vec![TransferOrigin::WorkspaceFile(TabId::new())],
                cx,
            )
            .unwrap();
            support::seed_listing(pane, 1, 8, Vec::new());
            pane.panels[1].loading = false;
            cx.notify();
        })
    });
    support::draw(visual);
    assert!(visual.debug_bounds("rr-files-browser-1").is_some());
    assert!(visual.debug_bounds("rr-files-browser-0").is_none());
    assert!(visual.debug_bounds("files-transfer-queue").is_none());
    assert!(visual.debug_bounds("files-transfer-scope-all").is_none());
}

/// The busy status of already submitted writes cannot be cleared simply by canceling the dialog boxes. Unresolved confirmations also need to retain their designated owners.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_close_keeps_mutation_receipt_owner(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv");
    let fixture = support::entity_fixture(app, directory, |_| {});
    app.update(|cx| {
        fixture.pane.update(cx, |pane, _| {
            assert!(!pane.file_workspace_directory_close_blocked());
            pane.name_action_busy = true;
            assert!(pane.file_workspace_directory_close_blocked());
            pane.name_action_busy = false;
            pane.permissions.busy = true;
            assert!(pane.file_workspace_directory_close_blocked());
            pane.permissions.busy = false;
            pane.delete_action_busy = true;
            assert!(pane.file_workspace_directory_close_blocked());
            pane.delete_action_busy = false;
            pane.name_action = Some(crate::features::files::NameAction::CreateDirectory);
            assert!(pane.file_workspace_directory_close_blocked());
            pane.name_action = None;
            assert!(!pane.file_workspace_directory_close_blocked());
        })
    });
}

/// Use independent gateways to control the archiving process, ensuring that testing covers all real-time interactions between service execution and UI notifications.
struct GatedRecoveryRepository {
    inner: InMemoryTransferRecoveryRepository,
    started: AtomicBool,
    finished: AtomicBool,
    release: Notify,
    fail: bool,
}

#[async_trait::async_trait]
impl TransferRecoveryRepository for GatedRecoveryRepository {
    /// For regular reading operations, the actual memory storage is utilized, ensuring that the filtered results are consistent with the archived evidence.
    async fn list(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<TransferRecoveryRecord>> {
        self.inner.list(cancellation).await
    }

    /// Test seeds are written to the original storage system to avoid creating a recovery state that differs from the application contract.
    async fn upsert(
        &self,
        record: TransferRecoveryRecord,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        self.inner.upsert(record, cancellation).await
    }

    /// Unused deleted entries are still assigned to the real storage system, to prevent any attempts at falsifying test results.
    async fn remove(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        self.inner.remove(id, cancellation).await
    }

    /// It fixes the timing of submission pauses, ensuring that changes to sources and folding queues occur before the actual acknowledgment message is sent.
    async fn archive(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        self.started.store(true, Ordering::Release);
        self.release.notified().await;
        let result = if self.fail {
            Err(AppError::infrastructure("archive fixture failure"))
        } else {
            self.inner.archive(id, cancellation).await
        };
        self.finished.store(true, Ordering::Release);
        result
    }

    /// Continue to use the actual pagination results. When the assertion indicates that the file has been successfully archived, only the UI status will be verified, not just the UI state.
    async fn list_archived(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        cancellation: CancellationToken,
    ) -> AppResult<TransferRecoveryPage> {
        self.inner.list_archived(cursor, limit, cancellation).await
    }
}

/// This test only archives recovery records; real transmissions are not allowed to be initiated unexpectedly.
struct RecoveryOnlyTransferBackend;

#[async_trait::async_trait]
impl TransferBackend for RecoveryOnlyTransferBackend {
    /// It is prohibited to misinterpret the restoration of archives as an admission for transmission.
    fn supports(&self, _: &TransferRequest) -> bool {
        false
    }

    /// An unexpected execution indicates that the test has exceeded the read-only recovery boundary. This situation should be reported as an error immediately.
    async fn execute(
        &self,
        _: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        panic!("recovery fixture must not execute transfers")
    }
}

/// The same set of controlled archiving rules is used to determine both success and failure cases. This prevents the need to rely solely on manual modification of the “busy” flag to determine the lifecycle of acknowledgments.
///
/// @author kongweiguang
fn assert_recovery_archive_close_guard(app: &mut TestAppContext, fail: bool, rebind: bool) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/recovery-guard");
    let fixture = support::entity_fixture(app, directory, |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.queue_watch_started = true;
        support::seed_listing(pane, 1, 7, Vec::new());
    });
    let origin = TransferOrigin::WorkspaceFile(TabId::new());
    let id = TransferId::new();
    let record = TransferRecoveryRecord {
        id: id.clone(),
        origin: Some(origin.clone()),
        request: TransferRequest {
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
        drag_staging: false,
        actual_destination: None,
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: false,
        commit_unknown: false,
        inspection: TransferRecoveryInspection::Insufficient,
        archived: false,
    };
    let repository = Arc::new(GatedRecoveryRepository {
        inner: InMemoryTransferRecoveryRepository::default(),
        started: AtomicBool::new(false),
        finished: AtomicBool::new(false),
        release: Notify::new(),
        fail,
    });
    fixture
        .runtime
        .block_on(repository.upsert(record, CancellationToken::new()))
        .expect("recovery fixture is stored");
    let transfers = TransferService::new_with_recovery_repository(
        vec![Arc::new(RecoveryOnlyTransferBackend)],
        fixture.runtime.handle().clone(),
        TransferQueueOptions::default(),
        SftpTransferPolicyStore::new(Default::default()).expect("test transfer policy"),
        repository.clone(),
        None,
    )
    .expect("isolated transfer queue");
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.transfers = transfers;
            pane.set_transfer_origin(Some(origin), cx);
            assert!(!pane.file_workspace_directory_close_blocked());
            assert!(pane.capture_file_browser_context(cx).is_some());
            pane.dismiss_transfer_recovery(id.clone(), cx);
            assert!(pane.file_workspace_directory_close_blocked());
        });
    });

    for _ in 0..4_000 {
        app.run_until_parked();
        fixture.runtime.block_on(tokio::task::yield_now());
        if repository.started.load(Ordering::Acquire)
            && app.update(|cx| {
                fixture
                    .pane
                    .read(cx)
                    .transfer_recovery_rows
                    .iter()
                    .any(|row| row.id == id)
            })
        {
            break;
        }
    }
    assert!(repository.started.load(Ordering::Acquire));
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            assert!(pane.transfer_recovery_rows.iter().any(|row| row.id == id));
            pane.toggle_transfer_history(cx);
            assert!(!pane.queue.history_expanded);
            assert!(pane.file_workspace_directory_close_blocked());
            let other_origin = TransferOrigin::WorkspaceFile(TabId::new());
            pane.set_transfer_query_scope(TransferQueryScope::origins([other_origin.clone()]), cx);
            if rebind {
                pane.set_transfer_origin(Some(other_origin), cx);
                pane.status = Some("new context status".to_owned());
            }
            assert!(pane.transfer_recovery_rows.is_empty());
            assert!(pane.file_workspace_directory_close_blocked());
            assert!(pane.capture_file_browser_context(cx).is_none());
        });
    });

    repository.release.notify_one();
    fixture.runtime.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !repository.finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("archive repository returns");
    });
    app.update(|cx| {
        assert!(
            fixture
                .pane
                .read(cx)
                .file_workspace_directory_close_blocked()
        );
    });
    for _ in 0..4_000 {
        app.run_until_parked();
        fixture.runtime.block_on(tokio::task::yield_now());
        if app.update(|cx| !fixture.pane.read(cx).queue.is_dismissing_recovery(&id)) {
            break;
        }
    }
    app.update(|cx| {
        let pane = fixture.pane.read(cx);
        assert!(!pane.file_workspace_directory_close_blocked());
        assert!(pane.capture_file_browser_context(cx).is_some());
        if rebind {
            assert_eq!(pane.status.as_deref(), Some("new context status"));
        } else {
            assert_eq!(pane.status.is_some(), fail);
        }
    });
    let remaining = fixture
        .runtime
        .block_on(repository.list(CancellationToken::new()))
        .expect("active recovery remains readable");
    let archived = fixture
        .runtime
        .block_on(repository.list_archived(None, 10, CancellationToken::new()))
        .expect("archived recovery remains readable");
    assert_eq!(remaining.iter().any(|row| row.id == id), fail);
    assert_eq!(archived.records.iter().any(|row| row.id == id), !fail);
}

/// Even after the archiving is successful, it is still necessary to wait for the original panel to process the receipt. Folding and changing the range cannot be done while the gate is still closed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_close_waits_for_hidden_recovery_archive_success(app: &mut TestAppContext) {
    assert_recovery_archive_close_guard(app, false, false);
}

/// The archive failure notification must be left for the original owner to handle. The hidden recovery steps cannot be terminated prematurely.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_close_waits_for_hidden_recovery_archive_failure(app: &mut TestAppContext) {
    assert_recovery_archive_close_guard(app, true, false);
}

/// Even when the source is changed, the original owner cannot be released. If there is a failure, the status of the new source should not be overwritten.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_close_waits_for_recovery_archive_after_origin_switch(app: &mut TestAppContext) {
    assert_recovery_archive_close_guard(app, true, true);
}

/// Multiple archives are not merged together. As long as any original receipt has not arrived, the directory structure must be retained.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_close_waits_for_every_recovery_archive(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/recovery-guard");
    let fixture = support::entity_fixture(app, directory, |_| {});
    app.update(|cx| {
        fixture.pane.update(cx, |pane, _| {
            let first = TransferId::new();
            let second = TransferId::new();
            assert!(pane.queue.begin_recovery_dismissal(&first));
            assert!(pane.queue.begin_recovery_dismissal(&second));
            assert!(!pane.queue.begin_recovery_dismissal(&first));
            assert!(pane.file_workspace_directory_close_blocked());
            pane.queue.finish_recovery_dismissal(&first);
            assert!(pane.file_workspace_directory_close_blocked());
            pane.queue.finish_recovery_dismissal(&second);
            assert!(!pane.file_workspace_directory_close_blocked());
        });
    });
}

/// When the top-level tag is changed to an Entity, the browsing values are copied instead of sharing the scrolling controller. Additionally, the first file bound does not need to read the parent directory again.
///
/// @author kongweiguang
#[gpui_kit::test]
fn browser_snapshot_handoff_preserves_listing_selection_and_scroll(app: &mut TestAppContext) {
    let host = HostId::new();
    let directory = support::remote_endpoint(&host, "/manual");
    let entry = support::remote_entry(
        &directory,
        "selected",
        kerminal_core::model::files::FileEntryKind::File,
    );
    let source = support::entity_fixture(app, directory.clone(), move |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        support::seed_listing(pane, 1, 7, vec![entry.clone()]);
        pane.panels[1].selection.select_only(&entry.name);
        pane.panels[1].selected = Some(entry);
        pane.panels[1]
            .list_scroll
            .set_offset(gpui_kit::point(px(0.), px(-96.)));
    });
    let snapshot = app.update(|cx| {
        source
            .pane
            .read(cx)
            .capture_file_browser_context(cx)
            .unwrap()
    });
    let destination =
        support::entity_fixture(app, support::remote_endpoint(&host, "/initial"), |pane| {
            pane.compact_layout = true;
        });
    let owner = TransferOrigin::WorkspaceFile(TabId::new());
    app.update(|cx| {
        destination.pane.update(cx, |pane, cx| {
            pane.set_transfer_origin(Some(owner.clone()), cx);
            assert!(pane.restore_file_browser_context(snapshot, cx));
            assert!(pane.current_terminal_binding.is_none());
            assert!(pane.current_terminal_endpoint.is_none());
            assert!(
                !pane.compact_target_is_available(),
                "快照不授予终端或目标访问能力"
            );
            pane.set_file_workspace_target(
                TabId::new(),
                support::remote_endpoint(&host, "/document-parent"),
                None,
                cx,
            );
            assert_eq!(pane.panels[1].endpoint, directory);
            assert!(pane.panels[1].listing.is_some());
            assert!(pane.panels[1].selection.contains("selected"));
            assert_eq!(pane.panels[1].selected.as_ref().unwrap().name, "selected");
            assert_eq!(pane.panels[1].list_scroll.offset().y, px(-96.));
            assert!(!pane.panels[1].loading);
            assert!(pane.panels[1].requested_endpoint.is_none());
            assert!(pane.panels[1].root_request_cancellation.is_none());
            assert_eq!(pane.transfer_origin, Some(owner));
        })
    });
    app.update(|cx| {
        source.pane.update(cx, |pane, _| {
            pane.panels[1]
                .list_scroll
                .set_offset(gpui_kit::point(px(0.), px(0.)));
        })
    });
    app.update(|cx| {
        assert_eq!(
            destination.pane.read(cx).panels[1].list_scroll.offset().y,
            px(-96.)
        )
    });
    assert_eq!(
        destination
            .mutations
            .list_directory
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// The valid list must be consistent with the precise endpoints; navigation, writing, and asynchronous trees cannot be transferred as completed snapshots.
///
/// @author kongweiguang
#[gpui_kit::test]
fn browser_snapshot_rejects_in_flight_or_inconsistent_context(app: &mut TestAppContext) {
    let host = HostId::new();
    let directory = support::remote_endpoint(&host, "/manual");
    let source = support::entity_fixture(app, directory.clone(), |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        support::seed_listing(pane, 1, 7, Vec::new());
    });
    let mut snapshot = app.update(|cx| {
        source
            .pane
            .read(cx)
            .capture_file_browser_context(cx)
            .unwrap()
    });
    snapshot.listing.directory = support::remote_endpoint(&HostId::new(), "/other");
    let destination = support::entity_fixture(app, directory, |pane| pane.compact_layout = true);
    app.update(|cx| {
        destination.pane.update(cx, |pane, cx| {
            assert!(!pane.restore_file_browser_context(snapshot, cx));
            assert!(pane.panels[1].listing.is_none());
        })
    });
    app.update(|cx| {
        source.pane.update(cx, |pane, cx| {
            pane.name_action_busy = true;
            assert!(pane.capture_file_browser_context(cx).is_none());
            pane.name_action_busy = false;
            pane.view_mode = FilesViewMode::Tree;
            assert!(pane.capture_file_browser_context(cx).is_none());
            pane.view_mode = FilesViewMode::List;
            pane.panels[1].loading = true;
            assert!(pane.capture_file_browser_context(cx).is_none());
        })
    });
}

/// The tree cache has been updated, now allowing for expansion of branches, selection of sub-items, and independent scrolling. The loading of child trees remains exclusive to the source view.
///
/// @author kongweiguang
#[gpui_kit::test]
fn loaded_tree_snapshot_rebuilds_without_sharing_widget_or_requests(app: &mut TestAppContext) {
    use gpui_kit::base::ScrollbarHandle as _;
    let host = HostId::new();
    let directory = support::remote_endpoint(&host, "/manual");
    let folder = support::remote_entry(
        &directory,
        "folder",
        kerminal_core::model::files::FileEntryKind::Directory,
    );
    let child = support::remote_entry(
        &folder.endpoint,
        "child",
        kerminal_core::model::files::FileEntryKind::File,
    );
    let source_folder = folder.clone();
    let source = support::entity_fixture(app, directory.clone(), move |pane| {
        pane.compact_layout = true;
        pane.view_mode = FilesViewMode::Tree;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        support::seed_listing(pane, 1, 7, vec![source_folder.clone()]);
        pane.panels[1].tree.rebind_generation(7);
        let root = pane.panels[1].endpoint.clone();
        pane.panels[1]
            .tree
            .set_root_listing(root, 7, vec![source_folder], true);
    });
    let source_scroll = app.update(|cx| {
        source.pane.update(cx, |pane, cx| {
            let (request_id, _) = pane.panels[1]
                .tree
                .begin_directory_request(&folder.endpoint, 7)
                .unwrap();
            assert!(pane.capture_file_browser_context(cx).is_none());
            assert!(pane.panels[1].tree.complete_directory_request(
                &folder.endpoint,
                7,
                request_id,
                true,
                Ok(kerminal_core::model::files::DirectoryListing {
                    directory: folder.endpoint.clone(),
                    entries: vec![child.clone()]
                })
            ));
            pane.panels[1].tree.expand(&folder.endpoint);
            pane.panels[1].tree.select_only(&child.endpoint);
            pane.panels[1].selected = Some(child.clone());
            pane.ensure_tree_widget(1, cx);
            let handle = pane.panels[1]
                .tree_widget
                .as_ref()
                .unwrap()
                .state
                .read(cx)
                .scroll_handle()
                .clone();
            handle.set_offset(gpui_kit::point(px(0.), px(-48.)));
            handle
        })
    });
    let snapshot = app.update(|cx| {
        source
            .pane
            .read(cx)
            .capture_file_browser_context(cx)
            .unwrap()
    });
    let destination =
        support::entity_fixture(app, directory.clone(), |pane| pane.compact_layout = true);
    app.update(|cx| {
        destination.pane.update(cx, |pane, cx| {
            assert!(pane.restore_file_browser_context(snapshot, cx));
            pane.set_file_workspace_target(TabId::new(), directory, None, cx);
            assert_eq!(pane.view_mode, FilesViewMode::Tree);
            assert!(
                pane.panels[1]
                    .tree
                    .visible_endpoints(true)
                    .contains(&child.endpoint)
            );
            assert_eq!(pane.panels[1].tree.selected_entries(true), vec![child]);
            assert!(pane.panels[1].root_request_cancellation.is_none());
            assert_eq!(
                pane.panels[1]
                    .tree_widget
                    .as_ref()
                    .unwrap()
                    .state
                    .read(cx)
                    .scroll_handle()
                    .offset()
                    .y,
                px(-48.)
            );
        })
    });
    source_scroll.set_offset(gpui_kit::point(px(0.), px(0.)));
    app.update(|cx| {
        assert_eq!(
            destination.pane.read(cx).panels[1]
                .tree_widget
                .as_ref()
                .unwrap()
                .state
                .read(cx)
                .scroll_handle()
                .offset()
                .y,
            px(-48.)
        )
    });
}

/// The absence of a binding indicates that the resource is unavailable. In such cases, it’s not possible to rely on “None” to determine the source of the file or follow the parent directory.
///
/// @author kongweiguang
#[gpui_kit::test]
fn missing_terminal_binding_is_not_a_file_workspace(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv");
    let fixture = support::entity_fixture(app, directory.clone(), |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        support::seed_listing(pane, 1, 4, Vec::new());
    });
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(directory), None, None, cx);
            assert!(!pane.compact_target_is_available());
            assert!(pane.panels[1].listing.is_none());
            assert_eq!(pane.compact_context, CompactFilesContext::Unavailable);
        })
    });
}

/// In the tree mode, opening sub-directory files only updates the tree selection without contaminating the root list selection. Even if the root selection contains outdated names, the tree snapshot will not be rejected.
///
/// @author kongweiguang
#[gpui_kit::test]
fn tree_open_entry_avoids_root_selection_pollution_and_restores_tree_snapshot(
    app: &mut TestAppContext,
) {
    let host = HostId::new();
    let directory = support::remote_endpoint(&host, "/manual");
    let folder = support::remote_entry(
        &directory,
        "sub",
        kerminal_core::model::files::FileEntryKind::Directory,
    );
    let root_file = support::remote_entry(
        &directory,
        "root.txt",
        kerminal_core::model::files::FileEntryKind::File,
    );
    let nested_file = support::remote_entry(
        &folder.endpoint,
        "nested.txt",
        kerminal_core::model::files::FileEntryKind::File,
    );
    let seeded_entries = vec![folder.clone(), root_file.clone()];
    let source = support::entity_fixture(app, directory.clone(), move |pane| {
        pane.compact_layout = true;
        pane.view_mode = FilesViewMode::Tree;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        support::seed_listing(pane, 1, 9, seeded_entries.clone());
        pane.panels[1].tree.rebind_generation(9);
        let root = pane.panels[1].endpoint.clone();
        pane.panels[1]
            .tree
            .set_root_listing(root, 9, seeded_entries, true);
    });
    let mut snapshot = app.update(|cx| {
        source.pane.update(cx, |pane, cx| {
            let (request_id, _) = pane.panels[1]
                .tree
                .begin_directory_request(&folder.endpoint, 9)
                .unwrap();
            assert!(pane.panels[1].tree.complete_directory_request(
                &folder.endpoint,
                9,
                request_id,
                true,
                Ok(kerminal_core::model::files::DirectoryListing {
                    directory: folder.endpoint.clone(),
                    entries: vec![nested_file.clone()],
                }),
            ));
            pane.panels[1].tree.expand(&folder.endpoint);
            pane.open_entry(1, nested_file.clone(), cx);
            assert!(
                !pane.panels[1].selection.contains("nested.txt"),
                "树形模式打开子目录文件不得污染根列表 selection"
            );
            assert_eq!(
                pane.panels[1].tree.selected_entries(true),
                vec![nested_file.clone()]
            );
            pane.capture_file_browser_context(cx)
                .expect("树形打开子目录文件后应能捕获完整树快照")
        })
    });
    // Even if the snapshot contains legacy non-root selection items from earlier versions, tree mode restoration should not result in the entire package being rejected.
    snapshot.selection.select_only("nested.txt");
    let destination =
        support::entity_fixture(app, directory.clone(), |pane| pane.compact_layout = true);
    app.update(|cx| {
        destination.pane.update(cx, |pane, cx| {
            assert!(pane.restore_file_browser_context(snapshot, cx));
            assert_eq!(pane.view_mode, FilesViewMode::Tree);
            assert!(
                !pane.panels[1].selection.contains("nested.txt"),
                "非根 selection 项应在恢复时被清理"
            );
            assert_eq!(
                pane.panels[1].tree.selected_entries(true),
                vec![nested_file]
            );
        })
    });
}

/// When clicking on “All/Current Sources” in the empty queue, or when refreshing from the backend,
/// the collapse button should not disappear immediately. Additionally, the segmentation button must
/// remain firmly positioned within the transmission sidebar, with sufficient space above and below
/// it—no more cutting off at the top anymore.
///
/// @author kongweiguang
#[gpui_kit::test]
fn scope_toggle_on_empty_queue_never_flashes_disclosure_or_overflows_header(
    app: &mut TestAppContext,
) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/empty-scope");
    let (_runtime, pane, _, visual) = support::window_fixture(app, directory, |pane| {
        pane.queue_watch_started = true;
        support::seed_listing(pane, 0, 2, Vec::new());
        support::seed_listing(pane, 1, 3, Vec::new());
    });
    visual.simulate_resize(size(px(1200.), px(800.)));
    support::draw(visual);
    let baseline_queue = visual
        .debug_bounds("files-transfer-queue")
        .expect("transfer queue header is rendered");
    assert!(
        visual.debug_bounds("rr-files-transfer-history").is_none(),
        "空队列不应显示可展开折叠按钮"
    );

    for selector in ["files-transfer-scope-current", "files-transfer-scope-all"] {
        let button = visual
            .debug_bounds(selector)
            .expect("scope button is rendered");
        assert!(
            button.top() > baseline_queue.top() && button.bottom() < baseline_queue.bottom(),
            "分段按钮上下应有留白而不贴死底栏边框: button={button:?} queue={baseline_queue:?}"
        );
        visual.simulate_mouse_move(button.center(), None, Default::default());
        visual.simulate_mouse_down(button.center(), MouseButton::Left, Default::default());
        visual.simulate_mouse_up(button.center(), MouseButton::Left, Default::default());
        // Draw the visualization immediately after clicking. Even if reload_transfers is still in
        // progress (recovery_list_loading = true), there should be no need to hide the fold arrow
        // or change the height of the sidebar.
        support::draw(visual);
        assert!(
            visual.debug_bounds("rr-files-transfer-history").is_none(),
            "切换范围刷新期间空队列不得闪出折叠按钮"
        );
        assert_eq!(
            visual
                .debug_bounds("files-transfer-queue")
                .expect("transfer queue remains rendered")
                .size
                .height,
            baseline_queue.size.height
        );
    }

    // Explicitly simulate recovery_list_loading = true to ensure that the read-back of background events does not trigger the flashing of an empty queue.
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.queue.recovery_list_loading = true;
            cx.notify();
        });
    });
    support::draw(visual);
    assert!(
        visual.debug_bounds("rr-files-transfer-history").is_none(),
        "后台队列加载期间空队列不得闪出折叠按钮"
    );
}

/// The creation and renaming of new directories on the right rail are all handled through the Root modal dialog box. This process shares the same form and focus mechanism as the SFTP functionality on the right rail.
///
/// @author kongweiguang
#[gpui_kit::test]
fn workbench_name_actions_use_global_dialog(app: &mut TestAppContext) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/workbench-dialog");
    let entry = support::remote_entry(
        &directory,
        "report.txt",
        kerminal_core::model::files::FileEntryKind::File,
    );
    let (_runtime, pane, _, visual) = support::window_fixture(app, directory, move |pane| {
        pane.queue_watch_started = true;
        pane.compact_layout = false;
        support::seed_listing(pane, 1, 5, vec![entry.clone()]);
        pane.panels[1].selected = Some(entry);
        pane.active_side = 1;
    });
    visual.update(|window, cx| {
        pane.update(cx, |pane, cx| {
            pane.prepare_create_directory(window, cx);
            assert!(
                pane.pending_global_dialog(),
                "传输台新建目录必须激活统一 Root 弹框"
            );
            pane.cancel_global_dialog(cx);
            assert!(!pane.pending_global_dialog());

            pane.prepare_rename(window, cx);
            assert!(
                pane.pending_global_dialog(),
                "传输台重命名必须激活统一 Root 弹框"
            );
            pane.cancel_global_dialog(cx);
            assert!(!pane.pending_global_dialog());
        });
    });
}

/// When switching from “All” to “Current Source” during an ongoing process, it is essential that the flashing of the trash can button cannot be triggered unexpectedly due to existing global records that have already been processed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn switching_from_all_to_current_never_flashes_clear_button_for_foreign_rows(
    app: &mut TestAppContext,
) {
    let directory = support::remote_endpoint(&HostId::new(), "/srv/scope-clear-guard");
    let mut completed = kerminal_core::model::files::TransferTask::queued(
        TransferId::new(),
        TransferRequest {
            source: FileEndpoint::Local {
                path: "source.txt".into(),
            },
            destination: FileEndpoint::Local {
                path: "destination.txt".into(),
            },
            kind: TransferKind::File,
            conflict_policy: ConflictPolicy::Rename,
            idle_timeout_seconds: None,
        },
    )
    .expect("distinct test endpoints")
    .summary();
    completed.status = kerminal_core::model::files::TransferStatus::Succeeded;

    let (_runtime, pane, _, visual) = support::window_fixture(app, directory, move |pane| {
        pane.queue_watch_started = true;
        pane.transfer_query_scope = TransferQueryScope::All;
        pane.all_transfer_rows = vec![completed.clone()];
        pane.transfer_rows = vec![completed];
        support::seed_listing(pane, 0, 2, Vec::new());
        support::seed_listing(pane, 1, 3, Vec::new());
    });
    visual.simulate_resize(size(px(1200.), px(800.)));
    support::draw(visual);
    assert!(
        visual.debug_bounds("rr-files-transfer-clear").is_none(),
        "全部视图不显示批量清理按钮"
    );

    let current_button = visual
        .debug_bounds("files-transfer-scope-current")
        .expect("current source scope button is rendered");
    visual.simulate_mouse_move(current_button.center(), None, Default::default());
    visual.simulate_mouse_down(
        current_button.center(),
        MouseButton::Left,
        Default::default(),
    );
    visual.simulate_mouse_up(
        current_button.center(),
        MouseButton::Left,
        Default::default(),
    );
    // During the transition moment (before the read-back is completed), transfer_rows remains the
    // old All snapshot, but transfer_rows_scope!= transfer_query_scope. The cleanup button must not
    // be displayed for a short period of time.
    support::draw(visual);
    visual.update(|_, cx| {
        let pane_ref = pane.read(cx);
        assert_eq!(pane_ref.transfer_query_scope, pane_ref.current_source_scope);
        assert!(pane_ref.transfer_rows_stale_for_scope);
    });
    assert!(
        visual.debug_bounds("rr-files-transfer-clear").is_none(),
        "切到当前来源的异步窗口内不得用全局记录闪出清理按钮"
    );
}
