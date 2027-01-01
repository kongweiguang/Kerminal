//! The workspace preserves the interaction and isolation of control elements related to the production of floating layers in memory storage.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use gpui_kit::{
    ElementId, Entity, Role, TestAppContext, VisualTestContext, component::WindowExt as _, px, size,
};
use kerminal_application::{
    AppError, AppResult,
    files::{FileAccessProvider, FileBookmarkRepository, FileService, editor::FileEditorService},
    workspace::{
        WorkspaceSessionDocument, WorkspaceSessionExpectedRevision, WorkspaceSessionLoad,
        WorkspaceSessionRepository, WorkspaceSessionRevision, WorkspaceSessionSaveOutcome,
        WorkspaceSessionService, WorkspaceSessionSnapshot, WorkspaceSessionTab,
    },
};
use kerminal_domain::{
    files::{
        BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FileEndpoint,
        FilePreview, FileRevision, LineEnding, TextDocument, WriteTextRequest, WriteTextResult,
    },
    identity::HostId,
};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use crate::{
    features::workspace_controller::{WorkspaceController, WorkspacePersistenceState},
    root::{RootView, workspace_files::WorkspaceFileRuntime},
};

/// Only one non-connectable memory endpoint can be enabled. This prevents the test from accessing local files or actual SSH connections.
fn endpoint() -> FileEndpoint {
    FileEndpoint::remote(HostId::parse("fixture-host").unwrap(), "/fixture/dirty.txt").unwrap()
}

struct MemoryFile;

#[async_trait]
impl FileAccessProvider for MemoryFile {
    /// It defines a unique virtual file, preventing incorrect targets from being used as test inputs.
    fn supports(&self, candidate: &FileEndpoint) -> bool {
        candidate == &endpoint()
    }

    /// The directory enumeration does not belong to this regression. Unexpected calls should result in a clear failure.
    async fn list_directory(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        Err(AppError::unsupported("memory fixture has no directories"))
    }

    /// The main content of the file is only read by the editor, thereby avoiding the introduction of a second state during the preview process.
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("memory fixture has no previews"))
    }

    /// Return to the editable memory text area, allowing raw drafts to be created by the production editor and users themselves.
    async fn read_text_file(
        &self,
        _: CancellationToken,
        endpoint: FileEndpoint,
        _: usize,
    ) -> AppResult<TextDocument> {
        Ok(TextDocument {
            endpoint,
            content: "original\n".into(),
            line_ending: LineEnding::Lf,
            revision: FileRevision {
                size: 9,
                modified: None,
                permissions: None,
                content_digest: Some("fixture-original".into()),
            },
            readonly: false,
            truncated: false,
        })
    }

    /// Reverting the workspace layout does not save the file contents.
    async fn write_text_file(
        &self,
        _: CancellationToken,
        _: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        Err(AppError::unsupported("memory fixture cannot save files"))
    }

    /// It is not allowed to create actual directories as part of the testing process.
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture cannot mutate files"))
    }

    /// It is not allowed to change the file’s identity during testing.
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture cannot mutate files"))
    }

    /// It is not allowed to modify file permissions during testing.
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture cannot mutate files"))
    }

    /// The layout cannot be restored without deleting the underlying files.
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture cannot mutate files"))
    }
}

struct NoBookmarks;

#[async_trait]
impl FileBookmarkRepository for NoBookmarks {
    /// Do not read user bookmarks, ensuring that the fixtures remain isolated from actual configuration settings.
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }

    /// The restored layout should not be bookmarked.
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Err(AppError::unsupported(
            "memory fixture cannot save bookmarks",
        ))
    }
}

#[derive(Clone, Copy)]
enum ReadResult {
    Fail,
    Current,
}

#[derive(Clone, Copy)]
enum SaveResult {
    Cancel,
    Fail,
    Commit,
}

