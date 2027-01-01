//! The root navigation and editor feedback of the file host have regressed; all file ports are implemented in memory.
//!
//! @author kongweiguang

use super::*;

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use gpui_kit::{TestAppContext, VisualTestContext};
use kerminal_application::{
    connections::management::{
        HostAuthenticationMode, HostDocumentRevision, HostDraft, HostGroupDeletionReceipt,
        HostGroupDraft, HostGroupSnapshot, HostManagementRepository, HostManagementService,
        HostRouteSettings, ManagedHost,
    },
    files::{FileAccessProvider, FileBookmarkRepository, FileService, editor::FileEditorService},
    plugins::{
        HostTypeDescriptor, HostTypeId, PluginDescriptor, PluginId, PluginRegistry,
        PluginRegistryBuilder,
    },
    workspace::WorkspaceSessionSnapshot,
};
use kerminal_domain::connections::{HostEndpoint, RemoteProtocol};
use kerminal_domain::files::{
    BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FilePreview, FileRevision,
    LineEnding, TextDocument, WriteTextRequest, WriteTextResult,
};
use kerminal_domain::preferences::ConfigRevision;
use tokio::{runtime::Runtime, sync::Notify};

use crate::features::workspace_controller::{WorkspaceController, WorkspaceRestoreFailure};
use crate::root::AppServices;

/// All endpoints use read-only memory for storing data. Cross-host tests do not involve access to disks, networks, or real users.
struct MemoryFiles;

#[async_trait]
impl FileAccessProvider for MemoryFiles {
    /// The complete endpoint identity is retained by the production service. Fixtures do not reject reads due to protocol differences.
    fn supports(&self, _: &FileEndpoint) -> bool {
        true
    }

    /// This group does not simulate directory contents, thereby avoiding the risk of mistaking navigation state tests for actual directory I/O acceptance tests.
    async fn list_directory(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        Err(AppError::unsupported(
            "memory fixture does not list directories",
        ))
    }

    /// Do not read the main content through the preview interface. Ensure that the testing only covers production editing use cases.
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("memory fixture does not preview"))
    }

    /// The same text and revisions can be used to trigger calculations for the “dirty” flag, without attempting to manipulate UI indicators.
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
                content_digest: None,
            },
            readonly: false,
            truncated: false,
        })
    }

    /// Saving is not a target of this navigation test. The request is clearly rejected, and no successful write operation is performed.
    async fn write_text_file(
        &self,
        _: CancellationToken,
        _: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        Err(AppError::unsupported("memory fixture does not write"))
    }

    /// It is prohibited to create actual directories during the process of setting up fixtures.
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture does not mutate"))
    }

    /// It is prohibited to accidentally rename real files using fixtures.
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture does not mutate"))
    }

    /// It is prohibited to modify the actual permissions of fixtures unexpectedly.
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture does not mutate"))
    }

    /// It is prohibited to accidentally delete the actual files through the fixture.
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("memory fixture does not mutate"))
    }
}

/// Bookmarks are not part of the host's navigation system. They use ports that have no persistent side effects.
struct NoBookmarks;

#[async_trait]
impl FileBookmarkRepository for NoBookmarks {
    /// Do not read real bookmarks, to avoid introducing user state into the fixture.
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }

    /// It is not allowed to write bookmarks while performing navigation tests.
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Err(AppError::unsupported(
            "memory fixture does not change bookmarks",
        ))
    }
}

/// Alternately activate both real executors to ensure that the assertion covers asynchronous notifications without relying on fixed sleep periods.
fn settle(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..32 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.run_until_parked();
}

/// Reuse the existing Root fake service, only inject the memory editor and explicitly install an empty workspace. Do not start the regular persistent service.
fn fixture(app: &mut TestAppContext) -> (Runtime, Entity<RootView>, &mut VisualTestContext) {
    fixture_with(app, |services| services)
}

/// Overlay the frozen services specified in the test on the isolated Root assembly, to avoid duplicating the entire set of fake ports for each gate use case.
fn fixture_with(
    app: &mut TestAppContext,
    configure: impl FnOnce(AppServices) -> AppServices,
) -> (Runtime, Entity<RootView>, &mut VisualTestContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |mut services| {
            let files = FileService::new(vec![Arc::new(MemoryFiles)], Arc::new(NoBookmarks))
                .expect("memory file service");
            services.file_editor = Some(FileEditorService::new(files));
            configure(services)
        });
    settle(&runtime, visual);
    root.update(visual, |root, _| {
        root.workspace_controller =
            Some(WorkspaceController::from_missing().expect("empty workspace"));
        root.workspace_files = WorkspaceFileRuntime::from_snapshot(
            root.workspace_controller
                .as_ref()
                .expect("controller")
                .snapshot(),
        );
        root.workspace_load_pending = false;
        root.center_panel = CenterPanel::Terminal;
    });
    (runtime, root, visual)
}

/// The frozen enablement view only disables the specified host type, while the rest of the cores continue to be registered statically as `kerminal`. It is used to verify the protocol gate.
///
/// @author kongweiguang
fn gated_plugins(disabled: &[&str]) -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    let kerminal = PluginId::new("kerminal").expect("core provider id");
    let disabled_provider = PluginId::new("test.disabled").expect("disabled provider id");
    builder.register_provider(PluginDescriptor::builtin(
        kerminal.clone(),
        "Kerminal",
        false,
    ));
    builder.register_provider(PluginDescriptor::new(
        disabled_provider.clone(),
        "Disabled",
        false,
    ));
    for (kind, name) in [
        ("local", "Local"),
        ("ssh", "SSH"),
        ("sftp", "SFTP"),
        ("telnet", "Telnet"),
        ("serial", "Serial"),
        ("rdp", "RDP"),
    ] {
        let legacy_unit = format!("kerminal.{kind}");
        let provider = if disabled.contains(&legacy_unit.as_str()) || disabled.contains(&kind) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_host_type(HostTypeDescriptor::new(
            HostTypeId::new(format!("host.{kind}")).expect("valid host type id"),
            provider,
            kind,
            name,
            None,
        ));
    }
    Arc::new(builder.freeze().expect("valid gated registry"))
}

/// There are three possible outcomes when verifying the authority confirmation receipt: missing in configuration, persistent protocol issues, or read failure.
#[derive(Clone, Copy)]
enum FixtureHostLookup {
    Absent,
    Persisted(RemoteProtocol),
    Failed,
}

/// Only read operations are allowed on the host storage; write operations fail explicitly, preventing the fixture from accessing the actual configuration directory.
struct FixtureHosts {
    control: FixtureHostControl,
}

/// Handle reading: After the recovery is completed, you can switch to the subsequent authoritative reading mode. You can also choose to suspend the request.
///
/// The resolution of file target names also involves the same host service. Therefore, the
/// assertion cannot simply count the total number of reads. Instead, it should use the condition
/// “failure to create in the directory after switching” as a counterproof to confirm that the
/// reconfirmation is indeed necessary, rather than reusing the old conclusion.
#[derive(Clone)]
struct FixtureHostControl {
    lookup: Arc<std::sync::Mutex<FixtureHostLookup>>,
    loads: Arc<AtomicUsize>,
    notify: Option<Arc<Notify>>,
    blocked: Arc<AtomicBool>,
}

impl FixtureHostControl {
    /// Only the results of subsequent reads are changed, without affecting the already completed recovery process.
    fn set_lookup(&self, lookup: FixtureHostLookup) {
        *self.lookup.lock().expect("fixture host lookup") = lookup;
    }

    /// The number of authoritative reads that have been initiated; used to confirm that the race condition use case indeed creates a pending window.
    fn loads(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }

    /// Determines whether subsequent reads should be delayed. It’s useful for testing scenarios where confirmation needs to be delayed before the receipt is sent.
    fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::SeqCst);
    }

    /// Allows the currently pending reads to proceed, ensuring that subsequent reads are completed according to the current outcome.
    fn release(&self) {
        self.blocked.store(false, Ordering::SeqCst);
        if let Some(notify) = &self.notify {
            notify.notify_waiters();
        }
    }
}

#[async_trait]
impl HostManagementRepository for FixtureHosts {
    /// The fixture does not provide permissions for configuration modification.
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Err(AppError::unsupported(
            "fixture host repository is read only",
        ))
    }

    /// The navigation directory remains empty. This ensures that the test only examines the authoritative protocols related to `load_host`.
    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        Ok(Arc::from([]))
    }

    /// If the test results indicate persistent issues, missing identities, or failed reads, the test results should be considered valid. Failure cannot be treated as a sign of deficiency.
    ///
    /// First, count the number of requests, then wait for the door to be closed. This allows
    /// testing to confirm that the request has been sent and that no acknowledgments have been
    /// consumed yet. The outcome is read after waiting, allowing testing to switch between
    /// different requests during their processing.
    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        self.control.loads.fetch_add(1, Ordering::SeqCst);
        if self.control.blocked.load(Ordering::SeqCst)
            && let Some(notify) = &self.control.notify
        {
            notify.notified().await;
        }
        let lookup = *self.control.lookup.lock().expect("fixture host lookup");
        match lookup {
            FixtureHostLookup::Absent => Ok(None),
            FixtureHostLookup::Failed => Err(AppError::infrastructure("fixture host read failure")),
            FixtureHostLookup::Persisted(protocol) => {
                Ok(Some(fixture_managed_host(host_id.clone(), protocol)))
            }
        }
    }

    /// The fixture does not save the host device.
    async fn save_host(
        &self,
        _: HostId,
        _: HostDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        Err(AppError::unsupported(
            "fixture host repository is read only",
        ))
    }

    /// The fixture does not delete the host.
    async fn delete_host(&self, _: &HostId, _: &ConfigRevision) -> AppResult<ManagedHost> {
        Err(AppError::unsupported(
            "fixture host repository is read only",
        ))
    }

    /// Empty groups help keep the navigation status as “unsynchronized”, rather than creating fake persistent host entries.
    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        Ok(HostGroupSnapshot::default())
    }

    /// The fixture does not save any groups.
    async fn save_group(
        &self,
        _: HostGroupDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        Err(AppError::unsupported(
            "fixture host repository is read only",
        ))
    }

    /// The fixture does not delete the group.
    async fn delete_group_and_reassign(
        &self,
        _: String,
        _: Option<String>,
        _: ConfigRevision,
        _: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        Err(AppError::unsupported(
            "fixture host repository is read only",
        ))
    }
}

