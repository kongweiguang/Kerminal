//! In the right rail, it shows the local entry of SFTP directory data and the regression of the target identity.
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor, files::FileAccessProvider,
    sessions::UiSessionBinding,
};
use kerminal_domain::{
    files::{
        DeleteTargetKind, DirectoryListing, FileEndpoint, FileEntry, FilePreview, TextDocument,
        WriteTextRequest, WriteTextResult,
    },
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use tokio::{runtime::Runtime, sync::Notify};
use tokio_util::sync::CancellationToken;

use super::{FilesPane, action_test_support as support};

impl FilesPane {
    /// The visibility of the regression only reads real activities, without exposing variable
    /// states or creating new production entries. The method is placed in an external testing
    /// module, and `src` no longer retains methods exclusive to testing.
    ///
    /// @author kongweiguang
    pub(crate) fn is_active_for_test(&self) -> bool {
        self.active
    }

    /// For a real right rail regression, it is necessary to ensure that there is a deterministic "system-allowed animation effect" as a prerequisite. This helps to avoid testing based on the desktop settings of the running machine.
    ///
    /// @author kongweiguang
    fn set_motion_allowed_for_test(&mut self, allowed: bool) {
        self.motion_override = Some(allowed);
    }
}

/// Gate-controlled directory reading provider: Specifies that endpoints should be suspended until explicitly allowed to operate, ensuring that manual refreshes only occur when necessary.
struct GatedListingProvider {
    gated_endpoint: FileEndpoint,
    listing: MutexOptionListing,
    gate: Arc<Notify>,
    started: AtomicUsize,
}

type MutexOptionListing = std::sync::Mutex<Option<DirectoryListing>>;

impl GatedListingProvider {
    /// Construct the provider using the target endpoint and the release gate. When a matching gate endpoint is found, suspend the process and wait for permission to proceed.
    fn new(
        gated_endpoint: FileEndpoint,
        listing: Option<DirectoryListing>,
    ) -> (Arc<Self>, Arc<Notify>) {
        let gate = Arc::new(Notify::new());
        (
            Arc::new(Self {
                gated_endpoint,
                listing: std::sync::Mutex::new(listing),
                gate: gate.clone(),
                started: AtomicUsize::new(0),
            }),
            gate,
        )
    }

    /// The number of read attempts. The assertion ensures that no new provider calls are generated during repeated reads.
    fn start_count(&self) -> usize {
        self.started.load(Ordering::Acquire)
    }
}

#[async_trait]
impl FileAccessProvider for GatedListingProvider {
    /// Accept all endpoints. Ensure that the construction and initialization of FilesPane do not encounter any issues.
    fn supports(&self, _: &FileEndpoint) -> bool {
        true
    }

    /// When the request hits the gated endpoint, the request is temporarily suspended until it can be processed again. For other endpoints, if there is no content to process, the request fails, and no actual I/O operations occur.
    async fn list_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        self.started.fetch_add(1, Ordering::AcqRel);
        if endpoint != self.gated_endpoint {
            return Err(AppError::unsupported("gated provider: other endpoint"));
        }
        tokio::select! {
            _ = self.gate.notified() => {}
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("gated provider cancelled"));
            }
        }
        self.listing
            .lock()
            .expect("listing mutex")
            .clone()
            .ok_or_else(|| AppError::unsupported("gated provider: no listing"))
    }

    /// The test does not read any preview data.
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("gated provider: no preview"))
    }

    /// The test does not read the editable text.
    async fn read_text_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<TextDocument> {
        Err(AppError::unsupported("gated provider: no text"))
    }

    /// The test does not involve submitting any text for writing.
    async fn write_text_file(
        &self,
        _: CancellationToken,
        _: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        Err(AppError::unsupported("gated provider: no write"))
    }

    /// The test does not create any directories.
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        Err(AppError::unsupported("gated provider: no create"))
    }

    /// The test will not have its name changed.
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("gated provider: no rename"))
    }

    /// The test does not involve changing permissions.
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        Err(AppError::unsupported("gated provider: no chmod"))
    }

    /// The test does not involve deletion of any data.
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("gated provider: no delete"))
    }
}

/// Delay the storage of bookmarks for providers, maintaining the constraints of FileService while avoiding any potentially harmful effects.
struct NoBookmarks;

