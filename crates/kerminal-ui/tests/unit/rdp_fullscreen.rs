//! RDP 全屏使用真实宿主、画布与测试窗口，不访问真实主机或配置。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use gpui_kit::{Entity, TestAppContext, VisualTestContext};
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, ResolvedCredential,
        rdp_session::{
            RdpHostSnapshot, RdpInputCommand, RdpSessionEvent, RdpSessionEventStream,
            RdpSessionFactory, RdpSessionHandle, RdpSessionPhase, RdpSessionService,
            RdpSessionTarget,
        },
    },
    workspace::{WorkspaceSessionSnapshot, WorkspaceSessionTab},
};
use kerminal_domain::{
    connections::{CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol},
    identity::{HostId, TabId},
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    features::workspace_controller::WorkspaceController, root::workspace_runtime::WorkspaceRuntime,
};

#[path = "rdp_detach.rs"]
mod detach;

struct Hosts;
#[async_trait]
impl HostConnectionRepository for Hosts {
    /// 测试只允许 RDP 主机投影，意外通用读取必须失败。
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::unsupported("fixture"))
    }
    /// 内存地址不会产生网络访问，仍经过实际会话打开流程。
    async fn load_rdp_host(&self, id: &HostId) -> AppResult<RdpHostSnapshot> {
        Ok(RdpHostSnapshot {
            host_id: id.clone(),
            host_name: "Test desktop".into(),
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
struct Credentials;
#[async_trait]
impl CredentialResolver for Credentials {
    /// 测试不持有密码，意外访问凭据应明确失败。
    async fn resolve(
        &self,
        _: &CredentialRef,
        _: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        Err(AppError::unsupported("fixture"))
    }
}
struct Stream(broadcast::Receiver<RdpSessionEvent>);
#[async_trait]
impl RdpSessionEventStream for Stream {
    /// 可取消事件流使测试关闭窗口时不会留下后台等待。
    async fn recv(&mut self, cancel: CancellationToken) -> AppResult<Option<RdpSessionEvent>> {
        tokio::select! {
            _ = cancel.cancelled() => Err(AppError::cancelled("fixture")),
            event = self.0.recv() => event.map(Some).map_err(|_| AppError::infrastructure("fixture")),
        }
    }
}
struct Handle {
    events: broadcast::Sender<RdpSessionEvent>,
    subscriptions: Arc<AtomicUsize>,
    closes: Arc<AtomicUsize>,
    failed_closes: AtomicUsize,
    commands: Arc<Mutex<Vec<RdpInputCommand>>>,
}
impl RdpSessionHandle for Handle {
    /// 固定身份只标识测试中的唯一会话。
    fn session_id(&self) -> uuid::Uuid {
        uuid::Uuid::nil()
    }
    /// 记录实际画布命令，验证 Enter 不会到达远端。
    fn try_send_input(&self, input: RdpInputCommand) -> AppResult<()> {
        self.commands.lock().unwrap().push(input);
        Ok(())
    }
    /// 确认观察者已挂载后才发送连接事件，避免竞争丢事件。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        let stream = self.events.subscribe();
        self.subscriptions.fetch_add(1, Ordering::SeqCst);
        Box::new(Stream(stream))
    }
    /// 可注入一次关闭失败，以验证保留同一会话和后续重试所有权。
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async move {
            self.closes.fetch_add(1, Ordering::SeqCst);
            if self
                .failed_closes
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                    count.checked_sub(1)
                })
                .is_ok()
            {
                Err(AppError::infrastructure("fixture close failed"))
            } else {
                Ok(())
            }
        })
    }
}
struct Factory(Arc<Handle>);
#[async_trait]
impl RdpSessionFactory for Factory {
    /// 使用唯一内存句柄，保留应用层打开和观察路径。
    async fn open(
        &self,
        _: RdpSessionTarget,
        _: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        Ok(self.0.clone())
    }
}

/// 同时推进 UI 和应用执行器，保证断言读取真实事件处理结果。
fn settle(runtime: &tokio::runtime::Runtime, visual: &mut VisualTestContext) {
    for _ in 0..16 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| window.draw(app).clear(app));
}

