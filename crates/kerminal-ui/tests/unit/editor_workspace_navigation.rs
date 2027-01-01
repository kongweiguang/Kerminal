//! The file workspace backend restores and explicitly activates the real GPUI projection regression.
//!
//! @author kongweiguang

use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc};

use async_trait::async_trait;
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement as _, Render, Subscription, TestAppContext,
    VisualTestContext, Window,
};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    files::{FileAccessProvider, FileBookmarkRepository, FileService, editor::FileEditorService},
};
use kerminal_domain::files::{
    BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FileEndpoint, FilePreview,
    TextDocument, WriteTextRequest, WriteTextResult,
};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

use super::{
    EditorConfirmation, EditorWorkspaceProjection, FileEditorWorkspace, FileEditorWorkspaceEvent,
};
use crate::features::files::FileTargetNameLookup;

#[path = "editor_workspace_group_close.rs"]
mod group_close_tests;

/// Monitor real Entity events and read the projections at that time, to avoid only asserting internal fields while missing changes received by the Root.
struct ProjectionObserver {
    snapshots: Vec<EditorWorkspaceProjection>,
    events: Vec<FileEditorWorkspaceEvent>,
    _subscription: Subscription,
}

impl ProjectionObserver {
    /// Subscriptions and observers exist together, and every step of the test involves emptying the GPUI events before checking the snapshot.
    ///
    /// @author kongweiguang
    fn new(editor: &Entity<FileEditorWorkspace>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(editor, |observer, editor, event, cx| {
            observer.events.push(event.clone());
            if matches!(event, FileEditorWorkspaceEvent::WorkspaceProjectionChanged) {
                observer
                    .snapshots
                    .push(editor.read(cx).workspace_projection());
            }
        });
        Self {
            snapshots: Vec::new(),
            events: Vec::new(),
            _subscription: subscription,
        }
    }
}

/// By fixing two distinct endpoints, it is ensured that the test does not depend on the actual existence of paths.
///
/// @author kongweiguang
fn endpoint(name: &str) -> FileEndpoint {
    FileEndpoint::Local {
        path: PathBuf::from(format!("C:/navigation-fixture/{name}")),
    }
}

/// Mount the actual editing workspace and its projected subscriptions; keep the independent Tokio runtime in a state where reading tasks are pending.
///
/// @author kongweiguang
fn fixture(
    app: &mut TestAppContext,
) -> (
    Runtime,
    Entity<FileEditorWorkspace>,
    Entity<ProjectionObserver>,
    &mut VisualTestContext,
) {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let files = FileService::new(vec![Arc::new(NoIoProvider)], Arc::new(NoBookmarks))
        .expect("fixture file ports are registered");
    let service = FileEditorService::new(files);
    app.update(gpui_kit::init);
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
        let observer = cx.new(|cx| ProjectionObserver::new(&editor, cx));
        *mounted_out.borrow_mut() = Some((editor.clone(), observer));
        gpui_kit::base::Root::new(editor, window, cx)
    });
    let (editor, observer) = mounted.borrow_mut().take().expect("editor fixture mounted");
    (runtime, editor, observer, visual)
}

/// The root layer only provides the mount location. The confirmation button and status still come from the production editor entity.
struct ConfirmationHost {
    editor: Entity<FileEditorWorkspace>,
}

impl Render for ConfirmationHost {
    /// Render the production confirmation content according to the current window theme, to avoid testing the rebuild button or actions.
    /// @author kongweiguang
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        let theme = crate::theme::ThemeTokens::current(window, cx);
        self.editor
            .update(cx, |editor, cx| editor.render_root_confirmation(theme, cx))
            .unwrap_or_else(|| gpui_kit::div().into_any_element())
    }
}