#[async_trait]
impl kerminal_application::files::FileBookmarkRepository for NoBookmarks {
    /// The test does not read any bookmarks.
    async fn list(
        &self,
        _: CancellationToken,
        _: kerminal_domain::files::BookmarkTarget,
    ) -> AppResult<Vec<kerminal_domain::files::FileBookmark>> {
        Ok(Vec::new())
    }

    /// The test results are not saved as bookmarks.
    async fn set(
        &self,
        _: CancellationToken,
        _: kerminal_domain::files::FileBookmark,
        _: bool,
    ) -> AppResult<Vec<kerminal_domain::files::FileBookmark>> {
        Err(AppError::unsupported("gated provider: no bookmarks"))
    }
}

/// Delay the execution of the provider-specific transmission backend. Declare it as “unexecutable” to prevent issues during UI lifecycle testing that might lead to incorrect queue operations.
struct NoTransfers;

#[async_trait]
impl kerminal_application::transfers::TransferBackend for NoTransfers {
    /// The test task does not involve joining the queue for transmission.
    fn supports(&self, _: &kerminal_domain::files::TransferRequest) -> bool {
        false
    }

    /// Any unexpected calls will cause a panic. Therefore, it’s important to detect such situations through the observable UI status during testing.
    async fn execute(
        &self,
        _: kerminal_application::transfers::TransferExecutionContext,
    ) -> Result<
        kerminal_application::transfers::TransferExecutionResult,
        kerminal_application::transfers::TransferExecutionError,
    > {
        panic!("gated entrance fixture must not execute transfers")
    }
}

/// Using the gatekeeper provider to assemble real FilesPane: First, create a memory-based baseline, then control the reading pace through use cases.
///
/// @author kongweiguang
fn gated_pane_fixture(
    app: &mut TestAppContext,
    gated_endpoint: FileEndpoint,
    listing: Option<DirectoryListing>,
) -> (
    Runtime,
    Entity<FilesPane>,
    Arc<GatedListingProvider>,
    Arc<Notify>,
) {
    app.update(gpui_kit::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let (provider, gate) = GatedListingProvider::new(gated_endpoint.clone(), listing);
    let files = kerminal_application::files::FileService::new(
        vec![provider.clone()],
        Arc::new(NoBookmarks),
    )
    .expect("gated file service");
    let transfers = kerminal_application::transfers::TransferService::new(
        vec![Arc::new(NoTransfers)],
        runtime.handle().clone(),
        kerminal_application::transfers::TransferQueueOptions::default(),
    )
    .expect("transfer service");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let pane = app.update(|cx| {
        cx.new(|_| {
            let mut pane = FilesPane::new(
                files,
                transfers,
                executor,
                crate::features::files::FileTargetNameLookup::default(),
                gated_endpoint.clone(),
            );
            pane.initialized = true;
            pane
        })
    });
    (runtime, pane, provider, gate)
}

/// Binding samples only requires a stable identity; the target animation does not use session names, so it can be constructed independently every second.
///
/// @author kongweiguang
fn binding() -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 1,
    }
}

/// Different split pane bindings under the same tab: Reuse the TabId, only change the pane and
/// session identities, to avoid mistaking "tab switching" for actual split pane switching within
/// the same tab.
///
/// @author kongweiguang
fn pane_binding(tab_id: &TabId, session: &str, pane: &str) -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::parse(session).expect("valid session identity"),
        owner: SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: PaneId::parse(pane).expect("valid pane identity"),
        },
        session_generation: 1,
    }
}

/// Prerequisites for split pane testing: Sharing TabId, different PaneId, and SessionId are required to achieve production-level split pane switching.
///
/// @author kongweiguang
fn assert_same_tab_different_panes(a: &UiSessionBinding, b: &UiSessionBinding) {
    let (
        SessionOwner::Ui {
            tab_id: tab_a,
            pane_id: pane_a,
        },
        SessionOwner::Ui {
            tab_id: tab_b,
            pane_id: pane_b,
        },
    ) = (&a.owner, &b.owner)
    else {
        panic!("pane switch fixtures must be UI-owned sessions");
    };
    assert_eq!(tab_a, tab_b, "pane switch must stay inside one Tab");
    assert_ne!(pane_a, pane_b, "pane switch must target different panes");
    assert_ne!(
        a.session_id, b.session_id,
        "different panes must carry different terminal sessions"
    );
}