struct MemoryRepositoryState {
    current: WorkspaceSessionLoad,
    reads: VecDeque<ReadResult>,
    saves: VecDeque<SaveResult>,
    read_count: usize,
    attempts: Vec<(WorkspaceSessionExpectedRevision, WorkspaceSessionDocument)>,
}

struct MemoryWorkspaceRepository(Mutex<MemoryRepositoryState>);

#[async_trait]
impl WorkspaceSessionRepository for MemoryWorkspaceRepository {
    /// Controlled failures should be separated from the current memory values to ensure that read-back of failed results does not lead to false conclusions.
    async fn load(&self, _: CancellationToken) -> AppResult<WorkspaceSessionLoad> {
        let mut state = self.0.lock().unwrap();
        state.read_count += 1;
        match state.reads.pop_front() {
            Some(ReadResult::Current) => Ok(state.current.clone()),
            Some(ReadResult::Fail) => Err(AppError::infrastructure("fixture read failed")),
            None => Err(AppError::unsupported("unexpected workspace read")),
        }
    }

    /// The memory CAS verification checks the current revision, and records the cancelation, failure, and actual submission separately.
    async fn save(
        &self,
        _: CancellationToken,
        document: &WorkspaceSessionDocument,
        expected: WorkspaceSessionExpectedRevision,
    ) -> AppResult<WorkspaceSessionRevision> {
        let mut state = self.0.lock().unwrap();
        state.attempts.push((expected.clone(), document.clone()));
        let matches_revision = match (&expected, &state.current) {
            (WorkspaceSessionExpectedRevision::Missing, WorkspaceSessionLoad::Missing) => true,
            (
                WorkspaceSessionExpectedRevision::Revision(expected),
                WorkspaceSessionLoad::Loaded { revision, .. },
            ) => expected == revision,
            _ => false,
        };
        if !matches_revision {
            return Err(AppError::conflict("fixture revision changed"));
        }
        match state.saves.pop_front() {
            Some(SaveResult::Cancel) => Err(AppError::cancelled("fixture save cancelled")),
            Some(SaveResult::Fail) => Err(AppError::infrastructure("fixture save failed")),
            Some(SaveResult::Commit) => {
                let revision = WorkspaceSessionRevision::new("fixture-committed");
                state.current = WorkspaceSessionLoad::Loaded {
                    document: document.clone(),
                    revision: revision.clone(),
                };
                Ok(revision)
            }
            None => Err(AppError::unsupported("unexpected workspace save")),
        }
    }
}

/// Advance both isolated executors to prevent misidentifying asynchronous requests as actually processed.
fn settle(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..32 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
}

/// Open the memory file on the host from the real Root. First, create an editable text document, and then inject a persistent failure into it.
fn fixture(app: &mut TestAppContext) -> (Runtime, Entity<RootView>, &mut VisualTestContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |mut services| {
            let files = FileService::new(vec![Arc::new(MemoryFile)], Arc::new(NoBookmarks))
                .expect("isolated file service");
            services.file_editor = Some(FileEditorService::new(files));
            services
        });
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1200.), px(800.)));
    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            let controller = WorkspaceController::from_missing().unwrap();
            root.workspace_files = WorkspaceFileRuntime::from_snapshot(controller.snapshot());
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            assert!(root.open_file_in_host_workspace(endpoint(), None, window, cx));
        });
    });
    settle(&runtime, visual);
    let editor = root.read_with(visual, |root, app| {
        let editor = root
            .file_editor_workspace
            .clone()
            .expect("production editor");
        let projection = editor.read(app).workspace_projection();
        assert!(
            projection
                .tabs
                .iter()
                .any(|tab| tab.endpoint == endpoint() && !tab.loading)
        );
        editor
    });
    visual.update(|window, app| {
        assert!(editor.update(app, |editor, cx| editor.focus_active_editor(window, cx)));
        window.draw(app).clear(app);
    });
    visual.simulate_input("unsaved fixture draft");
    settle(&runtime, visual);
    assert!(editor.read_with(visual, |editor, _| editor.has_unsaved_changes()));
    assert!(draft_text(visual).contains("unsaved fixture draft"));
    (runtime, root, visual)
}