/// The independent window only displays the actual confirmation view. The file port remains in read-only mode, and no background I/O operations are performed.
/// @author kongweiguang
fn confirmation_fixture(
    app: &mut TestAppContext,
    confirmation: EditorConfirmation,
) -> (Runtime, Entity<FileEditorWorkspace>, &mut VisualTestContext) {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let files = FileService::new(vec![Arc::new(NoIoProvider)], Arc::new(NoBookmarks))
        .expect("fixture file ports are registered");
    let service = FileEditorService::new(files);
    app.update(gpui_kit::init);
    let mounted = Rc::new(RefCell::new(None));
    let mounted_out = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let editor = cx.new(|cx| {
            let mut editor = FileEditorWorkspace::new(
                service,
                executor,
                FileTargetNameLookup::default(),
                window,
                cx,
            );
            editor.confirmation = Some(confirmation);
            editor
        });
        *mounted_out.borrow_mut() = Some(editor.clone());
        let host = cx.new(|_| ConfirmationHost { editor });
        gpui_kit::base::Root::new(host, window, cx)
    });
    let editor = mounted
        .borrow_mut()
        .take()
        .expect("confirmation fixture mounted");
    (runtime, editor, visual)
}

/// Click cancel to confirm the cancellation, discard, or save the arrangement. Clicking cancel only cancels the pending confirmation.
/// @author kongweiguang
#[gpui_kit::test]
fn unsaved_file_confirmation_orders_actions_and_cancel_preserves_the_request_boundary(
    app: &mut TestAppContext,
) {
    for quit in [false, true] {
        let confirmation = if quit {
            EditorConfirmation::Quit(endpoint("draft.txt"))
        } else {
            EditorConfirmation::Close(endpoint("draft.txt"))
        };
        let (_runtime, editor, visual) = confirmation_fixture(app, confirmation);
        visual.simulate_resize(gpui_kit::size(gpui_kit::px(1000.), gpui_kit::px(700.)));
        visual.run_until_parked();
        visual.update(|window, app| window.draw(app).clear(app));
        visual.update(|window, app| window.draw(app).clear(app));
        let cancel = visual
            .debug_bounds("file-editor-confirm-cancel")
            .expect("取消按钮应可测量");
        let discard = visual
            .debug_bounds(if quit {
                "file-editor-discard-continue-quit"
            } else {
                "file-editor-discard-close"
            })
            .expect("丢弃按钮应可测量");
        let save = visual
            .debug_bounds(if quit {
                "file-editor-save-continue-quit"
            } else {
                "file-editor-save-close"
            })
            .expect("保存按钮应可测量");
        assert!(cancel.right() <= discard.origin.x);
        assert!(discard.right() <= save.origin.x);
        visual.simulate_click(cancel.center(), Default::default());
        visual.run_until_parked();
        visual.update(|_, app| assert!(editor.read(app).confirmation.is_none()));
    }
}

/// Sent the recovery intentions and read all relevant events. The Tokio file reading process will not be proceeded to cover the pending cases.
///
/// @author kongweiguang
fn open(
    editor: &Entity<FileEditorWorkspace>,
    visual: &mut VisualTestContext,
    file: &FileEndpoint,
    activate: bool,
) {
    editor.update(visual, |workspace, cx| {
        workspace
            .open_workspace_file(file.clone(), "fixture".to_owned(), false, activate, cx)
            .expect("fixture editor tab is accepted");
    });
    visual.run_until_parked();
}