/// Only the memory listings are passed to the actual FilesPane for processing. There is no need to use disk, network, or SFTP services in this process.
///
/// @author kongweiguang
fn seed_listing(
    fixture: &support::FilesPaneFixture,
    endpoint: &FileEndpoint,
    entries: Vec<FileEntry>,
) {
    *fixture
        .mutations
        .directory_listing
        .lock()
        .expect("listing mutex") = Some(DirectoryListing {
        directory: endpoint.clone(),
        entries,
    });
}

/// It belongs to the same asynchronous completion chain as the production environment. GPUI and the independent Tokio runtime will be used alternately, until the listing is released.
///
/// @author kongweiguang
fn wait_for_listing(
    app: &mut TestAppContext,
    runtime: &Runtime,
    pane: &Entity<FilesPane>,
    endpoint: &FileEndpoint,
) {
    for _ in 0..4_000 {
        app.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        let loaded = pane.read_with(app, |pane, _| {
            pane.panels[1]
                .listing
                .as_ref()
                .is_some_and(|listing| &listing.directory == endpoint)
                && !pane.panels[1].loading
        });
        if loaded {
            return;
        }
    }
    panic!("directory listing was not published: {endpoint:?}");
}

/// Failures must be halted in the state of actual errors, so that the entry during the assertion wait period is not consumed by the failure result.
///
/// @author kongweiguang
fn wait_for_error(app: &mut TestAppContext, runtime: &Runtime, pane: &Entity<FilesPane>) {
    for _ in 0..4_000 {
        app.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        let failed = pane.read_with(app, |pane, _| {
            !pane.panels[1].loading && pane.panels[1].directory_error.is_some()
        });
        if failed {
            return;
        }
    }
    panic!("directory error was not published");
}

/// The first read only establishes a baseline; the first successful result after switching to a new
/// host is consumed once, and normal refreshes and following the same host are not replayed.
/// Whether the system reduces animation effects is determined by the existing `TargetDataEntrance`
/// contract. This test does not depend on local visual preferences.
///
/// @author kongweiguang
#[gpui_kit::test]
fn new_host_first_success_consumes_entrance_without_refresh_or_follow_replay(
    app: &mut TestAppContext,
) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host_a = HostId::new();
    let host_b = HostId::new();
    let a = support::remote_endpoint(&host_a, "/a");
    let b = support::remote_endpoint(&host_b, "/b");
    let b_other = support::remote_endpoint(&host_b, "/b/other");
    let b_follow = support::remote_endpoint(&host_b, "/b/follow");
    let bind = binding();

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });

    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(bind.clone()), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    assert_eq!(
        fixture
            .mutations
            .list_directory
            .load(std::sync::atomic::Ordering::Acquire),
        1,
        "establishing the baseline must perform exactly one directory read"
    );
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
            assert_eq!(
                pane.data_entrance.opacity(Instant::now()),
                1.0,
                "initial target establishment must not animate"
            );
        })
    });

    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(bind.clone()), cx);
            assert!(
                pane.data_entrance.awaiting_result(),
                "a new SSH host must arm exactly one entrance before its first result"
            );
        })
    });
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(
                !pane.data_entrance.awaiting_result(),
                "a new SSH host's first success must consume the entrance"
            );
        })
    });

    // For regular refreshes within the same directory, only the results are updated. The system does not reinstall the weapons or restart the game process.
    app.update(|cx| {
        pane.update(cx, |pane, cx| pane.load_panel(1, cx));
    });
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
        })
    });

    // The same panel reports new CWD values. However, the directory is disabled, while manual paths are retained. No rereading occurs, and no entry is triggered either.
    let reads_before_preserve = fixture
        .mutations
        .list_directory
        .load(std::sync::atomic::Ordering::Acquire);
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b_other), None, Some(bind.clone()), cx);
        })
    });
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
        })
    });
    assert_eq!(
        fixture
            .mutations
            .list_directory
            .load(std::sync::atomic::Ordering::Acquire),
        reads_before_preserve,
        "preserving a manual path must not issue another directory read"
    );

    // When explicitly following the directory, the new current working directory of the same pane will be read. However, the binding remains unchanged, and no replay occurs.
    seed_listing(&fixture, &b_follow, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(true, cx);
            pane.set_current_terminal_target(Some(b_follow.clone()), None, Some(bind), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &b_follow);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
        })
    });
}