/// Constructs a minimal persistent host identity. This field is used solely for protocol validation purposes, and does not contain any credentials or actual endpoints.
fn fixture_managed_host(id: HostId, protocol: RemoteProtocol) -> ManagedHost {
    ManagedHost {
        id,
        group_id: None,
        name: "fixture host".to_owned(),
        note: None,
        protocol,
        endpoint: HostEndpoint {
            host: "example.invalid".to_owned(),
            port: 22,
            username: "tester".to_owned(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: None,
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256("fixture-revision".to_owned()),
    }
}

/// Inject the host services from the same frozen enabled view to ensure that navigation and recovery share the same protocol gate.
fn host_service(lookup: FixtureHostLookup, disabled: &[&str]) -> HostManagementService {
    observed_host_service(lookup, disabled, None).0
}

/// Host services that can observe or switch between different read outcomes; `notify` is only used for use cases where authoritative reading needs to be suspended to avoid race conditions.
fn observed_host_service(
    lookup: FixtureHostLookup,
    disabled: &[&str],
    notify: Option<Arc<Notify>>,
) -> (HostManagementService, FixtureHostControl) {
    let control = FixtureHostControl {
        lookup: Arc::new(std::sync::Mutex::new(lookup)),
        loads: Arc::new(AtomicUsize::new(0)),
        blocked: Arc::new(AtomicBool::new(notify.is_some())),
        notify,
    };
    let repository = FixtureHosts {
        control: control.clone(),
    };
    (
        HostManagementService::new(Arc::new(repository)).with_plugins(gated_plugins(disabled)),
        control,
    )
}

/// The endpoint only contains test identities that cannot be connected. The file path should not be changed on the same host.
fn remote(host: &str, path: &str) -> FileEndpoint {
    FileEndpoint::Remote {
        host_id: HostId::parse(host).expect("fixture host"),
        path: RemotePath::parse(path).expect("fixture path"),
    }
}

/// It automatically calls the production entry point, rather than requiring manual concatenation of the top-level FileWorkspace in the testing phase.
fn open(root: &Entity<RootView>, visual: &mut VisualTestContext, endpoint: FileEndpoint) -> TabId {
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(root.open_file_in_host_workspace(endpoint, None, window, cx));
            root.workspace_controller
                .as_ref()
                .expect("controller")
                .snapshot()
                .active_tab_id
                .clone()
                .expect("active owner")
        })
    })
}

/// Only the activity tags of controllers that have already been submitted are modified. This simulates a user switching between states; no additional recovery mechanisms are triggered.
fn activate_committed_tab(root: &Entity<RootView>, visual: &mut VisualTestContext, tab: &TabId) {
    visual.update(|_window, app| {
        root.update(app, |root, _cx| {
            let controller = root.workspace_controller.as_mut().expect("controller");
            let mut snapshot = controller.snapshot().clone();
            snapshot.active_tab_id = Some(tab.clone());
            controller
                .synchronize_snapshot(snapshot)
                .expect("activate committed tab");
        });
    });
}

/// Only read the authoritative state from the controller, to avoid testing situations where the running copy of the data is mistakenly considered to be already committed.
fn owner_state(root: &RootView, owner: &TabId) -> FileWorkspaceState {
    let tab = root
        .workspace_controller
        .as_ref()
        .expect("controller")
        .snapshot()
        .terminal_tabs
        .iter()
        .find(|tab| tab.id() == owner)
        .expect("owner survives");
    let WorkspaceSessionTab::FileWorkspace { state, .. } = tab else {
        panic!("expected file workspace");
    };
    state.clone()
}

/// The intermediate tags are only switched when the production document button is clicked. The host does not provide tools for creating new directories or locating entries. The tags remain minimal in complexity.
/// @author kongweiguang
#[gpui_kit::test]
fn production_document_tab_click_keeps_the_same_owner(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let first = remote("click-host", "/etc/first.conf");
    let owner = open(&root, visual, first.clone());
    open(&root, visual, remote("click-host", "/srv/second.conf"));
    settle(&runtime, visual);
    let state = root.read_with(visual, |root, _| owner_state(root, &owner));
    let first_id = state
        .items
        .iter()
        .find(|item| item.path() == "/etc/first.conf")
        .expect("first document")
        .id()
        .clone();
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(800.)));
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    // For the locked version of the debugBounds function, a static selector is required. Only the testing process retains this dynamic identifier string.
    let selector = Box::leak(format!("host-file-item-{}", first_id.as_str()).into_boxed_str());
    let bounds = visual
        .debug_bounds(selector)
        .expect("production document button");
    visual.simulate_mouse_move(bounds.center(), None, Default::default());
    visual.simulate_mouse_down(
        bounds.center(),
        gpui_kit::MouseButton::Left,
        Default::default(),
    );
    visual.simulate_mouse_up(
        bounds.center(),
        gpui_kit::MouseButton::Left,
        Default::default(),
    );
    settle(&runtime, visual);
    assert_eq!(
        root.read_with(visual, |root, _| root.workspace_files.file_endpoint(&owner)),
        Some(first)
    );
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    assert!(visual.debug_bounds("host-file-new-directory").is_none());
    assert!(visual.debug_bounds("host-file-locate-file").is_none());
    assert_eq!(
        root.read_with(visual, |root, _| root
            .workspace_controller
            .as_ref()
            .unwrap()
            .snapshot()
            .terminal_tabs
            .len()),
        1
    );
}

/// Right-click on the outer document to reuse the original editor menu. Copy the frozen endpoint path, rather than the host or another active document.
/// @author kongweiguang
#[gpui_kit::test]
fn production_document_menu_copies_the_captured_path(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let owner = open(&root, visual, remote("menu-host", "/etc/first.conf"));
    settle(&runtime, visual);
    let item = root.read_with(visual, |root, _| {
        owner_state(root, &owner)
            .items
            .iter()
            .find(|item| matches!(item, FileWorkspaceItem::Document { .. }))
            .unwrap()
            .id()
            .clone()
    });
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(800.)));
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    let bounds = visual
        .update(|window, _| window.debug_selector_bounds(&format!("host-file-item-{item}")))
        .expect("document button");
    visual.simulate_mouse_move(bounds.center(), None, Default::default());
    visual.simulate_mouse_down(
        bounds.center(),
        gpui_kit::MouseButton::Right,
        Default::default(),
    );
    visual.simulate_mouse_up(
        bounds.center(),
        gpui_kit::MouseButton::Right,
        Default::default(),
    );
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    assert!(visual.debug_bounds("rr-popup-menu").is_some());
    visual.simulate_keystrokes("down enter");
    visual.run_until_parked();
    let clipboard = visual.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some("/etc/first.conf"));
    root.read_with(visual, |root, _| {
        assert_eq!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .terminal_tabs
                .len(),
            1
        )
    });
}

/// By using the cancel button, it is ensured that the read feedback only replaces the toolbar slots, thereby avoiding missing the main text content due to bypassing the click interface.
/// @author kongweiguang
#[gpui_kit::test]
fn reload_feedback_does_not_displace_the_document(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let endpoint = remote("layout-host", "/etc/config.txt");
    open(&root, visual, endpoint.clone());
    settle(&runtime, visual);
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(800.)));
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    let before = visual
        .debug_bounds("file-editor-document")
        .expect("loaded document")
        .origin
        .y;
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let editor = root.file_editor_workspace.clone().unwrap();
            assert!(editor.update(cx, |editor, cx| editor.request_user_reload(
                endpoint.clone(),
                None,
                cx
            )));
            assert!(
                editor
                    .read(cx)
                    .workspace_projection()
                    .tabs
                    .iter()
                    .any(|tab| tab.endpoint == endpoint && tab.loading)
            );
        });
        window.draw(app).clear(app);
        assert_eq!(
            window
                .debug_selector_bounds("file-editor-document")
                .unwrap()
                .origin
                .y,
            before
        );
    });
    let cancel = visual
        .debug_bounds("file-editor-cancel-load")
        .expect("production cancel read button");
    visual.simulate_click(cancel.center(), Default::default());
    root.read_with(visual, |root, cx| {
        assert!(
            root.file_editor_workspace
                .as_ref()
                .expect("editor workspace")
                .read(cx)
                .workspace_projection()
                .tabs
                .iter()
                .any(|tab| tab.endpoint == endpoint && !tab.loading)
        );
    });
    settle(&runtime, visual);
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    assert_eq!(
        visual
            .debug_bounds("file-editor-document")
            .unwrap()
            .origin
            .y,
        before
    );
}

/// The saving of unknown and other resources must be intercepted before releasing the main text; once the gate is lifted, the original target can continue to be closed without leaving any ghost tags behind.
/// @author kongweiguang
#[gpui_kit::test]
fn blocked_internal_close_preserves_buffers_and_recovers_after_the_gate(app: &mut TestAppContext) {
    use kerminal_application::workspace::{
        WorkspaceSessionLoad, WorkspaceSessionRevision, WorkspaceSessionSaveOutcome,
    };

    for unknown_save in [true, false] {
        let (runtime, root, visual) = fixture(app);
        let endpoint = remote("close-gate-host", "/etc/config.txt");
        let owner = open(&root, visual, endpoint.clone());
        settle(&runtime, visual);
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                // The internal closure regression directly constructs a second directory entry, verifying that the directory and documents share the same resources.
                root.update_host_file_state(&owner, |state| {
                    let path = state.items.first().map(|item| item.path().to_owned());
                    let directory = TabId::new();
                    state.items.push(FileWorkspaceItem::Directory {
                        id: directory.clone(),
                        path: path.unwrap_or_default(),
                    });
                    state.active_item_id = Some(directory);
                    Ok(())
                })
                .expect("add another directory item");
                let before = owner_state(root, &owner);
                let document = before
                    .items
                    .iter()
                    .find(|item| matches!(item, FileWorkspaceItem::Document { .. }))
                    .unwrap()
                    .id()
                    .clone();
                let directory = before.active_item_id.clone().unwrap();
                let controller = root.workspace_controller.as_mut().unwrap();
                let request = if unknown_save {
                    let request = controller.begin_save().unwrap().unwrap();
                    controller
                        .finish_save(
                            &request.request_id,
                            WorkspaceSessionSaveOutcome::OutcomeUnknown,
                        )
                        .unwrap();
                    Some(request)
                } else {
                    controller
                        .apply_tab_event(crate::features::workspace_tabs::WorkspaceTabEvent::Close(
                            owner.clone(),
                        ))
                        .unwrap();
                    None
                };
                root.close_host_file_item(&owner, &document, window, cx);
                root.close_host_file_item(&owner, &directory, window, cx);
                assert_eq!(owner_state(root, &owner), before);
                assert!(
                    root.file_editor_workspace
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .workspace_projection()
                        .tabs
                        .iter()
                        .any(|tab| tab.endpoint == endpoint)
                );
                let controller = root.workspace_controller.as_mut().unwrap();
                if let Some(request) = request {
                    controller
                        .resolve_unknown_readback(WorkspaceSessionLoad::Loaded {
                            document: request.candidate_document,
                            revision: WorkspaceSessionRevision::new("confirmed-gate-fixture"),
                        })
                        .unwrap();
                } else {
                    assert!(controller.discard_pending_resource_operation());
                }
                root.close_host_file_item(&owner, &document, window, cx);
                root.close_host_file_item(&owner, &directory, window, cx);
            });
        });
        settle(&runtime, visual);
        root.read_with(visual, |root, cx| {
            let state = owner_state(root, &owner);
            assert_eq!(state.items.len(), 1);
            assert!(matches!(
                state.active_item(),
                Some(FileWorkspaceItem::Directory { .. })
            ));
            assert!(
                !root
                    .file_editor_workspace
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .workspace_projection()
                    .tabs
                    .iter()
                    .any(|tab| tab.endpoint == endpoint)
            );
        });
    }
}