/// The backend component B must be published along with its projections. However, it’s important to ensure that the Root doesn’t mistakenly identify B as a user-selected component.
///
/// @author kongweiguang
#[gpui_kit::test]
fn background_file_open_preserves_active_projection_until_explicit_activation(
    app: &mut TestAppContext,
) {
    let (_runtime, editor, observer, visual) = fixture(app);
    let first = endpoint("a.txt");
    let second = endpoint("b.txt");
    open(&editor, visual, &first, true);
    let before = observer.read_with(visual, |observer, _| observer.snapshots.len());

    open(&editor, visual, &second, false);
    observer.read_with(visual, |observer, _| {
        let emitted = &observer.snapshots[before..];
        assert!(
            !emitted.is_empty(),
            "background tab must publish its projection"
        );
        assert!(
            emitted
                .iter()
                .all(|snapshot| snapshot.active_endpoint.as_ref() == Some(&first))
        );
        let latest = emitted.last().unwrap();
        assert_eq!(latest.tabs.len(), 2);
        assert!(latest.tabs.iter().all(|tab| tab.loading));
        assert!(
            latest
                .tabs
                .iter()
                .any(|tab| tab.endpoint == first && tab.active)
        );
        assert!(
            latest
                .tabs
                .iter()
                .any(|tab| tab.endpoint == second && !tab.active)
        );
    });

    let before_activate = observer.read_with(visual, |observer, _| observer.snapshots.len());
    open(&editor, visual, &second, true);
    observer.read_with(visual, |observer, _| {
        let emitted = &observer.snapshots[before_activate..];
        assert!(
            !emitted.is_empty(),
            "explicit activation must publish a projection"
        );
        assert_eq!(
            emitted.last().unwrap().active_endpoint.as_ref(),
            Some(&second)
        );
    });
}

/// Regardless of which of the two files we attempt to restore first, only the active file specified by the descriptor will become the active projection.
///
/// @author kongweiguang
#[gpui_kit::test]
fn pending_restore_order_does_not_select_the_background_file(app: &mut TestAppContext) {
    for background_first in [false, true] {
        let (_runtime, editor, observer, visual) = fixture(app);
        let first = endpoint("active.txt");
        let second = endpoint("background.txt");
        if background_first {
            open(&editor, visual, &second, false);
            open(&editor, visual, &first, true);
        } else {
            open(&editor, visual, &first, true);
            open(&editor, visual, &second, false);
        }
        observer.read_with(visual, |observer, _| {
            assert!(!observer.snapshots.is_empty());
            assert!(
                observer
                    .snapshots
                    .iter()
                    .all(|snapshot| { snapshot.active_endpoint.as_ref() != Some(&second) })
            );
            let latest = observer.snapshots.last().unwrap();
            assert_eq!(latest.active_endpoint.as_ref(), Some(&first));
            assert_eq!(latest.tabs.len(), 2);
            assert!(latest.tabs.iter().all(|tab| tab.loading));
        });
    }
}

/// No disk or network access required; this test does not activate the Tokio runtime. All file operations remain pending.
struct NoIoProvider;

#[async_trait]
impl FileAccessProvider for NoIoProvider {
    /// The actual IO operations should not be performed during testing; instead, the fixture endpoints should be utilized for that purpose.
    fn supports(&self, _: &FileEndpoint) -> bool {
        true
    }

    /// Uncovered directory operations are explicitly prohibited.
    async fn list_directory(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        Err(AppError::unsupported("navigation fixture"))
    }

    /// The preview operation is clearly rejected.
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("navigation fixture"))
    }

    /// Even if the runtime is advanced, the read operation remains pending, and no actual file operations are performed.
    async fn read_text_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<TextDocument> {
        std::future::pending().await
    }

    /// Uncovered write operations are explicitly rejected.
    async fn write_text_file(
        &self,
        _: CancellationToken,
        _: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        Err(AppError::unsupported("navigation fixture"))
    }

    /// Uncovered directory creation operations are explicitly rejected.
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        Err(AppError::unsupported("navigation fixture"))
    }

    /// Renaming operations that are not covered by any policies are explicitly rejected.
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("navigation fixture"))
    }

    /// Unauthorized permission operations are clearly rejected.
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        Err(AppError::unsupported("navigation fixture"))
    }

    /// Deletion operations that do not cover any areas are clearly rejected.
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("navigation fixture"))
    }
}

/// This test does not use bookmarks. The storage system only needs to meet the requirements established by FileService.
struct NoBookmarks;

#[async_trait]
impl FileBookmarkRepository for NoBookmarks {
    /// Do not read user bookmarks.
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }

    /// It is not allowed to write data from the fixture into bookmarks.
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Err(AppError::unsupported("navigation fixture"))
    }
}