/// When switching between split panes within the same SSH host, the binding and terminal directory
/// must change simultaneously for the new directory to be registered as available. If you switch to
/// another split pane within the same cwd without any playback, it may lead to the mistaken
/// assumption that only the identity has changed, rather than data changes.
///
/// @author kongweiguang
#[gpui_kit::test]
fn pane_switch_changed_directory_arms_once_without_same_path_replay(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/a");
    let b = support::remote_endpoint(&host, "/b");
    let tab_id = TabId::new();
    let binding_a = pane_binding(&tab_id, "session-pane-a", "pane-a");
    let binding_b = pane_binding(&tab_id, "session-pane-b", "pane-b");
    assert_same_tab_different_panes(&binding_a, &binding_b);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding_a.clone()), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    app.update(|cx| pane.update(cx, |pane, cx| pane.set_follow_terminal_directory(true, cx)));

    // Switch to another split pane of the same host but different cwd: Actually initiate a new directory read, register, and consume an entry once.
    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(binding_b.clone()), cx);
            assert!(
                pane.data_entrance.awaiting_result(),
                "a pane switch with a different cwd must arm one entrance"
            );
        })
    });
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(
                !pane.data_entrance.awaiting_result(),
                "the new pane directory's first success must consume the entrance"
            );
        })
    });

    // Returning to the original split pane also results in an actual change in the directory, requiring a re-registration. Old results that are delayed cannot be borrowed from the new generation.
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding_a), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
        })
    });

    // Switching to another split pane within the same CWD only changes the identity; the directory data remains unchanged, and no entry is registered.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding_b), cx);
            assert!(
                !pane.data_entrance.awaiting_result(),
                "a pane switch at the same cwd must not replay the data entrance"
            );
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
}

/// After switching to a split pane and registering for entry, the normal follow-up of the same pane
/// will be canceled; otherwise, the normal follow-up result will borrow the old target generation
/// to play, violating the principle of "normal follow-up does not change the target".
///
/// @author kongweiguang
#[gpui_kit::test]
fn same_pane_follow_cancels_pending_pane_switch_entrance(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/a");
    let b = support::remote_endpoint(&host, "/b");
    let c = support::remote_endpoint(&host, "/c");
    let tab_id = TabId::new();
    let binding_a = pane_binding(&tab_id, "session-follow-a", "pane-follow-a");
    let binding_b = pane_binding(&tab_id, "session-follow-b", "pane-follow-b");
    assert_same_tab_different_panes(&binding_a, &binding_b);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding_a), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    app.update(|cx| pane.update(cx, |pane, cx| pane.set_follow_terminal_directory(true, cx)));

    // Switch to another split pane and enter the waiting state. However, we will not proceed with the reading process for now.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(binding_b.clone()), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });

    // The cwd in the same split pane follows the normal reading process; it is necessary to cancel the waiting state left by the previous split pane.
    seed_listing(&fixture, &c, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(c.clone()), None, Some(binding_b), cx);
            assert!(
                !pane.data_entrance.awaiting_result(),
                "a normal same-pane cwd follow must cancel the pending pane-switch entrance"
            );
        })
    });
    wait_for_listing(app, runtime, &pane, &c);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
        })
    });
}

/// The results of the current goal completed during the hiding period will be consumed silently upon reappearance. Normal refreshes after the goal is redisplayed will not include any replaying of those results.
///
/// @author kongweiguang
#[gpui_kit::test]
fn hidden_success_consumes_entrance_without_replay_on_reshow(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host_a = HostId::new();
    let host_b = HostId::new();
    let a = support::remote_endpoint(&host_a, "/a");
    let b = support::remote_endpoint(&host_b, "/b");
    let bind = binding();

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(bind.clone()), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);

    app.update(|cx| pane.update(cx, |pane, cx| pane.set_active(false, cx)));
    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(bind), cx);
            assert!(
                pane.data_entrance.awaiting_result(),
                "hidden target change still keeps the entrance waiting for its own result"
            );
        })
    });
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.active);
            assert!(!pane.data_entrance.awaiting_result());
            assert_eq!(
                pane.data_entrance.opacity(Instant::now()),
                1.0,
                "hidden success must consume the entrance without starting a frame loop"
            );
        })
    });

    app.update(|cx| pane.update(cx, |pane, cx| pane.set_active(true, cx)));
    app.update(|cx| pane.update(cx, |pane, cx| pane.load_panel(1, cx)));
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(pane.active);
            assert_eq!(
                pane.data_entrance.opacity(Instant::now()),
                1.0,
                "reshow refresh must not replay data already consumed while hidden"
            );
        })
    });
}