/// Read the accessible values from the multi-line editor. Compare the entire text, rather than only focusing on the “dirty” flag.
fn draft_text(visual: &mut VisualTestContext) -> String {
    visual.update(|window, app| {
        window.draw(app).clear(app);
        let matches: Vec<_> = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| {
                node.visible()
                    && node.role() == Some(Role::MultilineTextInput)
                    && node
                        .label()
                        .is_some_and(|label| label.ends_with("dirty.txt"))
            })
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "the production editor must be uniquely visible"
        );
        matches[0]
            .value()
            .expect("editor accessibility value")
            .to_owned()
    })
}

/// Mouse events related to the selected production buttons have been triggered. However, buttons that are missing, ambiguous in function, or not accessible at all cannot be considered as valid interactive elements.
fn click(visual: &mut VisualTestContext, id: &str, labels: Option<&[&str]>) {
    let id: ElementId = id.to_owned().into();
    let position = visual.update(|window, app| {
        window.draw(app).clear(app);
        let matches: Vec<_> = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| {
                node.visible()
                    && node.role() == Some(Role::Button)
                    && node.path().contains(&id)
                    && labels.is_none_or(|labels| {
                        node.label().is_some_and(|label| labels.contains(&label))
                    })
            })
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected one visible button {id:?}: {matches:?}"
        );
        assert!(
            matches[0].supports_click(),
            "button {id:?} must accept clicks"
        );
        matches[0].bounds().center()
    });
    visual.simulate_click(position, Default::default());
    visual.run_until_parked();
}

/// It only determines whether an action is visible based on the actual control tree. It is not possible to map the internal state machine as an interface assertion.
fn button_visible(visual: &mut VisualTestContext, id: &str) -> bool {
    let id: ElementId = id.to_owned().into();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        gpui_kit::base::test_support::snapshots(window)
            .iter()
            .any(|node| {
                node.visible() && node.role() == Some(Role::Button) && node.path().contains(&id)
            })
    })
}

/// For each cancel or failure, both the authoritative workspace, the original editor entity, and the actual text are compared.
fn assert_retained(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    expected: &WorkspaceSessionSnapshot,
    editor_id: gpui_kit::EntityId,
    draft: &str,
) {
    root.read_with(visual, |root, app| {
        assert_eq!(
            root.workspace_controller.as_ref().unwrap().snapshot(),
            expected
        );
        let editor = root
            .file_editor_workspace
            .as_ref()
            .expect("original editor");
        assert_eq!(editor.entity_id(), editor_id);
        let projection = editor.read(app).workspace_projection();
        assert!(
            projection
                .tabs
                .iter()
                .any(|tab| tab.endpoint == endpoint() && tab.dirty && !tab.loading)
        );
    });
    assert_eq!(draft_text(visual), draft);
}

/// Install the receipts to be restored after the host of the actual file is available, to prevent test initialization from bypassing the production controller.
fn install_recovery(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    repository: Arc<MemoryWorkspaceRepository>,
    outcome: WorkspaceSessionSaveOutcome,
) -> (WorkspaceSessionSnapshot, gpui_kit::EntityId, String) {
    let draft = draft_text(visual);
    let (snapshot, editor_id) = visual.update(|_, app| {
        root.update(app, |root, cx| {
            let controller = root.workspace_controller.as_mut().unwrap();
            let request = controller
                .begin_save()
                .unwrap()
                .expect("file workspace is dirty");
            assert!(matches!(
                request.source_snapshot.terminal_tabs.as_slice(),
                [WorkspaceSessionTab::FileWorkspace { .. }]
            ));
            controller
                .finish_save(&request.request_id, outcome)
                .unwrap();
            let snapshot = controller.snapshot().clone();
            let editor_id = root.file_editor_workspace.as_ref().unwrap().entity_id();
            root.services.workspace_sessions = Some(WorkspaceSessionService::new(repository));
            root.workspace_persistence_error = None;
            cx.notify();
            (snapshot, editor_id)
        })
    });
    (snapshot, editor_id, draft)
}

