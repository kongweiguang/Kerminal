//! The FilesPane lifecycle regression test utilizes a shared IO-free service and window fixture.
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use gpui_kit::{AppContext as _, Context, Entity, TestAppContext, VisualTestContext};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    files::{FileAccessProvider, FileBookmarkRepository, FileService},
    transfers::{
        TransferBackend, TransferExecutionContext, TransferExecutionError, TransferQueueOptions,
        TransferService,
    },
};
use kerminal_domain::files::{
    BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FileEndpoint, FileEntry,
    FileEntryKind, FilePreview, TextDocument, WriteTextRequest, WriteTextResult,
};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

use crate::features::files::{FilePaneSide, FileTargetNameLookup, FilesPane};

impl FilesPane {
    /// Test assistance: Triggers the switch to production view mode (including sending the ViewModeChanged event), for use in root integration regression tests.
    ///
    /// @author kongweiguang
    pub(crate) fn toggle_tree_view_for_test(&mut self, cx: &mut Context<Self>) {
        self.toggle_tree_view(cx);
    }

    /// Test assistance: Enables root and expanded subdirectories in the compact right rail tree view, without bypassing the production directory state machine.
    ///
    /// @author kongweiguang
    pub(crate) fn seed_expanded_tree_subdirectory_for_test(
        &mut self,
        root: FileEndpoint,
        root_entries: Vec<FileEntry>,
        subdir: FileEndpoint,
        subdir_entries: Vec<FileEntry>,
    ) {
        let generation = self.panels[1].generation;
        self.panels[1].tree.rebind_generation(generation);
        self.panels[1]
            .tree
            .set_root_listing(root, generation, root_entries, true);
        let (request_id, _) = self.panels[1]
            .tree
            .begin_directory_request(&subdir, generation)
            .expect("test subdir request");
        assert!(self.panels[1].tree.complete_directory_request(
            &subdir,
            generation,
            request_id,
            true,
            Ok(DirectoryListing {
                directory: subdir.clone(),
                entries: subdir_entries,
            }),
        ));
        self.panels[1].tree.expand(&subdir);
    }

    /// Test assistance: Click on the file item in the current panel via the production entry to verify the event chain after opening the file in the tree view.
    ///
    /// @author kongweiguang
    pub(crate) fn open_entry_for_test(
        &mut self,
        side: usize,
        entry: FileEntry,
        cx: &mut Context<Self>,
    ) {
        self.open_entry(side, entry, cx);
    }

    /// Test assistance: Reads the currently visible tree node endpoints on the right rail, used to verify the tree's state after the transfer and the status of the selected area.
    ///
    /// @author kongweiguang
    pub(crate) fn tree_visible_endpoints_for_test(&self) -> Vec<FileEndpoint> {
        self.panels[1]
            .tree
            .visible_endpoints(self.show_hidden_files)
    }
}

/// Only file write operations are recorded. It is confirmed that the canceled path does not exceed the UI boundaries, and no changes are made.
#[derive(Default)]
pub(crate) struct MutationCalls {
    pub(crate) list_directory: AtomicUsize,
    pub(crate) create_directory: AtomicUsize,
    pub(crate) rename: AtomicUsize,
    pub(crate) chmod: AtomicUsize,
    pub(crate) delete: AtomicUsize,
    pub(crate) directory_listing: Mutex<Option<DirectoryListing>>,
}

/// For state-based FilesPane components, it’s necessary to use a separate runtime environment, and apply restrictions on allowing applications to access IO resources.
pub(crate) struct FilesPaneFixture {
    pub(crate) runtime: Runtime,
    pub(crate) pane: Entity<FilesPane>,
    pub(crate) mutations: Arc<MutationCalls>,
}