/// If the attempt fails, no consumption will occur until a successful outcome is achieved after retrying. The user remains under the same target identity throughout the process.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failure_keeps_entrance_armed_for_retry_success(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host_a = HostId::new();
    let host_b = HostId::new();
    let a = support::remote_endpoint(&host_a, "/a");
    let b = support::remote_endpoint(&host_b, "/b");
    let bind = binding();

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(bind.clone()), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(bind), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });
    wait_for_error(app, runtime, &pane);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(
                pane.data_entrance.awaiting_result(),
                "a failed read must not consume the target's entrance"
            );
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
        })
    });

    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| pane.update(cx, |pane, cx| pane.retry_panel_load(1, cx)));
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(
                !pane.data_entrance.awaiting_result(),
                "retry success must consume the still-current target entrance"
            );
        })
    });
}

/// Both the results of the old generation and the state without a goal cannot borrow the opportunity to enter with a new goal.
///
/// @author kongweiguang
#[gpui_kit::test]
fn stale_epoch_and_unavailable_target_do_not_start_entrance(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host_a = HostId::new();
    let host_b = HostId::new();
    let a = support::remote_endpoint(&host_a, "/a");
    let b = support::remote_endpoint(&host_b, "/b");
    let bind = binding();

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(bind.clone()), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);

    let stale_epoch = app.update(|cx| pane.update(cx, |pane, _| pane.data_entrance.epoch()));
    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(bind), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.ready(stale_epoch, Instant::now(), true));
            assert!(pane.data_entrance.awaiting_result());
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
        })
    });

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(None, None, None, cx);
        })
    });
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
        })
    });
}

/// When the split pane is switched to the same directory already displayed on the right rail,
/// neither rereading nor entering the new directory occurs: there is no change in the data.
/// Repeated reading and meaningless fading are both contrary to the contract that "only real, new
/// directory data should be played."
///
/// @author kongweiguang
#[gpui_kit::test]
fn pane_switch_to_displayed_directory_skips_reread_and_entrance(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host = HostId::new();
    let manual = support::remote_endpoint(&host, "/manual");
    let tab_id = TabId::new();
    let binding_a = pane_binding(&tab_id, "session-display-a", "pane-display-a");
    let binding_b = pane_binding(&tab_id, "session-display-b", "pane-display-b");
    assert_same_tab_different_panes(&binding_a, &binding_b);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    seed_listing(&fixture, &manual, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(manual.clone()), None, Some(binding_a), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &manual);
    let reads_after_display = fixture
        .mutations
        .list_directory
        .load(std::sync::atomic::Ordering::Acquire);

    // The CWD in the other pane is consistent with the directories displayed on the right rail: identity switching has been successful, but the data remains unchanged.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(true, cx);
            pane.set_current_terminal_target(Some(manual.clone()), None, Some(binding_b), cx);
            assert!(
                !pane.data_entrance.awaiting_result(),
                "switching to an already displayed directory must not arm an entrance"
            );
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
        })
    });
    assert_eq!(
        fixture
            .mutations
            .list_directory
            .load(std::sync::atomic::Ordering::Acquire),
        reads_after_display,
        "the displayed directory must not be read again on a same-path pane switch"
    );
    assert_eq!(
        pane.read_with(app, |pane, _| pane.panels[1].endpoint.clone()),
        manual
    );
}

