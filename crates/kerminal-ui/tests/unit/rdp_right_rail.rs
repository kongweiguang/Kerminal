//! 内置 RDP 与右栏目标隔离回归。
//!
//! @author kongweiguang

use std::{
    cell::Cell,
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use gpui_kit::TestAppContext;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, ResolvedCredential,
        rdp_session::{
            RdpHostSnapshot, RdpInputCommand, RdpSessionEvent, RdpSessionEventStream,
            RdpSessionFactory, RdpSessionHandle, RdpSessionMetadata, RdpSessionPhase,
            RdpSessionService, RdpSessionTarget,
        },
    },
    sessions::{
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandUnavailableReason,
        UiSessionBinding,
    },
    workspace::{
        WorkspaceMachineStatus, WorkspacePaneMode, WorkspaceSessionPane, WorkspaceSessionSnapshot,
        WorkspaceSessionTab, WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
    },
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::{SessionOwner, SessionTarget, SshSessionTarget, TerminalSize},
    workspace::TerminalLayoutNode,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    features::{
        agents::test_support::{FixtureAgentService, fixture_agent_view},
        context::{
            ContextConnectionKind,
            rdp::{resource_rows, target_rows},
        },
        operations::{ContainerPanelContext, ContainerPanelUnavailableReason},
        workspace_controller::WorkspaceController,
        workspace_tabs::WorkspaceTabEvent,
    },
    root::{CenterPanel, workspace_runtime::WorkspaceRuntime},
    root_commands_service,
};

/// 使用内存主机避免测试读取用户配置，也不解析真实凭据。
struct FixtureRdpHosts;
#[async_trait]
impl HostConnectionRepository for FixtureRdpHosts {
    /// 通用主机读取不属于内置 RDP 流程，调用时明确失败。
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::unsupported("fixture only supports RDP"))
    }

    /// 固定安全端点和空凭据，使真实打开流程可以驱动受控事件流。
    async fn load_rdp_host(&self, id: &HostId) -> AppResult<RdpHostSnapshot> {
        Ok(RdpHostSnapshot {
            host_id: id.clone(),
            host_name: "RDP desktop".into(),
            protocol: RemoteProtocol::Rdp,
            endpoint: HostEndpoint {
                host: "desktop.invalid".into(),
                port: 3389,
                username: "fixture".into(),
            },
            password_ref: None,
            shared_folders: Vec::new(),
        })
    }
}

struct FixtureCredentials;
#[async_trait]
impl CredentialResolver for FixtureCredentials {
    /// 空引用不得触发 Vault；意外读取直接暴露为失败。
    async fn resolve(
        &self,
        _: &CredentialRef,
        _: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        Err(AppError::unsupported("fixture has no credentials"))
    }
}

/// 广播流让测试按真实会话事件顺序驱动视图，取消不会关闭其它资源。
struct FixtureRdpStream(broadcast::Receiver<RdpSessionEvent>);
#[async_trait]
impl RdpSessionEventStream for FixtureRdpStream {
    /// 允许观察任务协作取消，避免测试窗口关闭后留下等待者。
    async fn recv(&mut self, cancel: CancellationToken) -> AppResult<Option<RdpSessionEvent>> {
        tokio::select! {
            _ = cancel.cancelled() => Err(AppError::cancelled("fixture stopped")),
            event = self.0.recv() => event.map(Some).map_err(|_| AppError::infrastructure("fixture stream closed")),
        }
    }
}

struct FixtureRdpHandle {
    events: broadcast::Sender<RdpSessionEvent>,
    subscriptions: Arc<AtomicUsize>,
}
impl RdpSessionHandle for FixtureRdpHandle {
    /// 测试仅建立一个逻辑会话，不依赖外部进程身份。
    fn session_id(&self) -> uuid::Uuid {
        uuid::Uuid::nil()
    }

    /// 接收输入但不操作真实桌面，焦点和剪贴板测试不触及远端。
    fn try_send_input(&self, _: RdpInputCommand) -> AppResult<()> {
        Ok(())
    }