/// Documents that were interrupted during the recovery process may not be registered with the editor. In such cases, it’s still necessary to describe the issue in detail. Services may be unavailable, or endpoints may not be accessible.
/// @author kongweiguang
#[gpui_kit::test]
fn interrupted_unregistered_document_can_close_without_an_editor_tab(app: &mut TestAppContext) {
    for (missing_editor, invalid_source) in [(false, false), (true, false), (false, true)] {
        let (_runtime, root, visual) = fixture(app);
        let endpoint = remote("orphan-host", "/srv/orphan.txt");
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                let (descriptor, transient) =
                    crate::root::workspace_file_navigation::file_navigation_descriptor(
                        &endpoint, None,
                    )
                    .expect("document descriptor");
                let owner = root
                    .open_host_document_descriptor(
                        descriptor,
                        endpoint.clone(),
                        None,
                        transient,
                        cx,
                    )
                    .expect("descriptor committed before restore");
                let document = owner_state(root, &owner).active_item_id.unwrap();
                if invalid_source {
                    root.update_host_file_state(&owner, |state| {
                        let FileWorkspaceItem::Document { source, .. } = state
                            .items
                            .iter_mut()
                            .find(|entry| entry.id() == &document)
                            .expect("document")
                        else {
                            panic!("expected document");
                        };
                        *source = WorkspaceFileSource::Container;
                        Ok(())
                    })
                    .expect("simulate a source that cannot restore against this host");
                    assert!(
                        root.workspace_files
                            .host_document_endpoint(&owner, &document)
                            .is_none()
                    );
                }
                root.workspace_files.set_result(
                    &owner,
                    Err((
                        WorkspaceRestoreFailure::ResourceFailure,
                        "interrupted".into(),
                    )),
                );
                assert!(
                    !root
                        .workspace_files
                        .documents
                        .contains_key(&(owner.clone(), document.clone()))
                );
                if missing_editor {
                    root.file_editor_workspace = None;
                } else {
                    assert!(
                        root.file_editor_workspace
                            .as_ref()
                            .unwrap()
                            .read(cx)
                            .workspace_projection()
                            .tabs
                            .is_empty()
                    );
                }
                root.close_host_file_item(&owner, &document, window, cx);
                let state = owner_state(root, &owner);
                assert_eq!(state.items.len(), 1);
                assert!(matches!(
                    state.active_item(),
                    Some(FileWorkspaceItem::Directory { .. })
                ));
                let WorkspaceSessionTab::FileWorkspace {
                    state: runtime_state,
                    ..
                } = &root.workspace_files.tabs.get(&owner).unwrap().tab
                else {
                    panic!("runtime must remain a file workspace");
                };
                assert_eq!(runtime_state, &state);
                assert!(
                    !root
                        .workspace_files
                        .documents
                        .contains_key(&(owner, document))
                );
            });
        });
    }
}

/// Cross-owner gate dirty drafts cannot be mistakenly interpreted as their own buffers due to incomplete descriptions; both types of controllers only submit closures after the gate is unlocked.
/// @author kongweiguang
#[gpui_kit::test]
fn unregistered_close_preserves_shared_dirty_buffer_and_obeys_gates(app: &mut TestAppContext) {
    use kerminal_application::workspace::{
        WorkspaceSessionLoad, WorkspaceSessionRevision, WorkspaceSessionSaveOutcome,
    };

    for unknown_save in [true, false] {
        let (runtime, root, visual) = fixture(app);
        let endpoint = remote("shared-host", "/srv/shared.txt");
        let original_owner = open(&root, visual, endpoint.clone());
        settle(&runtime, visual);
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                let editor = root.file_editor_workspace.clone().unwrap();
                assert!(editor.update(cx, |editor, cx| editor.focus_active_editor(window, cx)));
            });
            window.draw(app).clear(app);
        });
        visual.simulate_keystrokes("x");
        settle(&runtime, visual);
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                let editor = root.file_editor_workspace.clone().unwrap();
                assert!(
                    editor
                        .read(cx)
                        .workspace_projection()
                        .tabs
                        .iter()
                        .any(|tab| tab.endpoint == endpoint && tab.dirty)
                );
                let original_state = owner_state(root, &original_owner);
                let original_document = original_state
                    .items
                    .iter()
                    .find(|entry| matches!(entry, FileWorkspaceItem::Document { .. }))
                    .unwrap()
                    .id()
                    .clone();
                assert!(
                    root.workspace_files
                        .documents
                        .contains_key(&(original_owner.clone(), original_document))
                );

                // The document from another owner in the snapshot cannot be assembled yet, but the current owner is already referencing the same shared buffer.
                let mut snapshot = root
                    .workspace_controller
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .clone();
                let mut restored = snapshot
                    .terminal_tabs
                    .iter()
                    .find(|tab| tab.id() == &original_owner)
                    .unwrap()
                    .clone();
                let orphan_owner = TabId::new();
                let orphan_document = TabId::new();
                let WorkspaceSessionTab::FileWorkspace { id, state, .. } = &mut restored else {
                    panic!("expected file workspace");
                };
                *id = orphan_owner.clone();
                for entry in &mut state.items {
                    match entry {
                        FileWorkspaceItem::Directory { id, .. } => *id = TabId::new(),
                        FileWorkspaceItem::Document { id, .. } => *id = orphan_document.clone(),
                    }
                }
                state.active_item_id = Some(orphan_document.clone());
                snapshot.terminal_tabs.push(restored.clone());
                root.workspace_controller
                    .as_mut()
                    .unwrap()
                    .synchronize_snapshot(snapshot)
                    .unwrap();
                root.workspace_files.install_host_descriptor(
                    restored,
                    Some(endpoint.clone()),
                    None,
                    false,
                );
                assert!(
                    !root
                        .workspace_files
                        .documents
                        .contains_key(&(orphan_owner.clone(), orphan_document.clone()))
                );
                let before = owner_state(root, &orphan_owner);
                let controller = root.workspace_controller.as_mut().unwrap();
                let request = if unknown_save {
                    let request = controller.begin_save().unwrap().unwrap();
                    controller
                        .finish_save(
                            &request.request_id,
                            WorkspaceSessionSaveOutcome::OutcomeUnknown,
                        )
                        .unwrap();
                    Some(request)
                } else {
                    controller
                        .apply_tab_event(crate::features::workspace_tabs::WorkspaceTabEvent::Close(
                            orphan_owner.clone(),
                        ))
                        .unwrap();
                    None
                };
                root.close_host_file_item(&orphan_owner, &orphan_document, window, cx);
                assert_eq!(owner_state(root, &orphan_owner), before);
                assert!(!editor.read(cx).root_confirmation_active());
                let controller = root.workspace_controller.as_mut().unwrap();
                if let Some(request) = request {
                    controller
                        .resolve_unknown_readback(WorkspaceSessionLoad::Loaded {
                            document: request.candidate_document,
                            revision: WorkspaceSessionRevision::new("confirmed-orphan-fixture"),
                        })
                        .unwrap();
                } else {
                    assert!(controller.discard_pending_resource_operation());
                }
                root.close_host_file_item(&orphan_owner, &orphan_document, window, cx);
                assert!(matches!(
                    owner_state(root, &orphan_owner).active_item(),
                    Some(FileWorkspaceItem::Directory { .. })
                ));
                assert_eq!(owner_state(root, &original_owner), original_state);
                let projection = editor.read(cx).workspace_projection();
                assert!(
                    projection
                        .tabs
                        .iter()
                        .any(|tab| tab.endpoint == endpoint && tab.dirty)
                );
                assert_eq!(projection.active_endpoint.as_ref(), Some(&endpoint));
                assert!(!editor.read(cx).root_confirmation_active());
                assert_eq!(
                    root.workspace_controller
                        .as_ref()
                        .unwrap()
                        .snapshot()
                        .active_tab_id
                        .as_ref(),
                    Some(&original_owner)
                );
                assert_eq!(root.center_panel, CenterPanel::Editor);
            });
        });
    }
}

/// Registered documents cannot use the “orphan fast path”. For real-world dirty manuscripts, explicit authorization from the editor is still required.
/// @author kongweiguang
#[gpui_kit::test]
fn registered_dirty_document_still_requests_close_confirmation(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let endpoint = remote("registered-host", "/srv/dirty.txt");
    let owner = open(&root, visual, endpoint.clone());
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(
                root.file_editor_workspace
                    .clone()
                    .unwrap()
                    .update(cx, |editor, cx| editor.focus_active_editor(window, cx))
            );
        });
        window.draw(app).clear(app);
    });
    visual.simulate_keystrokes("x");
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let before = owner_state(root, &owner);
            let document = before.active_item_id.clone().unwrap();
            assert!(
                root.workspace_files
                    .documents
                    .contains_key(&(owner.clone(), document.clone()))
            );
            root.close_host_file_item(&owner, &document, window, cx);
            let editor = root.file_editor_workspace.as_ref().unwrap().read(cx);
            assert!(editor.root_confirmation_active());
            assert!(
                editor
                    .workspace_projection()
                    .tabs
                    .iter()
                    .any(|tab| tab.endpoint == endpoint && tab.dirty)
            );
            assert_eq!(owner_state(root, &owner), before);
        });
    });
}