/// Manual drill-down does not consume the wait time left after split pane switching. The target
/// reading is exclusive to that operation; other readings either continue as before or are
/// immediately canceled. No unrelated successful results can initiate any animations.
///
/// @author kongweiguang
#[gpui_kit::test]
fn manual_drill_cancels_armed_entrance_before_its_own_success(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/a");
    let b = support::remote_endpoint(&host, "/b");
    let manual = support::remote_endpoint(&host, "/manual");
    let tab_id = TabId::new();
    let binding_a = pane_binding(&tab_id, "session-drill-a", "pane-drill-a");
    let binding_b = pane_binding(&tab_id, "session-drill-b", "pane-drill-b");
    assert_same_tab_different_panes(&binding_a, &binding_b);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
            pane.set_motion_allowed_for_test(true);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding_a), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    app.update(|cx| pane.update(cx, |pane, cx| pane.set_follow_terminal_directory(true, cx)));

    // Cut to the CWD of B, and equip it with necessary weapons. But for now, we won’t proceed with reading its contents. The user manually moves down to another directory at this point.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(binding_b.clone()), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });
    seed_listing(&fixture, &manual, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.open_endpoint_on_side(1, manual.clone(), cx);
            assert!(
                !pane.data_entrance.awaiting_result(),
                "a manual drill must disarm the pending pane-switch entrance"
            );
        })
    });
    wait_for_listing(app, runtime, &pane, &manual);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert_eq!(
                pane.data_entrance.opacity(Instant::now()),
                1.0,
                "the manual drill's own success must not animate"
            );
        })
    });

    // After that, manually navigate back to the original split pane target B. This is just a regular read operation; no animation should start upon success.
    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.open_endpoint_on_side(1, b.clone(), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
        })
    });
}

/// After the attempt to switch to the armed state via split pane failed, canceling the follow-up
/// action must be done immediately. The cancellation status has been cleared by the failure
/// notification. The cancellation function cannot skip the disarm step, so subsequent normal
/// operations need to refresh the borrowed weapons and targets.
///
/// @author kongweiguang
#[gpui_kit::test]
fn follow_failure_then_disable_disarms_before_plain_refresh(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/a");
    let b = support::remote_endpoint(&host, "/b");
    let tab_id = TabId::new();
    let binding_a = pane_binding(&tab_id, "session-fail-a", "pane-fail-a");
    let binding_b = pane_binding(&tab_id, "session-fail-b", "pane-fail-b");
    assert_same_tab_different_panes(&binding_a, &binding_b);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
            pane.set_motion_allowed_for_test(true);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding_a), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    app.update(|cx| pane.update(cx, |pane, cx| pane.set_follow_terminal_directory(true, cx)));

    // Failed to switch weapons in the split pane; the failure notification will be cleared, and the qualification for canceling will also be cancelled.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(binding_b), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });
    wait_for_error(app, runtime, &pane);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(
                pane.data_entrance.awaiting_result(),
                "a failed follow read must not consume the entrance"
            );
            assert!(pane.terminal_directory_follow_generation.is_none());
        })
    });

    // Closing the follow-up path will not cancel the branch, but the waiting process must still be canceled.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(false, cx);
            assert!(
                !pane.data_entrance.awaiting_result(),
                "disabling follow must disarm even after the request receipt already cleared it"
            );
        })
    });

    // After the normal refresh operation is successful, only data will be displayed; no broadcast or playback actions are allowed.
    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| pane.update(cx, |pane, cx| pane.retry_panel_load(1, cx)));
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert_eq!(
                pane.data_entrance.opacity(Instant::now()),
                1.0,
                "a plain refresh after disarm must not replay the entrance"
            );
        })
    });
}

/// Both tree view and list use the same data source. When the target is successfully switched, the
/// transparency will also be adjusted in the tree mode, rather than having an empty frame where
/// nothing happens on the screen.
///
/// @author kongweiguang
#[gpui_kit::test]
fn tree_mode_entrance_fades_data_layer_too(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |_| {});
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host_a = HostId::new();
    let host_b = HostId::new();
    let a = support::remote_endpoint(&host_a, "/a");
    let b = support::remote_endpoint(&host_b, "/b");
    let bind = binding();

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
            pane.set_motion_allowed_for_test(true);
        })
    });
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(bind.clone()), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    app.update(|cx| pane.update(cx, |pane, cx| pane.toggle_tree_view(cx)));

    // Switching to a new host and getting armed; the first successful transition in tree mode also
    // consumes an entry and actually triggers an animation, rather than just running an animation
    // without any visual changes on the screen.
    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(bind), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(
                pane.started_entrances() == 1,
                "tree mode must play the same entrance as the list mode, got {}",
                pane.started_entrances()
            );
        })
    });
}