/// If the readback fails or the save is canceled, the complete file draft must be retained. Only by clicking again can the CAS be submitted.
#[gpui_kit::test]
fn unknown_readback_and_explicit_retry_use_production_buttons(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let repository = Arc::new(MemoryWorkspaceRepository(Mutex::new(
        MemoryRepositoryState {
            current: WorkspaceSessionLoad::Missing,
            reads: VecDeque::from([ReadResult::Fail, ReadResult::Current]),
            saves: VecDeque::from([SaveResult::Cancel, SaveResult::Commit]),
            read_count: 0,
            attempts: Vec::new(),
        },
    )));
    let (snapshot, editor_id, draft) = install_recovery(
        &root,
        visual,
        repository.clone(),
        WorkspaceSessionSaveOutcome::OutcomeUnknown,
    );
    settle(&runtime, visual);
    assert!(button_visible(visual, "workspace-persistence-readback"));
    assert!(!button_visible(
        visual,
        "workspace-persistence-retry-uncommitted"
    ));
    assert!(repository.0.lock().unwrap().attempts.is_empty());

    click(visual, "workspace-persistence-readback", None);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::OutcomeUnknown { .. }
        ));
        assert!(root.workspace_persistence_error.is_some());
    });
    assert_eq!(repository.0.lock().unwrap().read_count, 1);
    assert!(repository.0.lock().unwrap().attempts.is_empty());
    assert_retained(&root, visual, &snapshot, editor_id, &draft);

    click(visual, "workspace-persistence-readback", None);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
        ))
    });
    assert!(button_visible(
        visual,
        "workspace-persistence-retry-uncommitted"
    ));
    assert!(!button_visible(visual, "workspace-persistence-readback"));
    assert_eq!(repository.0.lock().unwrap().read_count, 2);
    assert!(
        repository.0.lock().unwrap().attempts.is_empty(),
        "readback must not write automatically"
    );
    assert_retained(&root, visual, &snapshot, editor_id, &draft);

    click(visual, "workspace-persistence-retry-uncommitted", None);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::Failed
        ));
        assert!(root.workspace_persistence_error.is_some());
    });
    assert!(button_visible(visual, "workspace-persistence-retry-failed"));
    {
        let state = repository.0.lock().unwrap();
        assert_eq!(state.attempts.len(), 1);
        assert_eq!(
            state.attempts[0].0,
            WorkspaceSessionExpectedRevision::Missing
        );
        assert_eq!(state.attempts[0].1.workspace_snapshot().unwrap(), snapshot);
        assert_eq!(state.current, WorkspaceSessionLoad::Missing);
    }
    assert_retained(&root, visual, &snapshot, editor_id, &draft);

    click(visual, "workspace-persistence-retry-failed", None);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::Clean
        ))
    });
    let state = repository.0.lock().unwrap();
    assert_eq!(state.attempts.len(), 2);
    assert_eq!(
        state.attempts[1].0,
        WorkspaceSessionExpectedRevision::Missing
    );
    let WorkspaceSessionLoad::Loaded { document, .. } = &state.current else {
        panic!("explicit retry must commit");
    };
    assert_eq!(document.workspace_snapshot().unwrap(), snapshot);
    drop(state);
    assert_retained(&root, visual, &snapshot, editor_id, &draft);
}