    /// 记录订阅完成时机，确保测试事件不会在观察者挂载前丢失。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        let receiver = self.events.subscribe();
        self.subscriptions.fetch_add(1, Ordering::SeqCst);
        Box::new(FixtureRdpStream(receiver))
    }

    /// 内存句柄无需异步资源回收，关闭回执仍经过正常接口。
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

struct FixtureRdpFactory(Arc<FixtureRdpHandle>);
#[async_trait]
impl RdpSessionFactory for FixtureRdpFactory {
    /// 返回独占的内存会话，保留应用层主机校验和窗口订阅路径。
    async fn open(
        &self,
        _: RdpSessionTarget,
        _: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        Ok(self.0.clone())
    }
}

/// 构造与真实 SSH pane 一致的持久身份，旧 shell 和目录用于检验不泄漏。
fn ssh_pane(id: PaneId, host_id: HostId) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id,
        title: "old SSH pane".into(),
        machine_id: "old-ssh-machine".into(),
        mode: WorkspacePaneMode::Ssh,
        target: Some(WorkspaceTargetRef::Ssh {
            host_id: host_id.clone(),
        }),
        remote_host_id: Some(host_id),
        container_id: None,
        profile_id: None,
        shell: Some("old-shell".into()),
        args: None,
        cwd: Some("/old/secret-directory".into()),
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Online,
        latency_ms: None,
        local_machine_scope: None,
        output_history: None,
    }
}

/// 交替推进窗口和内存执行器，确保断言发生在真实事件订阅和投影更新之后。
fn settle(runtime: &tokio::runtime::Runtime, visual: &mut gpui_kit::VisualTestContext) {
    for _ in 0..12 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
}