/// 通过工作区工厂建立可连接的 RDP 实体与另一个标签，避免绕过宿主身份校验。
fn fixture(
    app: &mut TestAppContext,
) -> (
    tokio::runtime::Runtime,
    Entity<RootView>,
    &mut VisualTestContext,
    Arc<Handle>,
    TabId,
    TabId,
) {
    let (events, _) = broadcast::channel(16);
    let handle = Arc::new(Handle {
        events,
        subscriptions: Arc::new(AtomicUsize::new(0)),
        closes: Arc::new(AtomicUsize::new(0)),
        failed_closes: AtomicUsize::new(0),
        commands: Arc::new(Mutex::new(Vec::new())),
    });
    let sessions = Arc::new(RdpSessionService::new(
        Arc::new(Hosts),
        Arc::new(Credentials),
        Arc::new(Factory(handle.clone())),
    ));
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, move |mut services| {
            services.hosts = None;
            services
                .with_plugins(Arc::new(
                    kerminal_application::plugins::PluginRegistry::builtin().unwrap(),
                ))
                .with_rdp_sessions(sessions)
        });
    settle(&runtime, visual);
    let first = TabId::new();
    let second = TabId::new();
    let host = HostId::parse("fullscreen-fixture").unwrap();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().unwrap();
            let tab = |id: TabId, auto_connect: bool| WorkspaceSessionTab::Extension {
                id,
                tab_group_id: None,
                title: "desktop".into(),
                content_id: "rdpSession".into(),
                state_version: 1,
                state: serde_json::json!({"host_id": host.as_str(), "auto_connect": auto_connect}),
                extra_fields: Default::default(),
            };
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    active_tab_id: Some(first.clone()),
                    focused_pane_id: None,
                    selected_machine_id: None,
                    terminal_tabs: vec![tab(first.clone(), true), tab(second.clone(), false)],
                    terminal_panes: Vec::new(),
                    pinned_containers: Vec::new(),
                    tab_groups: BTreeMap::new(),
                })
                .unwrap();
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).unwrap();
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.activate_workspace_tab(&first, window, cx);
        })
    });
    settle(&runtime, visual);
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
    handle
        .events
        .send(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Connected,
            detail: None,
        })
        .unwrap();
    settle(&runtime, visual);
    (runtime, root, visual, handle, first, second)
}

/// 查找真实控件并以窗口坐标点击，验证命中链而非直接调用回调。
fn click(visual: &mut VisualTestContext, id: &str) {
    visual.update(|window, app| window.draw(app).clear(app));
    let bounds = visual.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id.to_owned().into())
            .unwrap_or_else(|| panic!("missing {id}"))
            .bounds()
    });
    visual.simulate_click(bounds.center(), Default::default());
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
}

/// 独占状态、系统窗口状态与工作台元素必须在同一帧达成一致。
fn assert_mode(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    exclusive: bool,
    os_fullscreen: bool,
) {
    visual.update(|window, app| {
        assert_eq!(window.is_fullscreen(), os_fullscreen);
        assert_eq!(root.read(app).rdp_fullscreen_visible(), exclusive);
        let bar = gpui_kit::base::test_support::find(window, &[], &"rdp-fullscreen-bar".into());
        assert_eq!(bar.is_some(), exclusive);
    });
    assert_eq!(
        visual.debug_bounds("workbench-tool-rail").is_none(),
        exclusive
    );
    if exclusive {
        let canvas = visual
            .debug_bounds("rdp-canvas")
            .expect("fullscreen canvas");
        let viewport = visual.update(|window, _| window.viewport_size());
        assert_eq!(
            canvas.origin,
            gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.))
        );
        assert_eq!(canvas.size, viewport);
    }
}

/// 普通窗口的进入与 HUD 退出应恢复系统窗口和完整工作台。
#[gpui_kit::test]
fn rdp_fullscreen_hud_enters_and_exits(app: &mut TestAppContext) {
    let (_runtime, root, visual, _handle, _, _) = fixture(app);
    click(visual, "rdp-fullscreen");
    assert_mode(&root, visual, true, true);
    click(visual, "rdp-exit-fullscreen");
    assert_mode(&root, visual, false, false);
    click(visual, "rdp-fullscreen");
    assert_mode(&root, visual, true, true);
    for width in [500.0, 320.0] {
        visual.simulate_resize(gpui_kit::size(gpui_kit::px(width), gpui_kit::px(500.0)));
        visual.update(|window, app| window.draw(app).clear(app));
        visual.run_until_parked();
        visual.update(|window, app| window.draw(app).clear(app));
        visual.update(|window, _| {
            for id in [
                "rdp-scale",
                "rdp-special-keys",
                "rdp-capture",
                "rdp-fullscreen-pin",
                "rdp-exit-fullscreen",
            ] {
                let bounds = gpui_kit::base::test_support::find(window, &[], &id.into())
                    .unwrap_or_else(|| panic!("missing {id}"))
                    .bounds();
                assert!(
                    bounds.left() >= gpui_kit::px(0.) && bounds.right() <= gpui_kit::px(width),
                    "{id}: {bounds:?}"
                );
            }
        });
    }
}

