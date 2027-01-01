//! When multiplexing files across entry points, verify the read-only transactions of the workspace, running state, and actual editors.
//!
//! @author kongweiguang

use std::{cell::RefCell, collections::BTreeMap, rc::Rc, sync::Arc};

use async_trait::async_trait;
use gpui_kit::{TestAppContext, VisualTestContext};
use kerminal_application::{
    ApplicationTaskExecutor,
    files::{FileAccessProvider, FileBookmarkRepository, FileService, editor::FileEditorService},
    workspace::{WorkspaceFileSource, WorkspaceSessionDocument, WorkspaceSessionRevision},
};
use kerminal_domain::files::{
    BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FilePreview, FileRevision,
    LineEnding, TextDocument, WriteTextRequest, WriteTextResult,
};
use tokio::runtime::{Builder, Runtime};

use super::*;
use crate::features::{
    editor::FileEditorWorkspace, files::FileTargetNameLookup,
    workspace_controller::WorkspaceController, workspace_tabs::WorkspaceTabEvent,
};

/// The Real Editor uses only isolated memory files for storage purposes. All saved files remain in transit until verification is completed; any attempts to write data back to these files will fail.
fn editor_fixture(
    app: &mut TestAppContext,
    filesystem_readonly: bool,
) -> (Runtime, Entity<FileEditorWorkspace>, &mut VisualTestContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let files = FileService::new(
        vec![Arc::new(MemoryFile {
            readonly: filesystem_readonly,
        })],
        Arc::new(NoBookmarks),
    )
    .unwrap();
    let service = FileEditorService::new(files);
    let mounted = Rc::new(RefCell::new(None));
    let mounted_out = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let editor = cx.new(|cx| {
            FileEditorWorkspace::new(
                service,
                executor,
                FileTargetNameLookup::default(),
                window,
                cx,
            )
        });
        *mounted_out.borrow_mut() = Some(editor.clone());
        gpui_kit::base::Root::new(editor, window, cx)
    });
    let editor = mounted.borrow_mut().take().expect("editor mounted");
    (runtime, editor, visual)
}

/// By fixing the SSH host and absolute path, we ensure that the tests cover all possible scenarios related to SFTP and Compose.
fn fixture_endpoint() -> FileEndpoint {
    FileEndpoint::Remote {
        host_id: HostId::parse("host-a").unwrap(),
        path: RemotePath::parse("/srv/compose.yaml").unwrap(),
    }
}

/// The source of the description can vary, but both the read-only policy and the host path must remain on the same stable TabId.
fn fixture_workspace(
    source: WorkspaceFileSource,
    access: WorkspaceFileAccess,
) -> (WorkspaceController, WorkspaceFileRuntime, TabId) {
    let tab_id = TabId::new();
    let host_id = HostId::parse("host-a").unwrap();
    let tab = WorkspaceSessionTab::WorkspaceFile {
        id: tab_id.clone(),
        tab_group_id: None,
        title: "compose.yaml".to_owned(),
        machine_id: host_id.as_str().to_owned(),
        target: WorkspaceTargetRef::Ssh { host_id },
        path: "/srv/compose.yaml".to_owned(),
        root_path: None,
        access,
        source,
    };
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: None,
        selected_machine_id: Some("host-a".to_owned()),
        terminal_tabs: vec![tab],
        terminal_panes: Vec::new(),
        tab_groups: BTreeMap::new(),
    };
    let mut document = WorkspaceSessionDocument::empty_v3();
    document.update_known_fields(&snapshot).unwrap();
    let controller =
        WorkspaceController::from_loaded(document, WorkspaceSessionRevision::new("fixture"))
            .unwrap();
    let files = WorkspaceFileRuntime::from_snapshot(&snapshot);
    (controller, files, tab_id)
}

/// Alternately use GPUI and the independent Tokio runtime to ensure that the real file editor has enough memory available for reading the responses.
fn open_editor(
    runtime: &Runtime,
    editor: &Entity<FileEditorWorkspace>,
    visual: &mut VisualTestContext,
    endpoint: &FileEndpoint,
    readonly: bool,
) {
    editor.update(visual, |workspace, cx| {
        workspace
            .open_workspace_file(
                endpoint.clone(),
                "compose.yaml".to_owned(),
                readonly,
                true,
                cx,
            )
            .unwrap();
    });
    for _ in 0..32 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        visual.run_until_parked();
        if editor.read_with(visual, |workspace, _| {
            workspace
                .workspace_projection()
                .tabs
                .iter()
                .any(|tab| tab.endpoint == *endpoint && !tab.loading)
        }) {
            return;
        }
    }
    panic!("editor did not consume the in-memory read result");
}