/// Create a FilesPane entity without any background IO operations. Using an explicit source seed ensures that the test does not rely on the implicit context that would be lost if the entity were deleted.
///
/// @author kongweiguang
pub(crate) fn entity_fixture(
    app: &mut TestAppContext,
    endpoint: FileEndpoint,
    seed: impl FnOnce(&mut FilesPane) + 'static,
) -> FilesPaneFixture {
    app.update(gpui_kit::init);
    let (runtime, files, transfers, executor, mutations) = services();
    let pane = app.update(|cx| {
        cx.new(|_| {
            let mut pane = FilesPane::new(
                files,
                transfers,
                executor,
                FileTargetNameLookup::default(),
                endpoint,
            );
            pane.initialized = true;
            pane.transfer_query_scope =
                kerminal_application::transfers::TransferQueryScope::origins(
                    pane.transfer_origin.clone(),
                );
            seed(&mut pane);
            seed_compact_context(&mut pane);
            pane
        })
    });
    FilesPaneFixture {
        runtime,
        pane,
        mutations,
    }
}

/// Create a FilesPane with a real GPUI window. The source and list focus are retained for verification purposes, to ensure proper routing of production events.
///
/// @author kongweiguang
pub(crate) fn window_fixture(
    app: &mut TestAppContext,
    endpoint: FileEndpoint,
    seed: impl FnOnce(&mut FilesPane) + 'static,
) -> (
    Runtime,
    Entity<FilesPane>,
    Arc<MutationCalls>,
    &mut VisualTestContext,
) {
    app.update(gpui_kit::init);
    let (runtime, files, transfers, executor, mutations) = services();
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let mounted_pane = mounted.clone();
    let files_for_view = files.clone();
    let transfers_for_view = transfers.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let pane = cx.new(|_| {
            let mut pane = FilesPane::new(
                files_for_view,
                transfers_for_view,
                executor_for_view,
                FileTargetNameLookup::default(),
                endpoint,
            );
            pane.initialized = true;
            pane.transfer_query_scope =
                kerminal_application::transfers::TransferQueryScope::origins(
                    pane.transfer_origin.clone(),
                );
            seed(&mut pane);
            seed_compact_context(&mut pane);
            pane
        });
        *mounted_pane.borrow_mut() = Some(pane.clone());
        gpui_kit::base::Root::new(pane, window, cx)
    });
    let pane = mounted
        .borrow_mut()
        .take()
        .expect("FilesPane window fixture mounted");
    draw(visual);
    (runtime, pane, mutations, visual)
}

/// The endpoints of the old fixtures are explicitly marked with their sources, ensuring that tests no longer rely on data that has been deleted from the production environment.
///
/// @author kongweiguang
pub(crate) fn seed_compact_context(pane: &mut FilesPane) {
    if pane.current_terminal_endpoint.is_some() {
        pane.compact_context = pane
            .current_terminal_binding
            .clone()
            .map(super::CompactFilesContext::Terminal)
            .unwrap_or_else(|| {
                super::CompactFilesContext::FileWorkspace(kerminal_domain::identity::TabId::new())
            });
    }
}

/// Draw two frames to complete the registration of the file list focus and test auxiliary nodes.
pub(crate) fn draw(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
}

/// Construct a complete remote endpoint to ensure that the fixture does not rely on the host's local path syntax.
pub(crate) fn remote_endpoint(
    host: &kerminal_domain::identity::HostId,
    path: &str,
) -> FileEndpoint {
    FileEndpoint::remote(host.clone(), path).expect("valid test endpoint")
}

/// Create stable test cases based on the parent endpoint, ensuring that the actual path remains consistent between trees and lists.
pub(crate) fn remote_entry(parent: &FileEndpoint, name: &str, kind: FileEntryKind) -> FileEntry {
    let FileEndpoint::Remote { host_id, path } = parent else {
        panic!("test directory must be remote");
    };
    FileEntry {
        endpoint: FileEndpoint::Remote {
            host_id: host_id.clone(),
            path: path.join_name(name).expect("valid test item name"),
        },
        name: name.to_owned(),
        kind,
        size: None,
        modified: None,
        permissions: None,
        is_hidden: name.starts_with('.'),
        raw: None,
    }
}