/// When the editor has completed the closing process, but the host has not yet received the projection information, it is necessary to clear any remaining descriptions through the controller transaction.
/// @author kongweiguang
#[gpui_kit::test]
fn closed_editor_with_stale_document_registration_can_finish_cleanup(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let endpoint = remote("stale-registration-host", "/srv/config.txt");
    let owner = open(&root, visual, endpoint.clone());
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let document = owner_state(root, &owner).active_item_id.unwrap();
            let key = (owner.clone(), document.clone());
            let editor = root.file_editor_workspace.clone().unwrap();
            assert!(root.workspace_files.documents.contains_key(&key));
            editor.update(cx, |editor, cx| editor.request_close(endpoint.clone(), cx));
            assert!(
                !editor
                    .read(cx)
                    .workspace_projection()
                    .tabs
                    .iter()
                    .any(|tab| tab.endpoint == endpoint)
            );
            assert!(root.workspace_files.documents.contains_key(&key));
            root.close_host_file_item(&owner, &document, window, cx);
            assert!(matches!(
                owner_state(root, &owner).active_item(),
                Some(FileWorkspaceItem::Directory { .. })
            ));
            assert!(!root.workspace_files.documents.contains_key(&key));
        });
    });
}

/// When the registered identity does not match the described authority, it is necessary to keep all shared buffers open. After the inconsistency is resolved, requests will continue to be processed according to the normal authorization process.
/// @author kongweiguang
#[gpui_kit::test]
fn inconsistent_registered_document_is_retained_until_identity_recovers(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let endpoint = remote("identity-host", "/srv/config.txt");
    let owner = open(&root, visual, endpoint.clone());
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let before = owner_state(root, &owner);
            let document = before.active_item_id.clone().unwrap();
            let runtime = root.workspace_files.tabs.get_mut(&owner).unwrap();
            let WorkspaceSessionTab::FileWorkspace { state, .. } = &mut runtime.tab else {
                panic!("expected file workspace");
            };
            let FileWorkspaceItem::Document { path, .. } = state
                .items
                .iter_mut()
                .find(|entry| entry.id() == &document)
                .unwrap()
            else {
                panic!("expected document");
            };
            *path = "/srv/other.txt".into();
            root.close_host_file_item(&owner, &document, window, cx);
            assert_eq!(owner_state(root, &owner), before);
            assert!(
                root.workspace_files
                    .documents
                    .contains_key(&(owner.clone(), document.clone()))
            );
            assert!(
                root.file_editor_workspace
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .workspace_projection()
                    .tabs
                    .iter()
                    .any(|tab| tab.endpoint == endpoint)
            );
            let authoritative = root
                .workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == &owner)
                .unwrap()
                .clone();
            root.workspace_files
                .install_host_descriptor(authoritative.clone(), None, None, false);
            let runtime = root.workspace_files.tabs.get_mut(&owner).unwrap();
            let WorkspaceSessionTab::FileWorkspace { target, .. } = &mut runtime.tab else {
                panic!("expected file workspace");
            };
            *target = WorkspaceTargetRef::Ssh {
                host_id: HostId::parse("other-identity-host").unwrap(),
            };
            // The runtime anchor remains the old endpoint. It is not possible to compare only the path and cache endpoint while ignoring the authoritative host identity.
            assert_eq!(
                root.workspace_files
                    .host_document_endpoint(&owner, &document),
                Some(endpoint.clone())
            );
            root.close_host_file_item(&owner, &document, window, cx);
            assert_eq!(owner_state(root, &owner), before);
            assert!(
                root.file_editor_workspace
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .workspace_projection()
                    .tabs
                    .iter()
                    .any(|tab| tab.endpoint == endpoint)
            );
            root.workspace_files
                .install_host_descriptor(authoritative, None, None, false);
            root.close_host_file_item(&owner, &document, window, cx);
        });
    });
    settle(&runtime, visual);
    root.read_with(visual, |root, cx| {
        assert!(matches!(
            owner_state(root, &owner).active_item(),
            Some(FileWorkspaceItem::Directory { .. })
        ));
        assert!(
            !root
                .file_editor_workspace
                .as_ref()
                .unwrap()
                .read(cx)
                .workspace_projection()
                .tabs
                .iter()
                .any(|tab| tab.endpoint == endpoint)
        );
    });
}

/// After the final directory closure fails, the original selector still holds the lock. It will take some time for the selector to be freed before the upload can be resumed.
/// @author kongweiguang
#[gpui_kit::test]
fn last_directory_rejection_preserves_upload_preparation(app: &mut TestAppContext) {
    use crate::features::files::{FileTargetNameLookup, action_test_support as support};

    let (runtime, root, visual) = fixture(app);
    let (files_runtime, files, transfers, executor, _) = support::services();
    let endpoint = remote("preparing-host", "/srv");
    let owner = TabId::new();
    let directory = TabId::new();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let snapshot = WorkspaceSessionSnapshot {
                pinned_containers: Vec::new(),
                active_tab_id: Some(owner.clone()),
                focused_pane_id: None,
                selected_machine_id: Some("preparing-host".into()),
                terminal_tabs: vec![WorkspaceSessionTab::FileWorkspace {
                    id: owner.clone(),
                    tab_group_id: None,
                    title: "Preparing host".into(),
                    machine_id: "preparing-host".into(),
                    target: WorkspaceTargetRef::Ssh {
                        host_id: HostId::parse("preparing-host").unwrap(),
                    },
                    state: FileWorkspaceState {
                        items: vec![FileWorkspaceItem::Directory {
                            id: directory.clone(),
                            path: "/srv".into(),
                        }],
                        active_item_id: Some(directory.clone()),
                        source_tab_ids: Vec::new(),
                    },
                }],
                terminal_panes: Vec::new(),
                tab_groups: Default::default(),
            };
            let mut controller = WorkspaceController::from_missing().unwrap();
            controller.synchronize_snapshot(snapshot).unwrap();
            root.workspace_files = WorkspaceFileRuntime::from_snapshot(controller.snapshot());
            root.workspace_controller = Some(controller);
            root.workspace_files
                .set_result(&owner, Ok(Some(endpoint.clone())));
            root.workspace_load_pending = false;
            let pane = cx.new(|_| {
                FilesPane::new(
                    files,
                    transfers,
                    executor,
                    FileTargetNameLookup::default(),
                    endpoint.clone(),
                )
            });
            pane.update(cx, |pane, cx| {
                pane.configure_file_workspace(
                    endpoint.clone(),
                    None,
                    vec![TransferOrigin::WorkspaceFile(owner.clone())],
                    cx,
                )
                .unwrap();
                support::seed_compact_listing(pane, endpoint.clone(), Vec::new());
            });
            let subscriptions = RootView::subscribe_files_pane_events(&pane, window, cx);
            root.workspace_files
                .directories
                .insert((owner.clone(), directory.clone()), (pane, subscriptions));
            root.activate_host_file_workspace(&owner, window, cx);
        });
    });
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(800.)));
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    let upload = visual
        .debug_bounds("rr-files-upload-menu")
        .expect("directory upload menu");
    visual.simulate_click(upload.center(), Default::default());
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    assert!(visual.debug_bounds("rr-popup-menu").is_some());
    visual.simulate_keystrokes("down enter");
    assert!(
        visual.did_prompt_for_paths(),
        "upload must be waiting for the real picker"
    );
    settle(&files_runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let before = owner_state(root, &owner);
            assert!(
                !root
                    .workspace_files
                    .directories
                    .get(&(owner.clone(), directory.clone()))
                    .unwrap()
                    .0
                    .read(cx)
                    .file_workspace_directory_close_blocked()
            );
            root.close_host_file_item(&owner, &directory, window, cx);
            assert_eq!(owner_state(root, &owner), before);
            assert!(
                root.workspace_files
                    .directories
                    .contains_key(&(owner.clone(), directory.clone()))
            );
            // Even if the cancellation occurs after the event has already closed, it still points to a directory entity. Therefore, it is not possible to cancel the preparation before confirming that the item no longer exists.
            let stale = TabId::new();
            let pane = root
                .workspace_files
                .directories
                .remove(&(owner.clone(), directory.clone()))
                .unwrap();
            root.workspace_files
                .directories
                .insert((owner.clone(), stale.clone()), pane);
            root.close_host_file_item(&owner, &stale, window, cx);
            assert_eq!(owner_state(root, &owner), before);
            let pane = root
                .workspace_files
                .directories
                .remove(&(owner.clone(), stale))
                .expect("stale close must retain the directory entity");
            root.workspace_files
                .directories
                .insert((owner.clone(), directory.clone()), pane);
        });
    });
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    // If the preparation is canceled incorrectly, another selector will be opened during the second upload. The original selector will still remain after receiving the confirmation message.
    let upload = visual.debug_bounds("rr-files-upload-menu").unwrap();
    visual.simulate_click(upload.center(), Default::default());
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    if visual.debug_bounds("rr-popup-menu").is_some() {
        visual.simulate_keystrokes("down enter");
    }
    visual.simulate_path_prompt_response(|_| None);
    assert!(
        !visual.did_prompt_for_paths(),
        "failed close must not release the original submission"
    );
    settle(&files_runtime, visual);
    settle(&runtime, visual);
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    let upload = visual.debug_bounds("rr-files-upload-menu").unwrap();
    visual.simulate_click(upload.center(), Default::default());
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    assert!(
        visual.debug_bounds("rr-popup-menu").is_some(),
        "the picker receipt must permit a retry"
    );
    visual.simulate_keystrokes("down enter");
    assert!(visual.did_prompt_for_paths());
    let replacement = TabId::new();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.update_host_file_state(&owner, |state| {
                state.items.push(FileWorkspaceItem::Directory {
                    id: replacement.clone(),
                    path: "/srv".into(),
                });
                Ok(())
            })
            .unwrap();
            root.close_host_file_item(&owner, &directory, window, cx);
            let state = owner_state(root, &owner);
            assert_eq!(state.items.len(), 1);
            assert_eq!(state.active_item_id.as_ref(), Some(&replacement));
            assert!(
                !root
                    .workspace_files
                    .directories
                    .contains_key(&(owner.clone(), directory.clone()))
            );
        });
    });
    visual.simulate_path_prompt_response(|_| None);
    settle(&files_runtime, visual);
    root.read_with(visual, |root, _| {
        assert_eq!(
            owner_state(root, &owner).active_item_id.as_ref(),
            Some(&replacement)
        );
        assert!(
            !root
                .workspace_files
                .directories
                .contains_key(&(owner.clone(), directory.clone()))
        );
    });
}