/// Use the real editing component to generate dirty files. This prevents tests from simply creating one “dirty” flag.
fn type_draft(editor: &Entity<FileEditorWorkspace>, visual: &mut VisualTestContext) {
    visual.update(|window, app| {
        assert!(editor.update(app, |workspace, cx| {
            workspace.focus_active_editor(window, cx)
        }));
        window.draw(app).clear(app);
    });
    visual.simulate_keystrokes("x");
    visual.run_until_parked();
    assert!(editor.read_with(visual, |workspace, _| workspace.has_unsaved_changes()));
}

/// When an ordinary file is opened for the first time, the tab surrounding it becomes locked. Once the regular entry is activated later, the lock remains in place, and the file cannot be made read-write again.
#[gpui_kit::test]
fn editable_sftp_then_compose_reuses_one_readonly_tab(app: &mut TestAppContext) {
    let (runtime, editor, visual) = editor_fixture(app, false);
    let endpoint = fixture_endpoint();
    let (mut controller, mut files, id) =
        fixture_workspace(WorkspaceFileSource::Sftp, WorkspaceFileAccess::Editable);
    open_editor(&runtime, &editor, visual, &endpoint, false);
    files.set_result(&id, Ok(Some(endpoint.clone())));
    visual.update(|_, cx| {
        assert_eq!(files.tab_for_endpoint(&endpoint), Some(id.clone()));
        assert!(
            files
                .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
                .unwrap()
        );
        assert_eq!(controller.snapshot().terminal_tabs.len(), 1);
        assert_eq!(files.tab_for_endpoint(&endpoint), Some(id.clone()));
        assert!(files.workspace_file_requires_readonly(&endpoint));
        assert!(matches!(
            &controller.snapshot().terminal_tabs[0],
            WorkspaceSessionTab::WorkspaceFile {
                id: actual,
                source: WorkspaceFileSource::Sftp,
                access: WorkspaceFileAccess::Readonly,
                ..
            } if actual == &id
        ));
        assert_eq!(files.tabs[&id].tab, controller.snapshot().terminal_tabs[0]);
        assert_eq!(
            editor
                .read(cx)
                .workspace_file_readonly_before_restriction(&endpoint, cx)
                .unwrap(),
            Some(true)
        );
        editor.update(cx, |workspace, cx| {
            workspace
                .open_workspace_file(
                    endpoint.clone(),
                    "compose.yaml".to_owned(),
                    files.workspace_file_requires_readonly(&endpoint),
                    true,
                    cx,
                )
                .unwrap();
        });
        assert!(editor.read(cx).workspace_projection().tabs[0].readonly);
    });
}

/// When Compose is opened for the first time, the normal file entry uses the original Tab. In this case, both the file system permissions and the workspace read-only policy still apply.
#[gpui_kit::test]
fn readonly_compose_then_sftp_reuses_its_original_tab(app: &mut TestAppContext) {
    let (runtime, editor, visual) = editor_fixture(app, false);
    let endpoint = fixture_endpoint();
    let (mut controller, mut files, id) = fixture_workspace(
        WorkspaceFileSource::ComposeYaml,
        WorkspaceFileAccess::Readonly,
    );
    open_editor(&runtime, &editor, visual, &endpoint, true);
    files.set_result(&id, Ok(Some(endpoint.clone())));
    visual.update(|_, cx| {
        assert_eq!(files.tab_for_endpoint(&endpoint), Some(id.clone()));
        assert!(
            !files
                .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
                .unwrap()
        );
        editor.update(cx, |workspace, cx| {
            workspace
                .open_workspace_file(
                    endpoint.clone(),
                    "compose.yaml".to_owned(),
                    files.workspace_file_requires_readonly(&endpoint),
                    true,
                    cx,
                )
                .unwrap();
        });
        assert_eq!(controller.snapshot().terminal_tabs.len(), 1);
        assert_eq!(files.tab_for_endpoint(&endpoint), Some(id));
        assert!(editor.read(cx).workspace_projection().tabs[0].readonly);
    });
}

