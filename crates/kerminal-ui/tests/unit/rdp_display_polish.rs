//! 内置 RDP 显示配置读取与取消竞态回归。
//!
//! @author kongweiguang

use super::*;

/// 控制主机元数据读取顺序，确保自动连接不能绕过尚未完成的显示配置。
struct GatedDisplayHosts {
    host: kerminal_application::connections::management::ManagedHost,
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl kerminal_application::connections::management::HostManagementRepository for GatedDisplayHosts {
    /// 测试只读主机，任何写入都是越界。
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Err(AppError::unsupported("read only"))
    }
    /// 目录列表不属于该连接场景。
    async fn list_hosts(
        &self,
    ) -> AppResult<std::sync::Arc<[kerminal_application::connections::management::ManagedHost]>>
    {
        Ok(std::sync::Arc::from([self.host.clone()]))
    }
    /// 等待测试释放读取，便于复现视图激活早于配置返回的竞态。
    async fn load_host(
        &self,
        _: &HostId,
    ) -> AppResult<Option<kerminal_application::connections::management::ManagedHost>> {
        self.gate.acquire().await.expect("gate").forget();
        Ok(Some(self.host.clone()))
    }
    /// 未授权写入路径不可使用。
    async fn save_host(
        &self,
        _: HostId,
        _: kerminal_application::connections::management::HostDraft,
        _: Option<kerminal_domain::preferences::ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::management::ManagedHost> {
        Err(AppError::unsupported("read only"))
    }
    /// 未授权删除路径不可使用。
    async fn delete_host(
        &self,
        _: &HostId,
        _: &kerminal_domain::preferences::ConfigRevision,
    ) -> AppResult<kerminal_application::connections::management::ManagedHost> {
        Err(AppError::unsupported("read only"))
    }
    /// 本测试不访问分组。
    async fn load_groups(
        &self,
    ) -> AppResult<kerminal_application::connections::management::HostGroupSnapshot> {
        Err(AppError::unsupported("no groups"))
    }
    /// 本测试不写入分组。
    async fn save_group(
        &self,
        _: kerminal_application::connections::management::HostGroupDraft,
        _: Option<kerminal_domain::preferences::ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::management::HostGroupSnapshot> {
        Err(AppError::unsupported("no groups"))
    }
    /// 本测试不删除分组。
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

/// 会话服务使用独立的只读目标快照，记录是否真正进入拨号。
struct DialHosts;
#[async_trait]
impl HostConnectionRepository for DialHosts {
    /// 普通终端 profile 不属于本测试。
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::unsupported("RDP only"))
    }
    /// 构造可通过应用校验的无凭据端点。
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

/// 记录目标尺寸而不连接网络或保留真实资源。
type DisplayRequests = Arc<Mutex<Vec<(u16, u16, u16)>>>;
struct DialFactory(DisplayRequests);
#[async_trait]
impl RdpSessionFactory for DialFactory {
    /// 目标尺寸来自完整的显示配置与窗口 DPI 快照。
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

/// 将异步运行时和画布 owner 一起持有，确保测试期间的资源生命周期一致。
struct GatedDisplayFixture<'a> {
    runtime: tokio::runtime::Runtime,
    view: Entity<RdpSessionView>,
    visual: &'a mut gpui_kit::VisualTestContext,
    gate: Arc<tokio::sync::Semaphore>,
    requests: DisplayRequests,
}

/// 使用受控异步主机读取和内存 session，既能验证竞态也能验证取消。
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

/// 配置返回前不可拨号；完成后首次握手必须使用保存的固定分辨率。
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

/// 等待主机配置期间取消，应完成 pending 回收且从未开始拨号。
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