/// When opening files across directories, the process still occurs on the same host. The root directory is retained, and no fake terminal pane is created.
#[gpui_kit::test]
fn ordinary_files_across_paths_share_one_top_level_owner(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let first = open(&root, visual, remote("host-a", "/srv/a.txt"));
    let second = open(&root, visual, remote("host-a", "/opt/b.txt"));
    assert_eq!(first, second);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        let snapshot = root
            .workspace_controller
            .as_ref()
            .expect("controller")
            .snapshot();
        assert_eq!(snapshot.terminal_tabs.len(), 1);
        assert!(snapshot.terminal_panes.is_empty());
        let state = owner_state(root, &first);
        assert_eq!(state.items.len(), 3);
        assert_eq!(state.active_path(), Some("/opt/b.txt"));
        assert!(
            matches!(&state.items[0], FileWorkspaceItem::Directory { path, .. } if path == "/srv")
        );
    });
}

/// Documents that have not been assembled or whose restoration failed will also be included in the deduplication process. In this case, it is not possible to add any additional aliases or secondary host pages to these documents.
#[gpui_kit::test]
fn repeated_pending_or_failed_file_retains_internal_identity(app: &mut TestAppContext) {
    let (_runtime, root, visual) = fixture(app);
    let endpoint = remote("host-a", "/srv/a.txt");
    for failed in [false, true] {
        visual.update(|_, app| {
            root.update(app, |root, cx| {
                let (descriptor, transient) =
                    crate::root::workspace_file_navigation::file_navigation_descriptor(
                        &endpoint, None,
                    )
                    .expect("descriptor");
                let owner = root
                    .open_host_document_descriptor(
                        descriptor,
                        endpoint.clone(),
                        None,
                        transient,
                        cx,
                    )
                    .expect("first descriptor");
                let before = owner_state(root, &owner);
                if failed {
                    root.workspace_files.set_result(
                        &owner,
                        Err((
                            WorkspaceRestoreFailure::ResourceFailure,
                            "read failed".into(),
                        )),
                    );
                }
                let (descriptor, transient) =
                    crate::root::workspace_file_navigation::file_navigation_descriptor(
                        &endpoint, None,
                    )
                    .expect("second descriptor");
                let repeated = root
                    .open_host_document_descriptor(
                        descriptor,
                        endpoint.clone(),
                        None,
                        transient,
                        cx,
                    )
                    .expect("repeat descriptor");
                assert_eq!(repeated, owner);
                assert_eq!(owner_state(root, &owner), before);
                assert_eq!(
                    root.workspace_controller
                        .as_ref()
                        .expect("controller")
                        .snapshot()
                        .terminal_tabs
                        .len(),
                    1
                );
                assert_eq!(
                    root.workspace_files.tab_for_endpoint(&endpoint),
                    Some(owner)
                );
            })
        });
    }
}

/// The local machine, different HostIds, container IDs, and runtime are all boundaries of file system identities. Paths with the same name cannot conflict with each other.
#[gpui_kit::test]
fn local_hosts_and_container_filesystems_remain_isolated(app: &mut TestAppContext) {
    let (_runtime, root, visual) = fixture(app);
    let mut endpoints = vec![
        FileEndpoint::Local {
            path: std::env::temp_dir().join("kerminal-memory-file.txt"),
        },
        remote("host-a", "/srv/a.txt"),
        remote("host-b", "/srv/a.txt"),
    ];
    for (runtime, container_id) in [
        (ContainerRuntime::Docker, "container-a"),
        (ContainerRuntime::Docker, "container-b"),
        (ContainerRuntime::Podman, "container-a"),
    ] {
        endpoints.push(FileEndpoint::Container {
            host_id: Some(HostId::parse("host-a").expect("host")),
            runtime,
            container_id: container_id.into(),
            path: RemotePath::parse_container("/srv/a.txt").expect("container path"),
        });
    }
    endpoints.push(FileEndpoint::Container {
        host_id: None,
        runtime: ContainerRuntime::Docker,
        container_id: "local-container".into(),
        path: RemotePath::parse_container("/srv/a.txt").expect("local container path"),
    });
    let ids = endpoints
        .iter()
        .cloned()
        .map(|endpoint| open(&root, visual, endpoint))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids.len(), endpoints.len());
    root.read_with(visual, |root, _| {
        assert_eq!(
            root.workspace_controller
                .as_ref()
                .expect("controller")
                .snapshot()
                .terminal_tabs
                .len(),
            endpoints.len()
        );
        for endpoint in endpoints {
            assert!(
                ids.contains(
                    &root
                        .workspace_files
                        .host_workspace_for_endpoint(&endpoint)
                        .expect("exact filesystem owner")
                )
            );
        }
        let target = root
            .context_workspace_projection()
            .active_target
            .expect("active local container");
        assert_eq!(
            target.kind,
            crate::features::context::ContextConnectionKind::Container
        );
        assert_eq!(target.container_id.as_deref(), Some("local-container"));
        assert!(target.host_id.is_none());
        let active = root
            .workspace_controller
            .as_ref()
            .unwrap()
            .snapshot()
            .active_tab_id
            .as_ref()
            .unwrap();
        assert!(
            root.workspace_files.transient_tab_ids().contains(active),
            "本机容器不能按本机文件恢复"
        );
    });
}

/// The internal switching does not affect the host. After receiving the clean document and truly turning off the projection, it returns to the reserved directory.
#[gpui_kit::test]
fn closing_last_document_returns_to_directory_without_closing_owner(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let owner = open(&root, visual, remote("host-a", "/srv/a.txt"));
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let state = owner_state(root, &owner);
            let directory = state
                .items
                .iter()
                .find(|item| matches!(item, FileWorkspaceItem::Directory { .. }))
                .expect("directory")
                .id()
                .clone();
            let document = state
                .items
                .iter()
                .find(|item| matches!(item, FileWorkspaceItem::Document { .. }))
                .expect("document")
                .id()
                .clone();
            root.activate_host_file_item(&owner, &directory, window, cx);
            assert_eq!(owner_state(root, &owner).active_item_id, Some(directory));
            assert!(root.workspace_files.host_active_document(&owner).is_none());
            root.activate_host_file_item(&owner, &document, window, cx);
            assert!(root.workspace_files.host_active_document(&owner).is_some());
            root.close_host_file_item(&owner, &document, window, cx);
        })
    });
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        let state = owner_state(root, &owner);
        assert_eq!(state.items.len(), 1);
        assert!(matches!(
            state.active_item(),
            Some(FileWorkspaceItem::Directory { .. })
        ));
        assert_eq!(
            root.workspace_controller
                .as_ref()
                .expect("controller")
                .snapshot()
                .active_tab_id
                .as_ref(),
            Some(&owner)
        );
        assert!(root.workspace_files.host_active_document(&owner).is_none());
        assert_eq!(root.center_panel, CenterPanel::Editor);
    });
}

/// The hidden internal documents still cause the host to display them as "dirty". When switching to the directory, the unsaved text cannot be hidden in a clean state.
#[gpui_kit::test]
fn inactive_dirty_document_marks_the_owner_title(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let owner = open(&root, visual, remote("host-a", "/srv/a.txt"));
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let editor = root.file_editor_workspace.clone().expect("editor");
            assert!(editor.update(cx, |workspace, cx| {
                workspace.focus_active_editor(window, cx)
            }));
        });
        window.draw(app).clear(app);
    });
    visual.simulate_keystrokes("x");
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(
                root.file_editor_workspace
                    .as_ref()
                    .expect("editor")
                    .read(cx)
                    .has_unsaved_changes()
            );
            let directory = owner_state(root, &owner)
                .items
                .iter()
                .find(|item| matches!(item, FileWorkspaceItem::Directory { .. }))
                .expect("directory")
                .id()
                .clone();
            root.activate_host_file_item(&owner, &directory, window, cx);
            let editor_projection = root
                .file_editor_workspace
                .as_ref()
                .expect("editor")
                .read(cx)
                .workspace_projection();
            assert!(
                editor_projection.active_endpoint.is_none(),
                "目录页面不能让保存动作命中隐藏文档"
            );
            assert!(
                editor_projection.tabs.iter().any(|tab| tab.dirty),
                "撤销活动引用不能丢弃脏缓冲"
            );
            let controller = root.workspace_controller.as_ref().expect("controller");
            let persisted_title = controller.snapshot().terminal_tabs[0].title().to_owned();
            let mut tabs = controller.tab_projections();
            root.project_file_dirty_titles(&mut tabs, cx);
            assert_eq!(tabs.len(), 1);
            assert_eq!(tabs[0].title.as_ref(), format!("{persisted_title} •"));
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("controller")
                    .snapshot()
                    .terminal_tabs[0]
                    .title(),
                persisted_title
            );
        })
    });
}