/// Dirty text and files that are still being written cannot be locked. The original tags, workspace, and editing permissions remain intact and can be restored.
#[gpui_kit::test]
fn dirty_and_saving_file_reject_readonly_restriction(app: &mut TestAppContext) {
    let (runtime, editor, visual) = editor_fixture(app, false);
    let endpoint = fixture_endpoint();
    let (mut controller, mut files, id) =
        fixture_workspace(WorkspaceFileSource::Sftp, WorkspaceFileAccess::Editable);
    open_editor(&runtime, &editor, visual, &endpoint, false);
    files.set_result(&id, Ok(Some(endpoint.clone())));
    type_draft(&editor, visual);
    let original = controller.snapshot().clone();
    let projection = editor.read_with(visual, |workspace, _| workspace.workspace_projection());
    visual.update(|_, cx| {
        let error = files
            .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
            .unwrap_err();
        assert!(error.public_message().contains("未保存"));
        assert_eq!(controller.snapshot(), &original);
        assert_eq!(files.tabs[&id].tab, original.terminal_tabs[0]);
        assert_eq!(editor.read(cx).workspace_projection(), projection);
        assert!(!files.workspace_file_requires_readonly(&endpoint));
    });

    // Save the binding using the `secondary` modifier key (cmd on macOS, ctrl on other platforms).
    // Directly pressing `ctrl-s` on macOS will not trigger a save operation, which may lead to
    // subsequent assertions misinterpreting the state as “not saved”.
    visual.simulate_keystrokes("secondary-s");
    visual.run_until_parked();
    visual.update(|_, cx| {
        let error = files
            .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
            .unwrap_err();
        assert!(error.public_message().contains("正在保存"));
        assert_eq!(controller.snapshot(), &original);
        assert!(!files.workspace_file_requires_readonly(&endpoint));
        assert!(editor.read(cx).workspace_projection().tabs[0].dirty);
    });
}

/// When the controller occupies the resource and is in the gate state, it cannot modify the editor or enter the running state. After the gate is released, the same tag can be re-enforced.
#[gpui_kit::test]
fn blocked_controller_keeps_the_editor_policy_and_allows_retry(app: &mut TestAppContext) {
    let (runtime, editor, visual) = editor_fixture(app, false);
    let endpoint = fixture_endpoint();
    let (mut controller, mut files, id) =
        fixture_workspace(WorkspaceFileSource::Sftp, WorkspaceFileAccess::Editable);
    open_editor(&runtime, &editor, visual, &endpoint, false);
    files.set_result(&id, Ok(Some(endpoint.clone())));
    let original = controller.snapshot().clone();
    controller
        .apply_tab_event(WorkspaceTabEvent::Close(id.clone()))
        .unwrap();
    visual.update(|_, cx| {
        assert!(
            files
                .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
                .is_err()
        );
        assert_eq!(controller.snapshot(), &original);
        assert_eq!(files.tabs[&id].tab, original.terminal_tabs[0]);
        assert_eq!(
            editor
                .read(cx)
                .workspace_file_readonly_before_restriction(&endpoint, cx)
                .unwrap(),
            Some(false)
        );
        assert!(!editor.read(cx).workspace_projection().tabs[0].readonly);
        assert!(controller.discard_pending_resource_operation());
        assert!(
            files
                .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
                .unwrap()
        );
        assert!(editor.read(cx).workspace_projection().tabs[0].readonly);
    });
}

/// The file system is read-only, so it will not be mistakenly considered as a workspace policy. When the controller rejects it, both permissions remain unchanged.
#[gpui_kit::test]
fn filesystem_readonly_remains_distinct_from_workspace_policy(app: &mut TestAppContext) {
    let (runtime, editor, visual) = editor_fixture(app, true);
    let endpoint = fixture_endpoint();
    let (mut controller, mut files, id) =
        fixture_workspace(WorkspaceFileSource::Sftp, WorkspaceFileAccess::Editable);
    open_editor(&runtime, &editor, visual, &endpoint, false);
    files.set_result(&id, Ok(Some(endpoint.clone())));
    controller
        .apply_tab_event(WorkspaceTabEvent::Close(id.clone()))
        .unwrap();
    visual.update(|_, cx| {
        assert!(editor.read(cx).workspace_projection().tabs[0].readonly);
        assert_eq!(
            editor
                .read(cx)
                .workspace_file_readonly_before_restriction(&endpoint, cx)
                .unwrap(),
            Some(false)
        );
        assert!(
            files
                .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
                .is_err()
        );
        assert!(editor.read(cx).workspace_projection().tabs[0].readonly);
        assert_eq!(
            editor
                .read(cx)
                .workspace_file_readonly_before_restriction(&endpoint, cx)
                .unwrap(),
            Some(false)
        );
        assert!(!files.workspace_file_requires_readonly(&endpoint));
    });
}