/// 用户先前已全屏时，退出 RDP 独占不能改变该系统窗口状态。
#[gpui_kit::test]
fn rdp_fullscreen_preserves_preexisting_os_fullscreen(app: &mut TestAppContext) {
    let (_runtime, root, visual, _handle, _, _) = fixture(app);
    visual.update(|window, _| window.toggle_fullscreen());
    click(visual, "rdp-fullscreen");
    assert_mode(&root, visual, true, true);
    click(visual, "rdp-exit-fullscreen");
    assert_mode(&root, visual, false, true);
}

/// 无论快捷键锁定状态，Ctrl+Alt+Enter 都只切换本地布局且不发送 Enter 扫描码。
#[gpui_kit::test]
fn rdp_fullscreen_shortcut_never_forwards_enter(app: &mut TestAppContext) {
    let (_runtime, root, visual, handle, first, _) = fixture(app);
    for locked in [false, true] {
        if locked {
            click(visual, "rdp-capture");
        }
        visual.update(|_, app| {
            let saved = root
                .read(app)
                .content_host
                .snapshot(&ContentScope::Tab(first.clone()), app)
                .unwrap();
            assert_eq!(saved.value["capture_keyboard"], locked);
        });
        visual.simulate_keystrokes("ctrl-alt-enter");
        visual.run_until_parked();
        visual.update(|window, app| window.draw(app).clear(app));
        visual.simulate_event(gpui_kit::KeyUpEvent {
            keystroke: gpui_kit::Keystroke::parse("ctrl-alt-enter").unwrap(),
        });
        assert_mode(&root, visual, true, true);
        if locked {
            visual.update(|_, app| {
                let saved = root
                    .read(app)
                    .content_host
                    .snapshot(&ContentScope::Tab(first.clone()), app)
                    .unwrap();
                assert_eq!(saved.value["capture_keyboard"], true);
            });
        }
        visual.simulate_keystrokes("ctrl-alt-enter");
        visual.run_until_parked();
        visual.update(|window, app| window.draw(app).clear(app));
        visual.simulate_event(gpui_kit::KeyUpEvent {
            keystroke: gpui_kit::Keystroke::parse("ctrl-alt-enter").unwrap(),
        });
        assert_mode(&root, visual, false, false);
    }
    assert!(
        !handle
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| matches!(command, RdpInputCommand::KeyScancode { scancode: 0x1c, .. }))
    );
    // 即使窗口切换吞掉快捷键的松键，下一次普通 Enter 仍须成对到达远端。
    visual.simulate_keystrokes("ctrl-alt-enter");
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    visual.simulate_keystrokes("enter");
    visual.simulate_event(gpui_kit::KeyUpEvent {
        keystroke: gpui_kit::Keystroke::parse("enter").unwrap(),
    });
    let enter: Vec<_> = handle
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|command| match command {
            RdpInputCommand::KeyScancode {
                scancode: 0x1c,
                pressed,
                ..
            } => Some(*pressed),
            _ => None,
        })
        .collect();
    assert_eq!(enter, [true, false]);
}

/// 外部取消系统全屏、切换标签、断开和设置弹层均必须自动恢复工作台。
#[gpui_kit::test]
fn rdp_fullscreen_fails_safe_on_external_changes(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, second) = fixture(app);
    click(visual, "rdp-fullscreen");
    visual.update(|window, _| window.toggle_fullscreen());
    visual.update(|window, app| window.draw(app).clear(app));
    assert_mode(&root, visual, false, false);

    click(visual, "rdp-fullscreen");
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let event =
                crate::features::workspace_tabs::WorkspaceTabEvent::Activate(second.clone());
            assert!(root.handle_workspace_tab_event(&event, window, cx));
            root.activate_workspace_tab(&second, window, cx);
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    assert_mode(&root, visual, false, false);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let event = crate::features::workspace_tabs::WorkspaceTabEvent::Activate(first.clone());
            assert!(root.handle_workspace_tab_event(&event, window, cx));
            root.activate_workspace_tab(&first, window, cx);
        })
    });
    settle(&runtime, visual);
    click(visual, "rdp-fullscreen");
    handle
        .events
        .send(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Reconnecting,
            detail: None,
        })
        .unwrap();
    settle(&runtime, visual);
    assert_mode(&root, visual, true, true);
    visual.simulate_keystrokes("ctrl-alt-enter");
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    assert_mode(&root, visual, false, false);
    handle
        .events
        .send(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Connected,
            detail: None,
        })
        .unwrap();
    settle(&runtime, visual);
    click(visual, "rdp-fullscreen");
    visual
        .update(|window, app| root.update(app, |root, cx| root.open_preferences_modal(window, cx)));
    visual.update(|window, app| window.draw(app).clear(app));
    assert_mode(&root, visual, false, false);
    visual.update(|window, app| {
        root.update(app, |root, cx| root.close_preferences_modal(window, cx))
    });
    settle(&runtime, visual);
    click(visual, "rdp-fullscreen");
    handle
        .events
        .send(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Disconnected,
            detail: None,
        })
        .unwrap();
    settle(&runtime, visual);
    assert_mode(&root, visual, false, false);
}