/// After it is disabled, any old recovery results, editor projections, and internal navigation requests cannot be restored for the removed owners.
#[gpui_kit::test]
fn late_results_after_owner_removal_cannot_recreate_navigation(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let endpoint = remote("host-a", "/srv/a.txt");
    let owner = open(&root, visual, endpoint.clone());
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let projection = root
                .file_editor_workspace
                .as_ref()
                .expect("editor")
                .read(cx)
                .workspace_projection();
            let snapshot = WorkspaceSessionSnapshot {
                pinned_containers: Vec::new(),
                active_tab_id: None,
                focused_pane_id: None,
                selected_machine_id: None,
                terminal_tabs: Vec::new(),
                terminal_panes: Vec::new(),
                tab_groups: Default::default(),
            };
            root.workspace_controller
                .as_mut()
                .expect("controller")
                .synchronize_snapshot(snapshot)
                .expect("remove committed owner");
            root.remove_workspace_file_tab_after_close(&owner);
            root.workspace_files
                .set_result(&owner, Ok(Some(endpoint.clone())));
            root.sync_host_editor_projection(&projection, window, cx);
            assert!(root.update_host_file_state(&owner, |_| Ok(())).is_err());
            assert!(
                root.workspace_controller
                    .as_ref()
                    .expect("controller")
                    .snapshot()
                    .terminal_tabs
                    .is_empty()
            );
            assert!(
                root.workspace_files
                    .host_workspace_for_endpoint(&endpoint)
                    .is_none()
            );
            assert!(
                root.workspace_files
                    .host_document_endpoints(&owner)
                    .is_empty()
            );
        })
    });
}

/// The file workspace places the file context lines (host description and storage) above the
/// document tabs. Directories do not enter the tab area; when switching to a directory, the tab
/// area remains stationary on the same line, without any movement up or down.
#[gpui_kit::test]
fn host_file_workspace_lists_editor_toolbar_above_document_tabs(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let owner = open(&root, visual, remote("layout-host", "/etc/first.conf"));
    settle(&runtime, visual);
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(800.)));
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    let state = root.read_with(visual, |root, _| owner_state(root, &owner));
    let directory = state
        .items
        .iter()
        .find_map(|item| match item {
            FileWorkspaceItem::Directory { id, .. } => Some(id.clone()),
            FileWorkspaceItem::Document { .. } => None,
        })
        .expect("parent directory item");
    let document = state
        .items
        .iter()
        .find_map(|item| match item {
            FileWorkspaceItem::Document { id, .. } => Some(id.clone()),
            FileWorkspaceItem::Directory { .. } => None,
        })
        .expect("document item");
    let strip = visual
        .debug_bounds("host-file-tab-strip")
        .expect("document tab strip");
    let save = visual
        .debug_bounds("rr-file-editor-save")
        .expect("editor save button");
    assert!(
        save.origin.y < strip.origin.y,
        "the host description and save row stay above the document tab strip"
    );
    let document_selector: &'static str =
        Box::leak(format!("host-file-item-{}", document.as_str()).into_boxed_str());
    assert!(
        visual.debug_bounds(document_selector).is_some(),
        "opened document stays visible in the tab strip"
    );
    let directory_selector: &'static str =
        Box::leak(format!("host-file-item-{}", directory.as_str()).into_boxed_str());
    assert!(
        visual.debug_bounds(directory_selector).is_none(),
        "SFTP directory must not appear as a tab inside the file workspace"
    );
    // When the directory is active, the document tag remains intact. The context line is replaced
    // with the host name and directory description. The position must be consistent with the
    // document state; otherwise, the tag will jump up and down when the user switches between the
    // directory and the document.
    let strip_top = strip.origin.y;
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.activate_host_file_item(&owner, &directory, window, cx);
        });
    });
    settle(&runtime, visual);
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    let directory_strip = visual
        .debug_bounds("host-file-tab-strip")
        .expect("tab strip remains visible with a directory active");
    let directory_context = visual
        .debug_bounds("host-file-directory-context")
        .expect("directory context row");
    assert_eq!(
        directory_strip.origin.y, strip_top,
        "switching to a directory keeps the document tab strip on the same row"
    );
    assert!(
        directory_context.origin.y < directory_strip.origin.y,
        "the directory context row stays above the document tab strip"
    );
    assert!(visual.debug_bounds("host-file-new-directory").is_none());
    assert!(visual.debug_bounds("host-file-locate-file").is_none());
}

/// When the top activity tab is the file workspace, the remaining file panel selection cannot switch back to the dual-end SFTP workbench.
#[gpui_kit::test]
fn stale_files_panel_selection_cannot_replace_the_active_file_workspace(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture(app);
    let _owner = open(&root, visual, remote("stale-panel-host", "/etc/first.conf"));
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.center_panel = CenterPanel::Files;
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
    assert!(
        visual.debug_bounds("host-file-tab-strip").is_some(),
        "the active file workspace must keep its own view"
    );
    assert!(
        visual.debug_bounds("rr-files-browser-1").is_none(),
        "the shared SFTP workbench must not replace the active file workspace"
    );
    assert!(
        visual.debug_bounds("rr-file-editor-tab-0").is_none(),
        "the host must not draw a second editor tab strip below its toolbar"
    );
}

/// File workspace directory gate: SFTP/SSH. Snapshots must be secured; if snapshots are missing and
/// SSH is disabled, the protocol cannot be confirmed, and it should be rejected. The container
/// directory also requires SSH to work with the containers unit. The local directory does not
/// require a gate.
///
/// @author kongweiguang
#[test]
fn host_file_workspace_restore_gate_rejects_disabled_or_unconfirmed_protocols() {
    use super::restore::{FileWorkspaceTargetGate, file_workspace_target_gate};

    let host_id = HostId::parse("host-a").expect("fixture host");
    let ssh_target = WorkspaceTargetRef::Ssh {
        host_id: host_id.clone(),
    };
    let local_target = WorkspaceTargetRef::Local { profile_id: None };
    let container_target = WorkspaceTargetRef::DockerContainer {
        host_id,
        container_id: "container-a".to_owned(),
        runtime: kerminal_application::workspace::WorkspaceContainerRuntime::Docker,
        container_name: None,
        user: None,
        workdir: None,
    };

    assert_eq!(
        file_workspace_target_gate(&ssh_target, Some(RemoteProtocol::Ssh), |_| false, false),
        FileWorkspaceTargetGate::ProtocolDisabled(RemoteProtocol::Sftp)
    );
    assert_eq!(
        file_workspace_target_gate(
            &ssh_target,
            Some(RemoteProtocol::Ssh),
            |protocol| protocol != RemoteProtocol::Ssh,
            false,
        ),
        FileWorkspaceTargetGate::ProtocolDisabled(RemoteProtocol::Ssh)
    );
    // When the snapshot is clearly defined as a pure SFTP host, it will be determined based on SFTP alone. Disabling SSH units does not affect this target.
    assert_eq!(
        file_workspace_target_gate(
            &ssh_target,
            Some(RemoteProtocol::Sftp),
            |protocol| protocol != RemoteProtocol::Ssh,
            false,
        ),
        FileWorkspaceTargetGate::Allowed
    );
    // If the snapshot is missing but SSH is still enabled, it will still be allowed based on SFTP alone. If SSH is disabled, the protocol cannot be confirmed.
    assert_eq!(
        file_workspace_target_gate(&ssh_target, None, |_| true, false),
        FileWorkspaceTargetGate::Allowed
    );
    assert_eq!(
        file_workspace_target_gate(
            &ssh_target,
            None,
            |protocol| protocol != RemoteProtocol::Ssh,
            false,
        ),
        FileWorkspaceTargetGate::ProtocolUnconfirmed
    );
    assert_eq!(
        file_workspace_target_gate(&local_target, Some(RemoteProtocol::Ssh), |_| false, false),
        FileWorkspaceTargetGate::Allowed
    );

    assert_eq!(
        file_workspace_target_gate(&container_target, None, |_| false, true),
        FileWorkspaceTargetGate::ProtocolDisabled(RemoteProtocol::Ssh)
    );
    assert_eq!(
        file_workspace_target_gate(&container_target, None, |_| true, false),
        FileWorkspaceTargetGate::ContainersDisabled
    );
    assert_eq!(
        file_workspace_target_gate(&container_target, None, |_| true, true),
        FileWorkspaceTargetGate::Allowed
    );

    let (failure, error) = FileWorkspaceTargetGate::ProtocolUnconfirmed
        .rejection()
        .expect("unconfirmed protocol is rejected");
    assert_eq!(
        failure,
        WorkspaceRestoreFailure::UnavailableTarget(WorkspaceTargetUnavailableReason::UnknownKind)
    );
    assert!(error.public_message().contains("主机目录尚未同步"));
    assert!(
        FileWorkspaceTargetGate::ProtocolUnconfirmed
            .rejection()
            .expect("rejection")
            .1
            .public_message()
            .contains("已保留材料")
    );
    let containers = FileWorkspaceTargetGate::ContainersDisabled
        .rejection()
        .expect("disabled containers are rejected");
    assert!(containers.1.public_message().contains("原标签和状态仍保留"));
}

/// When the snapshot is missing, the authoritative conclusion of `load_host` must distinguish
/// between pure SFTP/external, persistent SSH, and read failure. If SFTP is disabled, it will still
/// result in a final denial, and the failure conclusion will never allow remote I/O to proceed.
///
/// @author kongweiguang
#[test]
fn host_file_workspace_confirmation_gate_preserves_protocol_dependencies() {
    use super::restore::{
        FileWorkspaceTargetGate, HostProtocolLookup, file_workspace_confirmed_target_gate,
    };

    let host_id = HostId::parse("host-a").expect("fixture host");
    let ssh_target = WorkspaceTargetRef::Ssh {
        host_id: host_id.clone(),
    };
    let local_target = WorkspaceTargetRef::Local { profile_id: None };
    let container_target = WorkspaceTargetRef::DockerContainer {
        host_id,
        container_id: "container-a".to_owned(),
        runtime: kerminal_application::workspace::WorkspaceContainerRuntime::Docker,
        container_name: None,
        user: None,
        workdir: None,
    };
    let ssh_disabled = |protocol| protocol != RemoteProtocol::Ssh;

    // Snapshot is missing. SFTP is enabled. The authoritative conclusion is that the persistent host is not valid: The external/temporary target should be allowed.
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &ssh_target,
            HostProtocolLookup::Unpersisted,
            ssh_disabled,
            false,
        ),
        Some(FileWorkspaceTargetGate::Allowed)
    );
    // A persistent SSH host remains disabled even when SSH is disabled. It cannot be re-enabled by simply confirming the path again.
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &ssh_target,
            HostProtocolLookup::Persisted(RemoteProtocol::Ssh),
            ssh_disabled,
            false,
        ),
        Some(FileWorkspaceTargetGate::ProtocolDisabled(
            RemoteProtocol::Ssh
        ))
    );
    // For persistent pure SFTP hosts, only SFTP is required. Disabling SSH components does not affect the ability to restore the system.
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &ssh_target,
            HostProtocolLookup::Persisted(RemoteProtocol::Sftp),
            ssh_disabled,
            false,
        ),
        Some(FileWorkspaceTargetGate::Allowed)
    );
    // When SFTP is disabled, no action can be taken to allow access, regardless of the confirmation result.
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &ssh_target,
            HostProtocolLookup::Unpersisted,
            |_| false,
            true,
        ),
        Some(FileWorkspaceTargetGate::ProtocolDisabled(
            RemoteProtocol::Sftp
        ))
    );
    // There is no authoritative conclusion regarding the failure to read the data. Therefore, this instance must remain prohibited from being allowed access. It cannot be downgraded to a “non-persistent host” status.
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &ssh_target,
            HostProtocolLookup::Failed,
            |_| true,
            true,
        ),
        None
    );
    // Non-SSH targets are not affected by this change in the validation path semantics.
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &local_target,
            HostProtocolLookup::Unpersisted,
            |_| false,
            false,
        ),
        Some(FileWorkspaceTargetGate::Allowed)
    );
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &container_target,
            HostProtocolLookup::Persisted(RemoteProtocol::Sftp),
            |_| true,
            false,
        ),
        Some(FileWorkspaceTargetGate::ContainersDisabled)
    );
    assert_eq!(
        file_workspace_confirmed_target_gate(
            &container_target,
            HostProtocolLookup::Unpersisted,
            ssh_disabled,
            true,
        ),
        Some(FileWorkspaceTargetGate::ProtocolDisabled(
            RemoteProtocol::Ssh
        ))
    );
}