/// 模拟一个有活动 SSH 会话的工作区，随后经生产导航切到独立 RDP 内容。
/// 断言同时覆盖运维、文件、日志、片段和 Agent 的目标边界。
#[gpui_kit::test]
fn rdp_switch_isolates_right_rail_and_keeps_agent_binding(app: &mut TestAppContext) {
    let agent_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let agent_view = fixture_agent_view();
    let agent_id = agent_view.session.agent_session_id.clone();
    let agents = Arc::new(agent_runtime.block_on(FixtureAgentService::new(agent_view)));
    let (events, _) = broadcast::channel(16);
    let subscriptions = Arc::new(AtomicUsize::new(0));
    let handle = Arc::new(FixtureRdpHandle {
        events: events.clone(),
        subscriptions: subscriptions.clone(),
    });
    let sessions = Arc::new(RdpSessionService::new(
        Arc::new(FixtureRdpHosts),
        Arc::new(FixtureCredentials),
        Arc::new(FixtureRdpFactory(handle)),
    ));
    let injected_agents = agents.clone();
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, move |mut services| {
            // 此场景的 RDP 主机由 FixtureRdpHosts 独立提供，不使用空的主机目录替身。
            services.hosts = None;
            let (commands, _) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            services
                .with_plugins(Arc::new(
                    kerminal_application::plugins::PluginRegistry::builtin().unwrap(),
                ))
                .with_commands(Arc::new(commands))
                .with_agents(injected_agents)
                .with_rdp_sessions(sessions)
        });
    settle(&runtime, visual);

    let ssh_tab = TabId::new();
    let rdp_tab = TabId::new();
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let ssh_host = HostId::parse("previous-ssh-host").unwrap();
    let rdp_host = HostId::parse("rdp-desktop-host").unwrap();
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner: SessionOwner::Ui {
            tab_id: ssh_tab.clone(),
            pane_id: pane_id.clone(),
        },
        session_generation: 1,
    };

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().unwrap();
            controller.synchronize_snapshot(WorkspaceSessionSnapshot {
                active_tab_id: Some(ssh_tab.clone()),
                focused_pane_id: Some(pane_id.clone()),
                selected_machine_id: Some("old-ssh-machine".into()),
                terminal_tabs: vec![
                    WorkspaceSessionTab::Terminal {
                        id: ssh_tab.clone(), tab_group_id: None, title: "old SSH".into(),
                        machine_id: "old-ssh-machine".into(), layout: TerminalLayoutNode::pane(pane_id.clone()),
                    },
                    WorkspaceSessionTab::Extension {
                        id: rdp_tab.clone(), tab_group_id: None, title: "desktop".into(),
                        content_id: "rdpSession".into(), state_version: 1,
                        state: serde_json::json!({"host_id": rdp_host.as_str(), "auto_connect": true}),
                        extra_fields: Default::default(),
                    },
                ],
                terminal_panes: vec![ssh_pane(pane_id.clone(), ssh_host.clone())],
                pinned_containers: Vec::new(), tab_groups: BTreeMap::new(),
            }).unwrap();
            root.workspace_runtime = WorkspaceRuntime::from_snapshot(controller.snapshot()).unwrap();
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            root.selected_host_id = Some(ssh_host.clone());
            root.selected_agent_session_id = Some(agent_id.clone());
            root.workspace_runtime.install_session(
                &pane_id, session_id.clone(),
                SessionTarget::Ssh(SshSessionTarget { host_id: ssh_host.clone(), working_directory: None, command: None }),
                TerminalSize::default(),
            ).unwrap();
            root.install_pane_input_handler(binding.clone(), TerminalCommandContext {
                session_id: session_id.clone(), owner: binding.owner.clone(), session_generation: 1,
                prompt_epoch: 0, input_generation: 0, shell_dialect: RemoteShellDialect::Posix,
                prompt_ready: false, prompt_line_empty: false, alternate_screen: false, screen_epoch: 0,
                availability: TerminalCommandAvailability::Unavailable(TerminalCommandUnavailableReason::PromptNotReady),
            }, window, cx);
            root.refresh_workspace_views(cx);
            assert_eq!(root.tool_rail_operation_target(), ToolRailOperationTarget::Ssh { host_id: ssh_host.clone() });
            assert!(root.current_logs_target(cx).is_some());
            assert!(root.current_commands_target(cx).0.is_some());
            assert!(root.active_terminal_files_target().is_some());

            let event = WorkspaceTabEvent::Activate(rdp_tab.clone());
            assert!(root.handle_workspace_tab_event(&event, window, cx));
            root.activate_workspace_tab(&rdp_tab, window, cx);
            assert_eq!(root.tool_rail_operation_target(), ToolRailOperationTarget::Unavailable);
            assert!(matches!(root.current_container_panel_context(), ContainerPanelContext::Unavailable { reason: ContainerPanelUnavailableReason::NoTerminal }));
            assert!(root.current_logs_target(cx).is_none());
            assert!(root.current_commands_target(cx).0.is_none());
            assert!(root.active_terminal_files_target().is_none());
            let projection = root.context_workspace_projection_with_app(cx);
            assert!(projection.active_pane.is_none());
            assert!(projection.location.path.is_none());
            assert!(projection.selected_host_id.is_none());
            assert_eq!(projection.active_target.as_ref().map(|target| target.kind), Some(ContextConnectionKind::Rdp));
            assert_eq!(projection.active_target.as_ref().unwrap().host_id.as_ref(), Some(&rdp_host));
        });
    });
    settle(&runtime, visual);
    assert_eq!(
        subscriptions.load(Ordering::SeqCst),
        1,
        "RDP event stream must be attached"
    );

    events
        .send(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Connected,
            detail: None,
        })
        .unwrap();
    events
        .send(RdpSessionEvent::MetadataUpdated(RdpSessionMetadata {
            resolution: (1920, 1080),
            rtt_ms: Some(18),
            cert_sha256: Some("AABBCCDDEEFF".into()),
            cert_subject: Some("CN=desktop".into()),
            shared_folder_names: vec!["Documents".into(), "Exchange".into()],
            clipboard_ready: true,
        }))
        .unwrap();
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.read_with(app, |root, cx| {
            let projection = root.context_workspace_projection_with_app(cx);
            let panel = root.context_panel.as_ref().unwrap().read(cx);
            assert_eq!(
                panel.projection(),
                &projection,
                "live metadata must reach the actual inspector"
            );
            let rdp = projection
                .active_target
                .as_ref()
                .unwrap()
                .rdp
                .as_ref()
                .unwrap();
            assert_eq!(
                rdp.phase,
                crate::features::rdp::view::RdpViewPhase::Session(RdpSessionPhase::Connected)
            );
            assert_eq!(rdp.resolution, Some((1920, 1080)));
            assert_eq!(rdp.rtt_ms, Some(18));
            assert_eq!(rdp.cert_sha256.as_deref(), Some("AABBCCDDEEFF"));
            assert_eq!(rdp.shared_folder_names, ["Documents", "Exchange"]);
            assert!(rdp.clipboard_ready);
            let rows = target_rows(rdp)
                .into_iter()
                .chain(resource_rows(rdp))
                .collect::<Vec<_>>();
            let values = rows
                .iter()
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>();
            assert!(values.contains(&"1920×1080"));
            assert!(values.contains(&"18 ms"));
            assert!(values.contains(&"AABBCCDDEEFF"));
            assert!(values.contains(&"Documents、Exchange"));
            assert!(!values.iter().any(
                |value| value.contains("old-shell") || value.contains("/old/secret-directory")
            ));
            assert!(projection.active_pane.is_none());
            assert!(projection.location.path.is_none());
            assert!(root.current_agent_target_candidate().is_none());
        });
    });
    // 断开或重连时不能继续把旧连接的剪贴板状态显示为就绪。
    events
        .send(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Reconnecting,
            detail: None,
        })
        .unwrap();
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.read_with(app, |root, cx| {
            let projection = root.context_panel.as_ref().unwrap().read(cx).projection();
            let rdp = projection
                .active_target
                .as_ref()
                .unwrap()
                .rdp
                .as_ref()
                .unwrap();
            assert_eq!(
                rdp.phase,
                crate::features::rdp::view::RdpViewPhase::Session(RdpSessionPhase::Reconnecting)
            );
            assert!(!rdp.clipboard_ready);
        })
    });
    events
        .send(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Connected,
            detail: None,
        })
        .unwrap();
    events
        .send(RdpSessionEvent::MetadataUpdated(RdpSessionMetadata {
            resolution: (1920, 1080),
            rtt_ms: Some(18),
            cert_sha256: Some("AABBCCDDEEFF".into()),
            cert_subject: Some("CN=desktop".into()),
            shared_folder_names: vec!["Documents".into(), "Exchange".into()],
            clipboard_ready: true,
        }))
        .unwrap();
    settle(&runtime, visual);

    // 瓦片与相同元数据不应向 Context 发事件；仅画布自身重绘。
    let changes = Rc::new(Cell::new(0));
    let observed = changes.clone();
    let _subscription = visual.update(|_, app| {
        let view = root
            .read(app)
            .content_host
            .view(&crate::plugins::content::ContentScope::Tab(rdp_tab.clone()))
            .unwrap()
            .downcast::<crate::features::rdp::view::RdpSessionView>()
            .unwrap();
        app.subscribe(
            &view,
            move |_, _: &crate::features::rdp::view::RdpContextChanged, _| {
                observed.set(observed.get() + 1);
            },
        )
    });
    visual.run_until_parked();
    events
        .send(RdpSessionEvent::TilesUpdated {
            generation: 1,
            tiles: Vec::new(),
        })
        .unwrap();
    events
        .send(RdpSessionEvent::MetadataUpdated(RdpSessionMetadata {
            resolution: (1920, 1080),
            rtt_ms: Some(18),
            cert_sha256: Some("AABBCCDDEEFF".into()),
            cert_subject: Some("CN=desktop".into()),
            shared_folder_names: vec!["Documents".into(), "Exchange".into()],
            clipboard_ready: true,
        }))
        .unwrap();
    settle(&runtime, visual);
    assert_eq!(
        changes.get(),
        0,
        "frames and unchanged metadata must not notify the inspector"
    );

    // 隐藏 RDP 期间的事件只能更新该实体；切回后使用最新值，不污染当前 SSH 面板。
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let event = WorkspaceTabEvent::Activate(ssh_tab.clone());
            assert!(root.handle_workspace_tab_event(&event, window, cx));
            root.activate_workspace_tab(&ssh_tab, window, cx);
        })
    });
    events
        .send(RdpSessionEvent::MetadataUpdated(RdpSessionMetadata {
            resolution: (1280, 720),
            rtt_ms: None,
            cert_sha256: None,
            cert_subject: None,
            shared_folder_names: Vec::new(),
            clipboard_ready: false,
        }))
        .unwrap();
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let current = root.context_panel.as_ref().unwrap().read(cx).projection();
            assert_eq!(current.active_tab_id.as_ref(), Some(&ssh_tab));
            assert!(current.active_pane.is_some());
            assert!(
                current
                    .active_target
                    .as_ref()
                    .is_none_or(|target| target.kind != ContextConnectionKind::Rdp)
            );
            let event = WorkspaceTabEvent::Activate(rdp_tab.clone());
            assert!(root.handle_workspace_tab_event(&event, window, cx));
            root.activate_workspace_tab(&rdp_tab, window, cx);
            let projection = root.context_panel.as_ref().unwrap().read(cx).projection();
            let rdp = projection
                .active_target
                .as_ref()
                .unwrap()
                .rdp
                .as_ref()
                .unwrap();
            assert_eq!(rdp.resolution, Some((1280, 720)));
            assert_eq!(rdp.rtt_ms, None);
            assert!(!rdp.clipboard_ready);
            let values = resource_rows(rdp)
                .into_iter()
                .map(|(_, value)| value)
                .collect::<Vec<_>>();
            assert!(values.iter().any(|value| value == "—"));
            assert!(values.iter().any(|value| value == "无" || value == "None"));
        })
    });
    assert_eq!(
        agents.unsupported_operation_count("bind_preferred_target"),
        0,
        "tab navigation must not bind the Agent target"
    );
}

