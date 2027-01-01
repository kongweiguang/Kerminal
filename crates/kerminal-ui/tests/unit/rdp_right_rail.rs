//! Regression for isolation between built-in RDP and right-rail targets.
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

/// Uses in-memory hosts so tests neither read user configuration nor resolve real credentials.
struct FixtureRdpHosts;
#[async_trait]
impl HostConnectionRepository for FixtureRdpHosts {
    /// Generic host reads are not part of the built-in RDP flow; calls fail explicitly.
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::unsupported("fixture only supports RDP"))
    }

    /// A fixed safe endpoint and empty credentials let the real open flow drive a controlled event stream.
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
    /// Empty references must never touch the Vault; unexpected reads surface directly as failures.
    async fn resolve(
        &self,
        _: &CredentialRef,
        _: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        Err(AppError::unsupported("fixture has no credentials"))
    }
}

/// A broadcast stream lets the test drive the view in real session-event order; cancellation does not close other resources.
struct FixtureRdpStream(broadcast::Receiver<RdpSessionEvent>);
#[async_trait]
impl RdpSessionEventStream for FixtureRdpStream {
    /// Observation tasks are cooperatively cancellable, leaving no waiters after the test window closes.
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
    /// The test establishes a single logical session independent of external process identity.
    fn session_id(&self) -> uuid::Uuid {
        uuid::Uuid::nil()
    }

    /// Receives input without operating a real desktop; focus and clipboard tests never touch the remote.
    fn try_send_input(&self, _: RdpInputCommand) -> AppResult<()> {
        Ok(())
    }

    /// Records when subscription completes, ensuring test events cannot be lost before the observer attaches.
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        let receiver = self.events.subscribe();
        self.subscriptions.fetch_add(1, Ordering::SeqCst);
        Box::new(FixtureRdpStream(receiver))
    }

    /// In-memory handles need no async resource teardown, yet close receipts still go through the normal interface.
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

struct FixtureRdpFactory(Arc<FixtureRdpHandle>);
#[async_trait]
impl RdpSessionFactory for FixtureRdpFactory {
    /// Returns an exclusive in-memory session while preserving application-layer host validation and the window subscription path.
    async fn open(
        &self,
        _: RdpSessionTarget,
        _: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        Ok(self.0.clone())
    }
}

/// Builds a persistent identity matching a real SSH pane; the old shell and directory verify nothing leaks.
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

/// Alternately drives the window and in-memory executors so assertions run after real event subscription and projection updates.
fn settle(runtime: &tokio::runtime::Runtime, visual: &mut gpui_kit::VisualTestContext) {
    for _ in 0..12 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
}

/// Simulates a workspace with an active SSH session, then navigates to standalone RDP content through production navigation.
/// Assertions cover target boundaries across ops, files, logs, snippets, and Agent.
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
            //In this scenario the RDP host is provided independently by FixtureRdpHosts, not an empty host-directory stand-in.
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
    //On disconnect or reconnect, the old connection's clipboard state must not keep showing as ready.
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

    //Tiles with identical metadata must not emit Context events; only the canvas itself repaints.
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

    //Events while RDP is hidden may only update that entity; after switching back the latest value applies without polluting the current SSH panel.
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

/// Unreported values and control characters must be cleaned by the production projection, never masquerading as connection metrics or leaking terminal fields.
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