/// Install the directory snapshot that matches the specified generation, so that ineffective tests can separate the comparison objects from the results.
pub(crate) fn seed_listing(
    pane: &mut FilesPane,
    side: usize,
    generation: u64,
    entries: Vec<FileEntry>,
) {
    let directory = pane.panels[side].endpoint.clone();
    pane.panels[side].generation = generation;
    pane.panels[side].loading = false;
    pane.panels[side].set_listing(Some(DirectoryListing { directory, entries }));
}

/// Provide loaded targets for the actual drawer of the Root, to avoid interference from asynchronous file services and the actual disk during the focus regression process.
///
/// @author kongweiguang
pub(crate) fn seed_compact_listing(
    pane: &mut FilesPane,
    endpoint: FileEndpoint,
    entries: Vec<FileEntry>,
) {
    pane.initialized = true;
    pane.current_terminal_endpoint = Some(endpoint.clone());
    seed_compact_context(pane);
    pane.panels[1].endpoint = endpoint;
    pane.panels[1].requested_endpoint = None;
    seed_listing(pane, 1, 1, entries);
}

/// Boundary testing involves using strictly isolated runtimes, and ports that do not handle any transmission/file I/O operations.
pub(crate) fn services() -> (
    Runtime,
    FileService,
    TransferService,
    ApplicationTaskExecutor,
    Arc<MutationCalls>,
) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime can be created");
    let mutations = Arc::new(MutationCalls::default());
    let files = FileService::new(
        vec![Arc::new(StateOnlyFileProvider {
            mutations: mutations.clone(),
        })],
        Arc::new(EmptyBookmarks),
    )
    .expect("test file provider is registered");
    let transfers = TransferService::new(
        vec![Arc::new(DisabledTransferBackend)],
        runtime.handle().clone(),
        TransferQueueOptions::default(),
    )
    .expect("test transfer backend is registered");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    (runtime, files, transfers, executor, mutations)
}

/// Drive the regression of the Root through the production request interface, to avoid directly falsifying the target and generation status of the panel during testing.
///
/// @author kongweiguang
pub(crate) fn request_saved_host(
    pane: &mut FilesPane,
    side: FilePaneSide,
    host_id: kerminal_domain::identity::HostId,
    cx: &mut Context<FilesPane>,
) {
    pane.request_sftp_host(side, host_id, cx);
}

/// Switch the target to the production entry that has already passed the pre-check, allowing for the regression of persistence while verifying the actual panel status and events.
///
/// @author kongweiguang
pub(crate) fn bind_host_target(
    pane: &mut FilesPane,
    side: FilePaneSide,
    endpoint: FileEndpoint,
    cx: &mut Context<FilesPane>,
) {
    pane.bind_selected_endpoint(side, endpoint, cx);
}

/// Use the currently active identity to disable the host tag. Do not falsify the state of the file panel on the right side.
///
/// @author kongweiguang
pub(crate) fn close_active_host_tab(
    pane: &mut FilesPane,
    side: FilePaneSide,
    cx: &mut Context<FilesPane>,
) {
    if let Some(id) = pane.host_picker.host_tabs.active[side.index()] {
        pane.close_host_tab(side, id, cx);
    }
}

/// Read the actual panel values to ensure that the delayed acknowledgments do not overwrite the tags that are replaced later.
///
/// @author kongweiguang
pub(crate) fn panel_endpoint(pane: &FilesPane, side: FilePaneSide) -> FileEndpoint {
    pane.panels[side.index()].endpoint.clone()
}

/// Simulates the delayed navigation event of the unmounted file panel, still connected to the production lease and Root subscription gate.
///
/// @author kongweiguang
pub(crate) fn request_fixture_open(
    pane: &mut FilesPane,
    endpoint: FileEndpoint,
    cx: &mut Context<FilesPane>,
) {
    pane.request_open_file(endpoint, cx);
}