/// 未报告值与控制字符必须经过生产投影清洗，不能伪装为连接指标或泄露终端字段。
#[test]
fn rdp_context_rows_use_safe_metadata_and_truthful_empty_values() {
    let target = crate::features::context::rdp::target_summary(
        crate::features::rdp::view::RdpViewSnapshot {
            host_id: HostId::parse("rdp-safe-host").unwrap(),
            host_name: "desktop\nname".into(),
            endpoint: "user@desktop.invalid:3389".into(),
            phase: crate::features::rdp::view::RdpViewPhase::Idle,
            resolution: (0, 0),
            rtt_ms: None,
            cert_sha256: None,
            cert_subject: None,
            shared_folder_names: Vec::new(),
            clipboard_ready: false,
        },
    );
    let rdp = target.rdp.as_ref().unwrap();
    assert_eq!(rdp.host_name, "desktopname");
    assert_eq!(rdp.endpoint.as_deref(), Some("user@desktop.invalid:3389"));
    assert_eq!(rdp.resolution, None);
    let target_values = target_rows(rdp)
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    assert!(
        target_values
            .iter()
            .any(|value| value == "RDP (内置)" || value == "RDP (Built-in)")
    );
    let values = resource_rows(rdp)
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    assert_eq!(
        values.iter().filter(|value| value.as_str() == "—").count(),
        4
    );
    assert_eq!(values.len(), 6, "缺失证书主体时资源行数量也应保持稳定");
    assert!(values.iter().any(|value| value == "无" || value == "None"));
}