/// Conflicting overrides must be confirmed in person; neither canceling nor failing to complete the task should result in replacing the layout or editing the text.
#[gpui_kit::test]
fn conflict_overwrite_confirmation_preserves_draft_on_cancel_and_failure(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let mut external = WorkspaceSessionDocument::empty_v3();
    let mut external_snapshot = external.workspace_snapshot().unwrap();
    external_snapshot.selected_machine_id = Some("external".into());
    external.update_known_fields(&external_snapshot).unwrap();
    let latest = WorkspaceSessionLoad::Loaded {
        document: external,
        revision: WorkspaceSessionRevision::new("external-revision"),
    };
    let repository = Arc::new(MemoryWorkspaceRepository(Mutex::new(
        MemoryRepositoryState {
            current: latest.clone(),
            reads: VecDeque::new(),
            saves: VecDeque::from([SaveResult::Fail, SaveResult::Commit]),
            read_count: 0,
            attempts: Vec::new(),
        },
    )));
    let (snapshot, editor_id, draft) = install_recovery(
        &root,
        visual,
        repository.clone(),
        WorkspaceSessionSaveOutcome::Conflict {
            latest: latest.clone(),
        },
    );
    settle(&runtime, visual);
    click(visual, "workspace-persistence-overwrite", None);
    visual.update(|window, app| assert!(window.has_active_dialog(app)));
    assert!(
        repository.0.lock().unwrap().attempts.is_empty(),
        "opening confirmation cannot write"
    );
    click(visual, "cancel", Some(&["取消", "Cancel"]));
    settle(&runtime, visual);
    visual.update(|window, app| assert!(!window.has_active_dialog(app)));
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::Conflict { .. }
        ))
    });
    assert!(repository.0.lock().unwrap().attempts.is_empty());
    assert_retained(&root, visual, &snapshot, editor_id, &draft);

    click(visual, "workspace-persistence-overwrite", None);
    visual.update(|window, app| assert!(window.has_active_dialog(app)));
    assert!(
        repository.0.lock().unwrap().attempts.is_empty(),
        "confirmation still requires an explicit choice"
    );
    click(visual, "ok", Some(&["覆盖工作区", "Overwrite workspace"]));
    settle(&runtime, visual);
    visual.update(|window, app| assert!(!window.has_active_dialog(app)));
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::Failed
        ));
        assert!(root.workspace_persistence_error.is_some());
    });
    {
        let state = repository.0.lock().unwrap();
        assert_eq!(state.read_count, 0);
        assert_eq!(state.attempts.len(), 1);
        assert_eq!(
            state.attempts[0].0,
            WorkspaceSessionExpectedRevision::Revision(WorkspaceSessionRevision::new(
                "external-revision"
            ))
        );
        assert_eq!(state.attempts[0].1.workspace_snapshot().unwrap(), snapshot);
        assert_eq!(state.current, latest);
    }
    assert_retained(&root, visual, &snapshot, editor_id, &draft);

    click(visual, "workspace-persistence-retry-failed", None);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::Clean
        ))
    });
    let state = repository.0.lock().unwrap();
    assert_eq!(state.attempts.len(), 2);
    assert_eq!(
        state.attempts[1].0,
        WorkspaceSessionExpectedRevision::Revision(WorkspaceSessionRevision::new(
            "external-revision"
        ))
    );
    let WorkspaceSessionLoad::Loaded { document, .. } = &state.current else {
        panic!("explicit retry must commit");
    };
    assert_eq!(document.workspace_snapshot().unwrap(), snapshot);
    drop(state);
    assert_retained(&root, visual, &snapshot, editor_id, &draft);
}