/// Root regression only controls the acceptance barrier, avoiding reliance on the real file system or transmission backend timing.
///
/// @author kongweiguang
pub(crate) fn begin_enqueue_barrier(pane: &mut FilesPane, cx: &mut Context<FilesPane>) {
    pane.begin_transfer_preparation([true, true], cx)
        .expect("test enqueue preparation");
    pane.transfer_submission.as_mut().expect("submission").phase =
        super::TransferSubmissionPhase::Enqueuing;
}

/// The barrier preventing the release of the real-time queue notification has been simulated. If you disable this test, you can resume performing the original user operations again.
///
/// @author kongweiguang
pub(crate) fn finish_enqueue_barrier(pane: &mut FilesPane) {
    pane.end_transfer_submission();
}

/// Any actual transmission is not supported. This prevents the UI lifecycle testing from accidentally causing the queue to be executed.
struct DisabledTransferBackend;

#[async_trait]
impl TransferBackend for DisabledTransferBackend {
    /// The test task failed to join the queue; the backend indicates that no requests can be executed.
    fn supports(&self, _: &kerminal_domain::files::TransferRequest) -> bool {
        false
    }

    /// Any unexpected calls will result in failure. Therefore, it is necessary to detect this issue through the observable UI status during testing.
    async fn execute(
        &self,
        _: TransferExecutionContext,
    ) -> Result<kerminal_application::transfers::TransferExecutionResult, TransferExecutionError>
    {
        panic!("state-only FilesPane fixture must not execute transfers")
    }
}

/// The file provider only allows the creation of panes; operations such as previewing, navigating directories, and writing data do not involve any access to the actual file system.
struct StateOnlyFileProvider {
    mutations: Arc<MutationCalls>,
}

#[async_trait]
impl FileAccessProvider for StateOnlyFileProvider {
    /// Accept all targets to ensure that the FilesPane remains initialized in a verifiable state. All IO operations are explicitly denied.
    fn supports(&self, _: &FileEndpoint) -> bool {
        true
    }

    /// Default read-back is denied; counting and explicit memory listing allow verification of the actual number of read-back operations, without performing any actual I/O.
    ///
    /// @author kongweiguang
    async fn list_directory(
        &self,
        _: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        self.mutations.list_directory.fetch_add(1, Ordering::AcqRel);
        if let Some(listing) = self
            .mutations
            .directory_listing
            .lock()
            .expect("in-memory listing mutex")
            .as_ref()
            .filter(|listing| listing.directory == endpoint)
            .cloned()
        {
            return Ok(listing);
        }
        Err(AppError::unsupported("state-only test provider"))
    }

    /// The test does not read any preview data, ensuring that IO operations occurring outside the service boundaries do not affect the results of the test.
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("state-only test provider"))
    }

    /// The test does not involve opening editable text files.
    async fn read_text_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<TextDocument> {
        Err(AppError::unsupported("state-only test provider"))
    }

    /// The test does not involve submitting any text for writing.
    async fn write_text_file(
        &self,
        _: CancellationToken,
        _: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        Err(AppError::unsupported("state-only test provider"))
    }

    /// After the directory creation and submission are completed, canceling the regression will result in an assertion that the count is still zero.
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        self.mutations
            .create_directory
            .fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }

    /// If the regression is canceled, the assertion count will still be zero.
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        self.mutations.rename.fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }

    /// When the record permission is submitted, canceling the regression will result in an assertion count still being zero.
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        self.mutations.chmod.fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }

    /// After the record deletion is submitted, if the regression is canceled, the assertion count will still be zero.
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        self.mutations.delete.fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }
}

/// The FilesPane lifecycle testing does not use bookmarks. However, the repository still needs to meet the requirements of FileService integration.
struct EmptyBookmarks;

#[async_trait]
impl FileBookmarkRepository for EmptyBookmarks {
    /// Returns an empty collection; no user data is read.
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }

    /// The test results are not saved as bookmarks.
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Err(AppError::unsupported("state-only test bookmarks"))
    }
}