/// Even those persistent descriptions that have not been assembled or have encountered failures can be reused and consolidated. The same editing buffer can be used again when a full recovery is achieved.
#[gpui_kit::test]
fn pending_and_failed_descriptors_keep_identity_during_restriction(app: &mut TestAppContext) {
    let (_runtime, editor, visual) = editor_fixture(app, false);
    let endpoint = fixture_endpoint();
    for failed in [false, true] {
        let (mut controller, mut files, id) =
            fixture_workspace(WorkspaceFileSource::Sftp, WorkspaceFileAccess::Editable);
        if failed {
            files.set_result(
                &id,
                Err((
                    WorkspaceRestoreFailure::ResourceFailure,
                    "fixture failure".into(),
                )),
            );
        }
        visual.update(|_, cx| {
            assert_eq!(files.tab_for_endpoint(&endpoint), Some(id.clone()));
            assert!(
                files
                    .restrict_file_to_readonly(&mut controller, &editor, &id, &endpoint, cx)
                    .unwrap()
            );
            assert_eq!(controller.snapshot().terminal_tabs.len(), 1);
            assert_eq!(files.tab_for_endpoint(&endpoint), Some(id.clone()));
            assert!(files.workspace_file_requires_readonly(&endpoint));
            assert_eq!(files.tabs[&id].tab, controller.snapshot().terminal_tabs[0]);
            assert!(editor.read(cx).workspace_projection().tabs.is_empty());
            assert_eq!(
                matches!(
                    files.restore_state(&id),
                    Some(WorkspaceFileRestoreState::Failed { .. })
                ),
                failed
            );
        });
    }
}

/// The memory file can only be read; any attempts to save the data will result in a wait condition, as the simulation remains stable until a confirmation of the write operation is received.
struct MemoryFile {
    readonly: bool,
}

#[async_trait]
impl FileAccessProvider for MemoryFile {
    /// The test endpoints are determined by the caller, and no attempt is made to query the actual file system.
    fn supports(&self, _: &FileEndpoint) -> bool {
        true
    }

    /// The directory operation failed due to unspecified reasons.
    async fn list_directory(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        Err(AppError::unsupported("fixture"))
    }

    /// The preview operation failed due to unspecified reasons.
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("fixture"))
    }

    /// Both the original text and revisions can be verified to be genuine drafts, without any need to access the disk or network.
    async fn read_text_file(
        &self,
        _: CancellationToken,
        endpoint: FileEndpoint,
        _: usize,
    ) -> AppResult<TextDocument> {
        Ok(TextDocument {
            endpoint,
            content: "services: {}\n".to_owned(),
            line_ending: LineEnding::Lf,
            revision: FileRevision {
                size: 13,
                modified: None,
                permissions: None,
                content_digest: None,
            },
            readonly: self.readonly,
            truncated: false,
        })
    }

    /// It will not return the forged write results until the test ends, after which time it will be canceled by the runtime.
    async fn write_text_file(
        &self,
        _: CancellationToken,
        _: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        std::future::pending().await
    }

    /// The test does not involve any directory writing operations.
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        Err(AppError::unsupported("fixture"))
    }
    /// The test does not involve any renaming operations.
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("fixture"))
    }
    /// The test does not require any write operations involving permissions.
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        Err(AppError::unsupported("fixture"))
    }
    /// Testing does not involve deletion.
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("fixture"))
    }
}

/// The bookmark has nothing to do with this transaction. The adapter does not read from or write to user data at all.
struct NoBookmarks;

#[async_trait]
impl FileBookmarkRepository for NoBookmarks {
    /// Do not read user bookmarks.
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }
    /// It is prohibited to write data from the fixture into bookmarks.
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Err(AppError::unsupported("fixture"))
    }
}