/// When the snapshot is missing and SSH is disabled, it should be allowed if the authoritative read
/// confirms that the target is not permanently configured (external/temporary lease). Subsequent
/// directory activations must re-read and complete the process; no false rejection or reuse of old
/// conclusions should occur due to the same snapshot being missing.
///
/// @author kongweiguang
#[gpui_kit::test]
fn unpersisted_target_restores_after_authoritative_confirmation(app: &mut TestAppContext) {
    let mut directory_runtime = None;
    let mut control = None;
    let (runtime, root, visual) = fixture_with(app, |mut services| {
        let (hosts, host_control) = observed_host_service(
            FixtureHostLookup::Absent,
            &["kerminal.ssh"],
            Some(Arc::new(Notify::new())),
        );
        control = Some(host_control);
        services.hosts = Some(hosts);
        // The directory assembly also requires files and transmission ports; the memory port used for testing is set to reject real I/O, only for verifying the gate’s permission to allow access.
        let (directory_rt, files, transfers, _, _) =
            crate::features::files::action_test_support::services();
        directory_runtime = Some(directory_rt);
        services.files = Some(files);
        services.transfers = Some(transfers);
        services
    });
    let control = control.expect("host read control");
    let _directory_runtime = directory_runtime.expect("directory service runtime");
    let endpoint = remote("unsynced-host", "/etc/config.txt");
    let owner = open(&root, visual, endpoint);
    settle(&runtime, visual);

    // Authoritative reading is currently suspended by default. To resume, it is necessary to enter the “Pending” state, and at least one real load_host operation must have been performed.
    assert!(
        control.loads() >= 1,
        "restore must issue an authoritative host read"
    );
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_files.restore_state(&owner),
            Some(WorkspaceFileRestoreState::Pending)
        ));
        assert!(root.workspace_files.directories.is_empty());
        assert!(root.workspace_files.documents.is_empty());
    });

    control.release();
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_files.restore_state(&owner),
            Some(WorkspaceFileRestoreState::Ready)
        ));
        assert!(
            !root.workspace_files.documents.is_empty(),
            "confirmed target must restore its document"
        );
    });
    let loads_after_restore = control.loads();

    // The activation of directories after reaching the “Ready” state occurs even when the navigation data is not yet synchronized. It is necessary to read the data again, rather than simply reusing the previously obtained results.
    let directory = root.read_with(visual, |root, _| {
        owner_state(root, &owner)
            .items
            .iter()
            .find(|item| matches!(item, FileWorkspaceItem::Directory { .. }))
            .expect("directory item")
            .id()
            .clone()
    });
    control.set_blocked(true);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.activate_host_file_item(&owner, &directory, window, cx);
            root.activate_host_file_workspace(&owner, window, cx);
        });
    });
    settle(&runtime, visual);
    assert!(
        control.loads() > loads_after_restore,
        "directory activation must re-read the host configuration"
    );
    root.read_with(visual, |root, _| {
        assert!(
            root.workspace_files.directories.is_empty(),
            "directory pane must wait for the fresh authoritative conclusion"
        );
        assert!(matches!(
            root.workspace_files.restore_state(&owner),
            Some(WorkspaceFileRestoreState::Ready)
        ));
    });

    control.release();
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            root.workspace_files
                .directories
                .contains_key(&(owner.clone(), directory)),
            "activation must keep the confirmed target usable: {:?}",
            root.status
        );
    });
}

/// After the recovery is completed, the activation of the directory requires re-evaluation. The approval decisions made during the recovery phase cannot be reused.
///
/// After the recovery is completed, switch the fixture’s outcome to “read failure”. If the old
/// conclusion is reused, the directory will be created directly. In a correct implementation, the
/// system would read the data again, keep it in a “ready” state, and only indicate a failure in the
/// directory, without attempting any remote access.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_activation_reconfirms_instead_of_reusing_restore_conclusion(app: &mut TestAppContext) {
    let mut directory_runtime = None;
    let mut control = None;
    let (runtime, root, visual) = fixture_with(app, |mut services| {
        let (hosts, host_control) =
            observed_host_service(FixtureHostLookup::Absent, &["kerminal.ssh"], None);
        control = Some(host_control);
        services.hosts = Some(hosts);
        // Directory assembly requires actual files and transfer ports; memory prevents any remote I/O operations.
        let (directory_rt, files, transfers, _, _) =
            crate::features::files::action_test_support::services();
        directory_runtime = Some(directory_rt);
        services.files = Some(files);
        services.transfers = Some(transfers);
        services
    });
    let control = control.expect("host read control");
    let _directory_runtime = directory_runtime.expect("directory service runtime");
    let owner = open(&root, visual, remote("reconfirm-host", "/etc/config.txt"));
    settle(&runtime, visual);
    let directory = root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_files.restore_state(&owner),
            Some(WorkspaceFileRestoreState::Ready)
        ));
        assert!(
            root.workspace_files.directories.is_empty(),
            "restoring documents must not create a directory pane"
        );
        owner_state(root, &owner)
            .items
            .iter()
            .find(|item| matches!(item, FileWorkspaceItem::Directory { .. }))
            .expect("directory item")
            .id()
            .clone()
    });

    control.set_lookup(FixtureHostLookup::Failed);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.activate_host_file_item(&owner, &directory, window, cx);
            root.activate_host_file_workspace(&owner, window, cx);
        });
    });
    settle(&runtime, visual);

    root.read_with(visual, |root, _| {
        assert!(
            !root
                .workspace_files
                .directories
                .contains_key(&(owner.clone(), directory)),
            "directory activation must re-confirm instead of reusing the restore conclusion"
        );
        assert!(
            matches!(
                root.workspace_files.restore_state(&owner),
                Some(WorkspaceFileRestoreState::Ready)
            ),
            "directory confirmation failure must keep the workspace Ready"
        );
        assert!(
            !root.workspace_files.documents.is_empty(),
            "directory confirmation failure must retain restored documents"
        );
        assert!(
            root.status.as_ref().is_some_and(|status| {
                status.contains("主机配置读取失败")
                    || status.contains("Reading the host configuration failed")
            }),
            "directory confirmation failure must be visible: {:?}",
            root.status
        );
    });
}

/// When the authority determines that it is a persistent SSH host, if the SSH connection still fails to be established using the current protocol, no remote entity will be created.
///
/// @author kongweiguang
#[gpui_kit::test]
fn persisted_ssh_target_stays_rejected_after_authoritative_confirmation(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture_with(app, |mut services| {
        services.hosts = Some(host_service(
            FixtureHostLookup::Persisted(RemoteProtocol::Ssh),
            &["kerminal.ssh"],
        ));
        services
    });
    let owner = open(
        &root,
        visual,
        remote("persisted-ssh-host", "/etc/config.txt"),
    );
    settle(&runtime, visual);

    root.read_with(visual, |root, _| {
        let Some(WorkspaceFileRestoreState::Failed {
            message, failure, ..
        }) = root.workspace_files.restore_state(&owner)
        else {
            panic!("expected protocol-disabled failure");
        };
        assert!(message.contains("SSH 协议已禁用"), "{message}");
        assert_eq!(
            *failure,
            WorkspaceRestoreFailure::UnavailableTarget(
                WorkspaceTargetUnavailableReason::UnknownKind
            )
        );
        assert!(root.workspace_files.directories.is_empty());
        assert!(root.workspace_files.documents.is_empty());
    });
}

/// Failed to read host configuration. It is necessary to retain all relevant materials and display
/// the failure status. Attempting to create a “non-persistent host” as a solution is not allowed.
/// The activation information on the failure page cannot be used to resume remote I/O operations,
/// nor can it be used to replace the original error message.
///
/// @author kongweiguang
#[gpui_kit::test]
fn host_read_failure_keeps_failure_page_and_skips_remote_io(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture_with(app, |mut services| {
        services.hosts = Some(host_service(FixtureHostLookup::Failed, &["kerminal.ssh"]));
        services
    });
    let owner = open(&root, visual, remote("unreadable-host", "/etc/config.txt"));
    settle(&runtime, visual);

    let (failure_message, failure_state) = root.read_with(visual, |root, _| {
        let Some(WorkspaceFileRestoreState::Failed {
            message, failure, ..
        }) = root.workspace_files.restore_state(&owner)
        else {
            panic!("expected host read failure");
        };
        // The copy text can be switched according to the global language selection; the assertion uses stable prefixes in both supported languages.
        assert!(
            message.contains("主机配置读取失败")
                || message.contains("Reading the host configuration failed"),
            "{message}"
        );
        assert!(root.workspace_files.directories.is_empty());
        assert!(root.workspace_files.documents.is_empty());
        (message.clone(), *failure)
    });
    root.update(visual, |root, _| {
        root.center_panel = CenterPanel::Files;
    });

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.activate_host_file_workspace(&owner, window, cx);
        });
    });

    root.read_with(visual, |root, _cx| {
        assert_eq!(
            root.center_panel,
            CenterPanel::Files,
            "activation must not switch the center panel before the restore is Ready"
        );
        assert!(
            root.workspace_files.directories.is_empty(),
            "activation must not create a remote directory pane after a failed restore"
        );
        assert!(
            root.workspace_files.documents.is_empty(),
            "activation must not open documents after a failed restore"
        );
        match root.workspace_files.restore_state(&owner) {
            Some(WorkspaceFileRestoreState::Failed { message, failure }) => {
                assert_eq!(message, &failure_message);
                assert_eq!(*failure, failure_state);
            }
            other => panic!("the failure page must keep its original message, got {other:?}"),
        }
    });
}

