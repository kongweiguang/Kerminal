//! Regression tests for built-in RDP display-config reads and cancellation races.
//!
//! @author kongweiguang

use super::*;

/// Controls the host metadata read order so auto-connect cannot bypass the still-pending display configuration.
struct GatedDisplayHosts {
    host: kerminal_application::connections::management::ManagedHost,
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl kerminal_application::connections::management::HostManagementRepository for GatedDisplayHosts {
    /// The test host is read-only; any write is out of bounds.
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Err(AppError::unsupported("read only"))
    }
    /// Directory listing is not part of this connection scenario.
    async fn list_hosts(
        &self,
    ) -> AppResult<std::sync::Arc<[kerminal_application::connections::management::ManagedHost]>>
    {
        Ok(std::sync::Arc::from([self.host.clone()]))
    }
    /// Waits for the test to release the read, reproducing the race where the view activates before the config returns.
    async fn load_host(
        &self,
        _: &HostId,
    ) -> AppResult<Option<kerminal_application::connections::management::ManagedHost>> {
        self.gate.acquire().await.expect("gate").forget();
        Ok(Some(self.host.clone()))
    }
    /// Unauthorized write paths must not be usable.
    async fn save_host(
        &self,
        _: HostId,
        _: kerminal_application::connections::management::HostDraft,
        _: Option<kerminal_domain::preferences::ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::management::ManagedHost> {
        Err(AppError::unsupported("read only"))
    }
    /// Unauthorized delete paths must not be usable.
    async fn delete_host(
        &self,
        _: &HostId,
        _: &kerminal_domain::preferences::ConfigRevision,
    ) -> AppResult<kerminal_application::connections::management::ManagedHost> {
        Err(AppError::unsupported("read only"))
    }
    /// This test does not read groups.
    async fn load_groups(
        &self,
    ) -> AppResult<kerminal_application::connections::management::HostGroupSnapshot> {
        Err(AppError::unsupported("no groups"))
    }
    /// This test does not write groups.
    async fn save_group(
        &self,
        _: kerminal_application::connections::management::HostGroupDraft,
        _: Option<kerminal_domain::preferences::ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::management::HostGroupSnapshot> {
        Err(AppError::unsupported("no groups"))
    }
    /// This test does not delete groups.
    async fn delete_group_and_reassign(
        &self,
        _: String,
        _: Option<String>,
        _: kerminal_domain::preferences::ConfigRevision,
        _: Vec<kerminal_application::connections::management::HostDocumentRevision>,
    ) -> AppResult<kerminal_application::connections::management::HostGroupDeletionReceipt> {
        Err(AppError::unsupported("no groups"))
    }
}

/// The session service uses a dedicated read-only target snapshot and records whether dialing is actually entered.
struct DialHosts;
#[async_trait]
impl HostConnectionRepository for DialHosts {
    /// Plain terminal profiles are not part of this test.
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::unsupported("RDP only"))
    }
    /// Builds a credential-less endpoint that passes application validation.
    async fn load_rdp_host(
        &self,
        id: &HostId,
    ) -> AppResult<kerminal_application::connections::rdp_session::RdpHostSnapshot> {
        Ok(
            kerminal_application::connections::rdp_session::RdpHostSnapshot {
                host_id: id.clone(),
                host_name: "test".into(),
                protocol: kerminal_domain::connections::RemoteProtocol::Rdp,
                endpoint: kerminal_domain::connections::HostEndpoint {
                    host: "example.test".into(),
                    port: 3389,
                    username: "test".into(),
                },
                password_ref: None,
                shared_folders: Vec::new(),
            },
        )
    }
}

/// Records the target size without connecting to the network or holding real resources.
type DisplayRequests = Arc<Mutex<Vec<(u16, u16, u16)>>>;
struct DialFactory(DisplayRequests);
#[async_trait]
impl RdpSessionFactory for DialFactory {
    /// The target size comes from the complete display-config and window-DPI snapshot.
    async fn open(
        &self,
        target: RdpSessionTarget,
        _: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        self.0.lock().expect("requests").push((
            target.initial_width,
            target.initial_height,
            target.scale_percent,
        ));
        Ok(Arc::new(RecordingHandle {
            commands: Arc::new(Mutex::new(Vec::new())),
            closed: Arc::new(AtomicUsize::new(0)),
        }))
    }
}