/// The persistent recovery overlay can be hidden to free up the terminal's view; when exiting due
/// to a workspace interruption, the real reason should be displayed again. The failure prompt for
/// exiting from the top bar must be located below the title bar and should provide an explicit
/// option to "abandon saving and exit" to prevent freezing during exit.
///
/// @author kongweiguang
#[gpui_kit::test]
fn persistence_recovery_dismisses_and_quit_failure_offers_escape_below_titlebar(
    app: &mut TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::root::{QuitIntent, RootViewEvent};

    let (runtime, root, visual) = fixture(app);
    let repository = Arc::new(MemoryWorkspaceRepository(Mutex::new(
        MemoryRepositoryState {
            current: WorkspaceSessionLoad::Missing,
            reads: VecDeque::from([ReadResult::Current]),
            saves: VecDeque::new(),
            read_count: 0,
            attempts: Vec::new(),
        },
    )));
    let (snapshot, editor_id, draft) = install_recovery(
        &root,
        visual,
        repository.clone(),
        WorkspaceSessionSaveOutcome::OutcomeUnknown,
    );
    settle(&runtime, visual);

    // First, complete a verification step, then proceed to the state of “ReadbackConfirmedUncommitted” (the same state as shown in the user’s screenshot).
    click(visual, "workspace-persistence-readback", None);
    settle(&runtime, visual);
    assert!(button_visible(
        visual,
        "workspace-persistence-retry-uncommitted"
    ));
    assert!(button_visible(visual, "workspace-persistence-dismiss"));

    // After clicking the “Hide” button, the floating layer will immediately disappear. However, the underlying persistent state of the data and the editor’s draft remains unchanged.
    click(visual, "workspace-persistence-dismiss", None);
    settle(&runtime, visual);
    assert!(
        !button_visible(visual, "workspace-persistence-retry-uncommitted"),
        "收起恢复浮层后不应继续遮挡工作台"
    );
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .persistence_state(),
            WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
        ));
    });
    assert_retained(&root, visual, &snapshot, editor_id, &draft);

    // Try to exit: Since the editor has dirty drafts, close the editor’s draft check function to
    // directly save the changes in the workspace and exit through the gate. Here, simply subscribe
    // to RootViewEvent, and verify the top bar position and the forced exit path during the failed
    // exit process.
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&root, move |_, event: &RootViewEvent, _| {
            events.borrow_mut().push(event.clone());
        })
    });
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.pending_quit_intent = Some(QuitIntent::Exit);
            root.emit_quit_ready(cx);
        });
    });
    settle(&runtime, visual);

    // If the exit preparation fails, the system should display the message “Real ReadbackConfirmedUncommitted”, and then re-open the floating layer to proceed with the recovery process.
    root.read_with(visual, |root, _| {
        let failure = root
            .quit_preparation_failure
            .as_deref()
            .expect("工作区未提交必须阻断普通退出并给出提示");
        assert!(
            failure.contains("工作区写入尚未提交") || failure.contains("not committed"),
            "应准确反映 ReadbackConfirmedUncommitted 而非误报 Busy: {failure}"
        );
    });
    assert!(
        button_visible(visual, "workspace-persistence-retry-uncommitted"),
        "退出失败后恢复浮层应自动重新可见"
    );
    assert!(button_visible(visual, "quit-preparation-retry"));
    assert!(button_visible(visual, "quit-preparation-force-exit"));
    assert!(button_visible(visual, "quit-preparation-cancel"));

    // The button for exiting the prompt bar must be located below the 36px-wide title bar, to avoid overlapping with the macOS traffic light or window controls.
    let force_exit_bounds = visual.update(|window, app| {
        window.draw(app).clear(app);
        gpui_kit::base::test_support::find(window, &[], &"quit-preparation-force-exit".into())
            .expect("quit-preparation-force-exit button must be visible")
            .bounds()
    });
    assert!(
        force_exit_bounds.origin.y >= px(36.),
        "退出准备失败栏必须渲染在 36px 标题栏下方，实际 y={:?}",
        force_exit_bounds.origin.y
    );

    // Clicking "Abandon saving and exit" should skip the persistence to disk of failed workspace, and after proper cleanup by the host, QuitReady will be dispatched.
    click(visual, "quit-preparation-force-exit", None);
    settle(&runtime, visual);
    assert!(
        matches!(
            events.borrow().as_slice(),
            [RootViewEvent::QuitReady {
                intent: QuitIntent::Exit,
                ..
            }]
        ),
        "点击放弃保存并退出必须正常派发 QuitReady: {:?}",
        events.borrow()
    );
}