/// 迟到的系统全屏回执仍由原请求收尾，超时恢复工作台不会放弃窗口恢复责任。
#[gpui_kit::test]
fn rdp_fullscreen_late_os_confirmation_is_reverted(app: &mut TestAppContext) {
    let (_runtime, root, visual, _handle, _, _) = fixture(app);
    click(visual, "rdp-fullscreen");
    visual.update(|window, app| {
        window.toggle_fullscreen();
        root.update(app, |root, cx| {
            let state = root.rdp_fullscreen.as_mut().unwrap();
            state.observed_os_fullscreen = false;
            state.started = Instant::now() - Duration::from_secs(4);
            root.reconcile_rdp_fullscreen(window, cx);
        });
    });
    visual.update(|window, app| window.draw(app).clear(app));
    assert_mode(&root, visual, false, false);
    visual.update(|window, app| {
        assert!(root.read(app).rdp_fullscreen.is_some());
        window.toggle_fullscreen();
        root.update(app, |root, cx| root.reconcile_rdp_fullscreen(window, cx));
    });
    visual.update(|window, app| window.draw(app).clear(app));
    assert_mode(&root, visual, false, false);
    visual.update(|_, app| assert!(root.read(app).rdp_fullscreen.is_none()));
}

/// 关闭活动 RDP 标签经过内容宿主真实回收时，不能保留原系统全屏。
#[gpui_kit::test]
fn rdp_fullscreen_exits_when_tab_closes(app: &mut TestAppContext) {
    let (runtime, root, visual, _handle, first, _) = fixture(app);
    click(visual, "rdp-fullscreen");
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(
                &crate::features::workspace_tabs::WorkspaceTabEvent::Close(first),
                window,
                cx,
            );
        })
    });
    settle(&runtime, visual);
    assert_mode(&root, visual, false, false);
}

/// 初始展示超时后收起，顶部悬停展开；固定时离开仍可见，取消固定后收起。
#[gpui_kit::test]
fn rdp_fullscreen_hud_reveals_and_pins(app: &mut TestAppContext) {
    let (_runtime, _root, visual, handle, _, _) = fixture(app);
    click(visual, "rdp-fullscreen");
    visual.executor().advance_clock(Duration::from_millis(2600));
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    let bounds = visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-fullscreen-bar".into()).is_none()
        );
        gpui_kit::base::test_support::find(window, &[], &"rdp-fullscreen-hud".into())
            .unwrap()
            .bounds()
    });
    visual.simulate_mouse_move(bounds.center(), None, Default::default());
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    click(visual, "rdp-scale");
    visual.simulate_mouse_move(
        gpui_kit::point(gpui_kit::px(5.), gpui_kit::px(100.)),
        None,
        Default::default(),
    );
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-fullscreen-bar".into()).is_some()
        );
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|item| item.role() == Some(gpui_kit::Role::MenuItem))
        );
    });
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.simulate_mouse_move(bounds.center(), None, Default::default());
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    handle.commands.lock().unwrap().clear();
    click(visual, "rdp-fullscreen-pin");
    assert!(
        !handle
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| matches!(command, RdpInputCommand::MouseButton { .. }))
    );
    visual.simulate_mouse_move(
        gpui_kit::point(gpui_kit::px(5.), gpui_kit::px(100.)),
        None,
        Default::default(),
    );
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-fullscreen-bar".into()).is_some()
        )
    });
    click(visual, "rdp-fullscreen-pin");
    visual.simulate_mouse_move(
        gpui_kit::point(gpui_kit::px(5.), gpui_kit::px(100.)),
        None,
        Default::default(),
    );
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-fullscreen-bar".into()).is_none()
        )
    });
}