/// Holds the async runtime and canvas owner together so resource lifetimes stay consistent for the test duration.
struct GatedDisplayFixture<'a> {
    runtime: tokio::runtime::Runtime,
    view: Entity<RdpSessionView>,
    visual: &'a mut gpui_kit::VisualTestContext,
    gate: Arc<tokio::sync::Semaphore>,
    requests: DisplayRequests,
}

/// Uses controlled async host reads and an in-memory session, verifying both the race and cancellation.
fn mount_with_gated_display(app: &mut TestAppContext) -> GatedDisplayFixture<'_> {
    use kerminal_application::connections::management::{
        HostAuthenticationMode, HostRouteSettings, HostSftpOptions, HostTerminalOptions,
        ManagedHost,
    };
    use kerminal_domain::{
        connections::{HostEndpoint, RemoteProtocol},
        preferences::ConfigRevision,
    };
    app.update(gpui_kit::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let host_id = HostId::parse("test-rdp").unwrap();
    let host = ManagedHost {
        id: host_id.clone(),
        group_id: None,
        name: "fixed".into(),
        note: None,
        protocol: RemoteProtocol::Rdp,
        endpoint: HostEndpoint {
            host: "example.test".into(),
            port: 3389,
            username: "test".into(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Password,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: vec![],
        sort_order: 0,
        connect_timeout_ms: 10000,
        keepalive_interval_ms: None,
        terminal_options: HostTerminalOptions::default(),
        sftp_options: HostSftpOptions::default(),
        rdp_display: RdpDisplayOptions {
            fullscreen: false,
            width: Some(1920),
            height: Some(1080),
            ..Default::default()
        },
        created_at: "1".into(),
        updated_at: "1".into(),
        revision: ConfigRevision::from_sha256("fixture".into()),
    };
    let hosts = HostManagementService::new(Arc::new(GatedDisplayHosts {
        host,
        gate: gate.clone(),
    }));
    let sessions = Arc::new(RdpSessionService::new(
        Arc::new(DialHosts),
        Arc::new(NoCredentials),
        Arc::new(DialFactory(requests.clone())),
    ));
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let saved = RdpSavedState {
        host_id,
        scale_mode: RdpScaleMode::Fit,
        capture_keyboard: false,
        toolbar_hidden: false,
        auto_connect: true,
    };
    let slot = Rc::new(RefCell::new(None));
    let capture = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| {
            RdpSessionView::new(saved, None, sessions, Some(hosts), executor, window, cx)
        });
        *capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = slot.borrow_mut().take().unwrap();
    GatedDisplayFixture {
        runtime,
        view,
        visual,
        gate,
        requests,
    }
}

/// No dialing before the config returns; the first handshake after completion must use the saved fixed resolution.
#[gpui_kit::test]
fn rdp_open_waits_for_host_display_before_dial(app: &mut TestAppContext) {
    let GatedDisplayFixture {
        runtime,
        view,
        visual,
        gate,
        requests,
    } = mount_with_gated_display(app);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.scale_factor = 1.5;
            view.activate(cx);
        })
    });
    visual.run_until_parked();
    runtime.block_on(tokio::task::yield_now());
    assert!(requests.lock().unwrap().is_empty());
    gate.add_permits(2);
    for _ in 0..5 {
        runtime.block_on(tokio::task::yield_now());
        visual.run_until_parked();
    }
    assert_eq!(*requests.lock().unwrap(), vec![(1920, 1080, 150)]);
}

/// Cancelling while waiting for host config must finish pending cleanup and never start dialing.
#[gpui_kit::test]
fn rdp_cancel_while_host_display_loads_never_dials(app: &mut TestAppContext) {
    let GatedDisplayFixture {
        runtime,
        view,
        visual,
        gate: _gate,
        requests,
    } = mount_with_gated_display(app);
    visual.update(|_, app| view.update(app, |view, cx| view.activate(cx)));
    visual.run_until_parked();
    runtime.block_on(tokio::task::yield_now());
    let close = visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.begin_close(Instant::now() + Duration::from_secs(1), cx)
                .unwrap()
        })
    });
    for _ in 0..5 {
        runtime.block_on(tokio::task::yield_now());
        visual.run_until_parked();
    }
    futures::executor::block_on(close).expect("cancelled open collected");
    assert!(requests.lock().unwrap().is_empty());
}