/// The bounded release mechanism of the gating provider: Alternately pump GPUI and Tokio until the predicate is satisfied or the timeout occurs.
///
/// @author kongweiguang
fn pump_until(
    app: &mut TestAppContext,
    runtime: &Runtime,
    pane: &Entity<FilesPane>,
    until: impl Fn(&FilesPane) -> bool,
    what: &str,
) {
    for _ in 0..4_000 {
        app.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        if pane.read_with(app, |pane, _| until(pane)) {
            return;
        }
    }
    panic!("timed out waiting for: {what}");
}

/// When the manually refreshed directory is still in progress, switch to the target directory in
/// another pane. Then, disable the automatic follow-up: Disabling only cancels the automatic
/// follow-up, but never cancels the manually initiated refresh operations by the user. After
/// allowing access, the manual request will be completed normally. The disqualification for
/// follow-up applies only to reads initiated through follow_terminal_directory_to, and cannot be
/// arbitrarily revoked.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabling_follow_never_cancels_in_flight_manual_same_directory_refresh(
    app: &mut TestAppContext,
) {
    let host = HostId::new();
    let dir = support::remote_endpoint(&host, "/shared");
    let (runtime, pane, provider, gate) = gated_pane_fixture(
        app,
        dir.clone(),
        Some(DirectoryListing {
            directory: dir.clone(),
            entries: Vec::new(),
        }),
    );
    let tab_id = TabId::new();
    let binding_a = pane_binding(&tab_id, "session-manual-a", "pane-manual-a");
    let binding_b = pane_binding(&tab_id, "session-manual-b", "pane-manual-b");
    assert_same_tab_different_panes(&binding_a, &binding_b);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    // The first build has been completed. The /shared baseline has been established; after the provider is approved, the listing can be published.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(dir.clone()), None, Some(binding_a), cx);
        })
    });
    gate.notify_one();
    pump_until(
        app,
        &runtime,
        &pane,
        |pane| {
            pane.panels[1]
                .listing
                .as_ref()
                .is_some_and(|listing| listing.directory == dir)
                && !pane.panels[1].loading
        },
        "initial /shared listing",
    );
    let reads_after_baseline = provider.start_count();

    // The user manually initiates the refresh of the same directory, ensuring that the operation is actually carried out (i.e., the process is suspended in the provider).
    app.update(|cx| pane.update(cx, |pane, cx| pane.load_panel(1, cx)));
    pump_until(
        app,
        &runtime,
        &pane,
        |pane| pane.panels[1].loading && pane.panels[1].requested_endpoint.as_ref() == Some(&dir),
        "manual refresh in flight",
    );
    assert_eq!(
        provider.start_count(),
        reads_after_baseline + 1,
        "the manual refresh must issue exactly one new read"
    );

    // Switch to another pane. The target remains /shared:— no new readings are performed, existing data is not overwritten.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(true, cx);
            pane.set_current_terminal_target(Some(dir.clone()), None, Some(binding_b), cx);
            assert!(
                !pane.data_entrance.awaiting_result(),
                "switching to the displayed directory must not arm an entrance"
            );
        })
    });
    assert_eq!(
        provider.start_count(),
        reads_after_baseline + 1,
        "the displayed directory must not be read again on a same-path pane switch"
    );

    // Closing the follow-up does not cancel the user's manual refresh: The pending request remains active, and the token has not been canceled.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(false, cx);
            assert!(
                pane.panels[1].loading,
                "disabling follow must not cancel the user's in-flight manual refresh"
            );
            assert_eq!(
                pane.panels[1].requested_endpoint.as_ref(),
                Some(&dir),
                "the manual refresh keeps its request identity"
            );
        })
    });

    // After approval, the system will manually update the status to “fully completed”, and the listing will be released. The entire process involves no animation or additional visual effects.
    gate.notify_one();
    pump_until(
        app,
        &runtime,
        &pane,
        |pane| {
            !pane.panels[1].loading
                && pane.panels[1]
                    .listing
                    .as_ref()
                    .is_some_and(|listing| listing.directory == dir)
        },
        "manual refresh completion after follow disabled",
    );
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
            assert_eq!(provider.start_count(), reads_after_baseline + 1);
        })
    });
}