/// When the authoritative read has not been returned, close the tab. The reply must be discarded before the application starts; neither the host nor any remote entities can be revived.
///
/// The in-transit table does not have a dedicated test observation entry (the `test-only` item in
/// `src` will trigger the gate). Therefore, assertions regarding the invalid receipt are not valid.
/// The removal of entries is ensured by the unconditional consumption of the receipt entry and the
/// failure of the UI callback mechanism.
///
/// @author kongweiguang
#[gpui_kit::test]
fn closing_owner_while_confirmation_in_flight_discards_result(app: &mut TestAppContext) {
    let mut control = None;
    let mut release_load = None;
    let (runtime, root, visual) = fixture_with(app, |mut services| {
        let notify = Arc::new(Notify::new());
        let (hosts, host_control) = observed_host_service(
            FixtureHostLookup::Persisted(RemoteProtocol::Sftp),
            &["kerminal.ssh"],
            Some(notify.clone()),
        );
        control = Some(host_control);
        release_load = Some(notify);
        services.hosts = Some(hosts);
        services
    });
    let control = control.expect("host read control");
    let release_load = release_load.expect("host read gate");
    let owner = open(&root, visual, remote("pending-host", "/etc/config.txt"));
    settle(&runtime, visual);
    assert_eq!(
        control.loads(),
        1,
        "confirmation must be in flight before the owner is closed"
    );
    root.read_with(visual, |root, _| {
        assert!(matches!(
            root.workspace_files.restore_state(&owner),
            Some(WorkspaceFileRestoreState::Pending)
        ));
    });

    visual.update(|_window, app| {
        root.update(app, |root, cx| {
            let snapshot = WorkspaceSessionSnapshot {
                pinned_containers: Vec::new(),
                active_tab_id: None,
                focused_pane_id: None,
                selected_machine_id: None,
                terminal_tabs: Vec::new(),
                terminal_panes: Vec::new(),
                tab_groups: Default::default(),
            };
            root.workspace_controller
                .as_mut()
                .expect("controller")
                .synchronize_snapshot(snapshot)
                .expect("remove committed owner");
            root.remove_workspace_file_tab_after_close(&owner);
            root.center_panel = CenterPanel::Terminal;
            cx.notify();
        });
    });

    release_load.notify_one();
    settle(&runtime, visual);

    root.read_with(visual, |root, _| {
        assert!(
            !root.workspace_files.tabs.contains_key(&owner),
            "late confirmation must not recreate the closed owner"
        );
        assert!(
            root.workspace_files.directories.is_empty(),
            "late confirmation must not create a directory pane"
        );
        assert!(
            root.workspace_files.documents.is_empty(),
            "late confirmation must not open documents"
        );
        assert_eq!(
            root.center_panel,
            CenterPanel::Terminal,
            "discarded confirmation must not switch the center panel"
        );
        assert_eq!(
            control.loads(),
            1,
            "discarded confirmation must not trigger another read"
        );
    });
}

/// When the directory is in transit, users can switch to other tags. However, the receipt cannot activate non-front-end workpaces or preempt shared editors.
///
/// If the receipt is still processed according to the old logic, it will remove all currently
/// active documents in the shared editor, create FilesPanes for non-active tabs, and convert the
/// central page into an Editor interface. To return to the original tab and click on the directory
/// again, it is necessary to confirm the changes once more, ensuring that everything is properly
/// assembled.
///
/// @author kongweiguang
#[gpui_kit::test]
fn inactive_tab_discards_directory_confirmation_without_touching_editor(app: &mut TestAppContext) {
    let mut directory_runtime = None;
    let mut control = None;
    let (runtime, root, visual) = fixture_with(app, |mut services| {
        let (hosts, host_control) = observed_host_service(
            FixtureHostLookup::Absent,
            &["kerminal.ssh"],
            Some(Arc::new(Notify::new())),
        );
        control = Some(host_control);
        services.hosts = Some(hosts);
        let (directory_rt, files, transfers, _, _) =
            crate::features::files::action_test_support::services();
        directory_runtime = Some(directory_rt);
        services.files = Some(files);
        services.transfers = Some(transfers);
        services
    });
    let control = control.expect("host read control");
    let _directory_runtime = directory_runtime.expect("directory service runtime");
    control.set_blocked(false);
    let owner = open(&root, visual, remote("active-tab-host", "/srv/a.txt"));
    settle(&runtime, visual);
    let other = open(&root, visual, remote("other-tab-host", "/srv/b.txt"));
    settle(&runtime, visual);

    // Make the target tab once again a submitted activity label, simulating a user who remains on the file directory page.
    activate_committed_tab(&root, visual, &owner);
    let directory = root.read_with(visual, |root, _| {
        owner_state(root, &owner)
            .items
            .iter()
            .find(|item| matches!(item, FileWorkspaceItem::Directory { .. }))
            .expect("directory item")
            .id()
            .clone()
    });

    // Suspend the directory operation, then switch to another tab that has been submitted.
    let loads_before_confirmation = control.loads();
    control.set_blocked(true);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.activate_host_file_item(&owner, &directory, window, cx);
            root.activate_host_file_workspace(&owner, window, cx);
        });
    });
    settle(&runtime, visual);
    // Using just “no pane” doesn’t allow for distinguishing between situations where no
    // confirmation was ever given at all, and those where the confirmation was properly discarded.
    // The fact that authoritative reads have been counted indicates that the request was indeed
    // sent. Additionally, the “blocking latch” ensures that the request remains in progress during
    // tab switching.
    assert!(
        control.loads() > loads_before_confirmation,
        "the directory activation must issue an authoritative host read before it can be discarded"
    );
    root.read_with(visual, |root, _| {
        assert!(root.workspace_files.directories.is_empty());
    });

    activate_committed_tab(&root, visual, &other);
    let active_doc_before = root.read_with(visual, |root, cx| {
        root.file_editor_workspace
            .as_ref()
            .expect("editor")
            .read(cx)
            .workspace_projection()
            .active_endpoint
    });
    // The original assertion compares the central page before release. If there are old defects
    // that cause the central page to be split into an editor after release, but it still remains
    // equal to that of before release, this will lead to missed detections. By explicitly placing
    // it on the file page, the phenomenon of "late directory acknowledgment occupying the central
    // page" can be independently detected by subsequent assertions.
    root.update(visual, |root, _| {
        root.center_panel = CenterPanel::Files;
    });

    control.release();
    settle(&runtime, visual);

    root.read_with(visual, |root, cx| {
        assert!(
            !root
                .workspace_files
                .directories
                .contains_key(&(owner.clone(), directory.clone())),
            "confirmation for an inactive tab must not create a pane"
        );
        assert_eq!(
            root.center_panel,
            CenterPanel::Files,
            "discarded directory confirmation must not steal the center panel"
        );
        let active_doc_after = root
            .file_editor_workspace
            .as_ref()
            .expect("editor")
            .read(cx)
            .workspace_projection()
            .active_endpoint;
        assert_eq!(
            active_doc_after, active_doc_before,
            "discarded directory confirmation must not clear the visible document"
        );
        assert!(matches!(
            root.workspace_files.restore_state(&owner),
            Some(WorkspaceFileRestoreState::Ready)
        ));
        assert_eq!(
            root.workspace_controller
                .as_ref()
                .expect("controller")
                .snapshot()
                .active_tab_id
                .as_ref(),
            Some(&other)
        );
    });

    // Return to the original label, then click on “Directory”. This is a new authoritative confirmation process; once successful, the pane should be created properly.
    activate_committed_tab(&root, visual, &owner);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.activate_host_file_item(&owner, &directory, window, cx);
            root.activate_host_file_workspace(&owner, window, cx);
        });
    });
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            root.workspace_files
                .directories
                .contains_key(&(owner.clone(), directory.clone())),
            "re-activating the owner must reconfirm and assemble the directory: {:?}",
            root.status
        );
    });
}

/// There is no authoritative conclusion regarding the failure to read the data; the internal helper cannot fall back to the snapshot gate while allowing access to the remote directory.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_authoritative_lookup_never_falls_back_to_snapshot(app: &mut TestAppContext) {
    use super::restore::{FileWorkspaceTargetGate, HostProtocolLookup};

    let (_runtime, root, visual) = fixture(app);
    let target = WorkspaceTargetRef::Ssh {
        host_id: HostId::parse("gate-host").expect("fixture host"),
    };
    root.update(visual, |root, cx| {
        assert_eq!(
            root.file_workspace_gate_with_protocol(&target, Some(HostProtocolLookup::Failed), cx),
            FileWorkspaceTargetGate::ProtocolUnconfirmed
        );
    });
}

/// The message describing the disabled container capabilities must be selected according to the interface language. It is not allowed for static Chinese text to be displayed on the English interface.
///
/// This test directly calls pure auxiliary functions without modifying the global locale, thereby avoiding affecting parallel use cases.
///
/// @author kongweiguang
#[test]
fn container_capability_disabled_message_is_localized() {
    use super::restore::container_capability_disabled_message;
    use crate::locale::UiLanguage;

    let zh = container_capability_disabled_message(UiLanguage::ZhCn);
    assert!(zh.contains("容器能力已禁用"), "unexpected zh text: {zh}");

    let en = container_capability_disabled_message(UiLanguage::EnUs);
    assert!(en.contains("disabled"), "unexpected en text: {en}");
    assert!(
        !en.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
        "English text must not contain CJK characters: {en}"
    );
}