/// When reading from the same directory, if follow-up is disabled, it will still be canceled
/// according to the original rules. Registration ownership cannot be affected by manual branch
/// destruction in the same directory. The late receipts after disabling follow-up cannot change the
/// directory or become incorrect.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabling_follow_still_cancels_follow_initiated_same_directory_read(app: &mut TestAppContext) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/a");
    let b = support::remote_endpoint(&host, "/b");
    let (runtime, pane, provider, gate) = gated_pane_fixture(
        app,
        a.clone(),
        Some(DirectoryListing {
            directory: a.clone(),
            entries: Vec::new(),
        }),
    );
    let tab_id = TabId::new();
    let binding_a = pane_binding(&tab_id, "session-follow-a", "pane-follow-a");
    let binding_b = pane_binding(&tab_id, "session-follow-b", "pane-follow-b");
    assert_same_tab_different_panes(&binding_a, &binding_b);

    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_compact_layout(true, cx);
            pane.set_active(true, cx);
        })
    });
    // First binding of the baseline. The actual BindTarget will be read after the binding is completed.
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding_a), cx);
        })
    });
    gate.notify_one();
    pump_until(
        app,
        &runtime,
        &pane,
        |pane| {
            pane.panels[1]
                .listing
                .as_ref()
                .is_some_and(|listing| listing.directory == a)
                && !pane.panels[1].loading
        },
        "initial /a listing",
    );

    // Enable following (the candidate directory is already the committed directory, no rereading needed). Switch to the split pane with cwd=/b, and let the following read the ongoing tasks.
    app.update(|cx| pane.update(cx, |pane, cx| pane.set_follow_terminal_directory(true, cx)));
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(binding_b), cx);
            assert!(pane.data_entrance.awaiting_result());
        })
    });
    pump_until(
        app,
        &runtime,
        &pane,
        |pane| pane.panels[1].loading && pane.panels[1].requested_endpoint.as_ref() == Some(&b),
        "follow read to /b in flight",
    );
    let token = pane.read_with(app, |pane, _| {
        pane.panels[1]
            .root_request_cancellation
            .as_ref()
            .expect("in-flight read owns a token")
            .cancellation
            .clone()
    });
    assert!(!token.is_cancelled());

    // Canceling the follow-up will cancel the reading; the token will be sent to the provider, and the request identity will be cleared.
    app.update(|cx| pane.update(cx, |pane, cx| pane.set_follow_terminal_directory(false, cx)));
    assert!(
        token.is_cancelled(),
        "disabling follow must cancel the follow-initiated read"
    );
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.panels[1].loading);
            assert!(pane.terminal_directory_follow_generation.is_none());
            assert_eq!(pane.panels[1].endpoint, a, "committed listing is preserved");
            assert!(
                !pane.data_entrance.awaiting_result(),
                "disarm accompanies the cancellation"
            );
        })
    });
    pump_until(
        app,
        &runtime,
        &pane,
        |_pane| provider.start_count() > 1,
        "cancelled provider call observed",
    );
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert_eq!(
                pane.panels[1]
                    .listing
                    .as_ref()
                    .map(|listing| listing.directory.clone()),
                Some(a.clone()),
                "late cancelled receipt must not change the directory"
            );
        })
    });
}

/// The central workspace does not play the right rail content, even when there is a real directory switch and successful reading occurs.
///
/// @author kongweiguang
#[gpui_kit::test]
fn central_file_workspace_never_arms_compact_entrance(app: &mut TestAppContext) {
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let fixture = support::entity_fixture(app, local, |pane| {
        pane.file_workspace_layout = true;
        pane.compact_layout = false;
    });
    let runtime = &fixture.runtime;
    let pane = fixture.pane.clone();
    let host_a = HostId::new();
    let host_b = HostId::new();
    let a = support::remote_endpoint(&host_a, "/a");
    let b = support::remote_endpoint(&host_b, "/b");
    let bind = binding();

    app.update(|cx| pane.update(cx, |pane, cx| pane.set_active(true, cx)));
    seed_listing(&fixture, &a, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(a.clone()), None, Some(bind.clone()), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &a);
    seed_listing(&fixture, &b, Vec::new());
    app.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(Some(b.clone()), None, Some(bind), cx);
        })
    });
    wait_for_listing(app, runtime, &pane, &b);
    app.update(|cx| {
        pane.update(cx, |pane, _| {
            assert!(!pane.data_entrance.awaiting_result());
            assert_eq!(pane.data_entrance.opacity(Instant::now()), 1.0);
        })
    });
}
