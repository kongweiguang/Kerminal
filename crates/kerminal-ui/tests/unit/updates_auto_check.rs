//! 后台静默自动检查调度、离线候选保护、同版本通知去重与顶栏状态投影的回归测试。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use gpui_kit::{AppContext as _, TestAppContext};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor, DownloadedUpdate, DownloadedUpdateId,
    PublicErrorCode, UpdateCandidate, UpdateCandidateId, UpdateInstallResult, UpdatePort,
    UpdateProgress, UpdateService,
    platform::{
        DesktopNotificationService, NotificationPayload, NotificationPort, WindowVisibility,
    },
    preferences::{InterfaceLanguage, settings::DesktopNotificationSettings},
    updates::UpdateAvailability,
};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::{
    AboutUpdateAction, TitlebarUpdateTone, UpdatePanelState, UpdateStatusMessage, UpdatesEvent,
    UpdatesPanel,
};

#[derive(Default)]
struct RecordingNotifications {
    calls: AtomicUsize,
    payloads: Mutex<Vec<NotificationPayload>>,
}

impl NotificationPort for RecordingNotifications {
    /// 在内存记录通知投递次数，不触发宿主系统真实桌面弹窗。
    fn send<'port, 'async_trait>(
        &'port self,
        payload: NotificationPayload,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'async_trait>>
    where
        'port: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.payloads
                .lock()
                .expect("lock notification payloads")
                .push(payload);
            Ok(())
        })
    }
}

struct ScriptedUpdatePort {
    availability: UpdateAvailability,
    checks: AtomicUsize,
    outcomes: Mutex<VecDeque<AppResult<Option<UpdateCandidate>>>>,
    hold_checks: Option<Arc<Notify>>,
}

impl ScriptedUpdatePort {
    /// 构造返回预设检查序列的隔离端口，方便复现同版本复检、离线失败与新版本升级。
    fn configured(outcomes: Vec<AppResult<Option<UpdateCandidate>>>) -> Self {
        Self {
            availability: UpdateAvailability::Configured,
            checks: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into()),
            hold_checks: None,
        }
    }

    /// 构造可人工阻塞在途检查的端口，验证后台静默复检在途期间不干扰前台 UI 与安装按钮。
    fn gated(outcomes: Vec<AppResult<Option<UpdateCandidate>>>, gate: Arc<Notify>) -> Self {
        Self {
            availability: UpdateAvailability::Configured,
            checks: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into()),
            hold_checks: Some(gate),
        }
    }

    /// 构造未配置更新源的端口，验证开发版或系统包构建绝不启动后台轮询。
    fn unavailable() -> Self {
        Self {
            availability: UpdateAvailability::Unavailable {
                reason: "此构建没有有效的更新源或签名公钥",
            },
            checks: AtomicUsize::new(0),
            outcomes: Mutex::new(VecDeque::new()),
            hold_checks: None,
        }
    }
}

#[async_trait]
impl UpdatePort for ScriptedUpdatePort {
    fn availability(&self) -> UpdateAvailability {
        self.availability
    }

    async fn check(&self, cancel: CancellationToken) -> AppResult<Option<UpdateCandidate>> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.hold_checks {
            tokio::select! {
                _ = cancel.cancelled() => return Err(AppError::cancelled("检查已取消")),
                _ = gate.notified() => {}
            }
        }
        self.outcomes
            .lock()
            .expect("lock scripted outcomes")
            .pop_front()
            .unwrap_or(Ok(None))
    }

    async fn download(
        &self,
        _: UpdateCandidateId,
        _: CancellationToken,
        _: watch::Sender<UpdateProgress>,
    ) -> AppResult<DownloadedUpdate> {
        Err(AppError::unsupported("自动检查测试不触发下载"))
    }

    async fn install(&self, _: DownloadedUpdateId) -> UpdateInstallResult {
        UpdateInstallResult::NotStarted(AppError::unsupported("自动检查测试不触发安装"))
    }

    async fn discard(&self, _: DownloadedUpdateId) -> AppResult<()> {
        Ok(())
    }
}

fn candidate(version: &str) -> UpdateCandidate {
    UpdateCandidate {
        id: UpdateCandidateId::new(),
        version: version.to_owned(),
        notes: Some("Release notes".to_owned()),
        published_at: None,
    }
}

/// 顶栏更新图标仅在可操作状态按需出现，区分强调色与错误色，并在 24 小时后台刷新期间保持不闪烁。
///
/// @author kongweiguang
#[gpui_kit::test]
fn titlebar_indicator_is_on_demand_and_maps_all_lifecycle_tones(app: &mut TestAppContext) {
    app.update(crate::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolated runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let service = UpdateService::new(Arc::new(ScriptedUpdatePort::configured(Vec::new())));
    let panel = app.new(|_| UpdatesPanel::new(Some(service), executor));

    app.update(|cx| {
        panel.update(cx, |panel, _| {
            assert!(panel.titlebar_indicator().is_none());

            panel.state = UpdatePanelState::NoUpdate;
            assert!(panel.titlebar_indicator().is_none());

            panel.state = UpdatePanelState::Checking;
            assert!(panel.titlebar_indicator().is_none());

            panel.state = UpdatePanelState::Available(candidate("0.4.18"));
            let available = panel
                .titlebar_indicator()
                .expect("available shows indicator");
            assert_eq!(available.tone, TitlebarUpdateTone::Accent);
            assert!(available.tooltip.contains("v0.4.18"));

            panel.status = Some(UpdateStatusMessage::OperationError(
                PublicErrorCode::Infrastructure,
            ));
            let download_failed = panel
                .titlebar_indicator()
                .expect("download failure shows error indicator");
            assert_eq!(download_failed.tone, TitlebarUpdateTone::Error);
            panel.status = None;

            panel.state = UpdatePanelState::Downloading(candidate("0.4.18"));
            panel.progress = UpdateProgress {
                received_bytes: 50,
                total_bytes: Some(100),
            };
            let downloading = panel
                .titlebar_indicator()
                .expect("downloading shows progress indicator");
            assert_eq!(downloading.tone, TitlebarUpdateTone::Accent);
            assert!(downloading.tooltip.contains("50%"));

            let downloaded = DownloadedUpdate {
                id: DownloadedUpdateId::new(),
                version: "0.4.18".to_owned(),
            };
            panel.state = UpdatePanelState::ReadyToInstall(downloaded.clone());
            let ready = panel.titlebar_indicator().expect("ready shows indicator");
            assert_eq!(ready.tone, TitlebarUpdateTone::Accent);

            panel.state = UpdatePanelState::Discarding(downloaded.clone());
            assert!(panel.titlebar_indicator().is_none());

            panel.state = UpdatePanelState::StoppedUpdateFailed {
                update: downloaded,
                can_retry: true,
            };
            let failed = panel
                .titlebar_indicator()
                .expect("stopped failure shows error indicator");
            assert_eq!(failed.tone, TitlebarUpdateTone::Error);
        });
    });
}

/// 验证启动延迟首检与 24 小时周期复检：同版本不重复弹系统通知、离线复检失败静默保留原候选、更高版本重新通知。
///
/// @author kongweiguang
#[gpui_kit::test]
fn automatic_check_runs_on_schedule_dedupes_notifications_and_preserves_candidate_offline(
    app: &mut TestAppContext,
) {
    app.update(crate::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolated runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let notifications_port = Arc::new(RecordingNotifications::default());
    let notifications = Arc::new(DesktopNotificationService::new(
        notifications_port.clone(),
        DesktopNotificationSettings {
            enabled: true,
            background_only: false,
            ..DesktopNotificationSettings::default()
        },
    ));
    notifications
        .set_window_visibility(WindowVisibility::Hidden)
        .expect("set notification visibility");

    let port = Arc::new(ScriptedUpdatePort::configured(vec![
        Ok(Some(candidate("0.4.18"))),
        Ok(Some(candidate("0.4.18"))),
        Err(AppError::infrastructure("模拟离线网络故障")),
        Ok(Some(candidate("0.4.19"))),
    ]));
    let service = UpdateService::new(port.clone());
    let panel =
        app.new(|_| UpdatesPanel::with_notifications(Some(service), executor, Some(notifications)));

    let pump = |app: &TestAppContext| {
        for _ in 0..6 {
            app.executor().run_until_parked();
            runtime.block_on(tokio::task::yield_now());
        }
        app.executor().run_until_parked();
    };

    app.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.auto_check_startup_delay = Duration::from_millis(20);
            panel.auto_check_interval = Duration::from_millis(50);
            panel.set_auto_check_enabled(true, cx);
        });
    });

    // 启动延迟尚未到达前不发起任何后台网络请求。
    app.executor().advance_clock(Duration::from_millis(10));
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 0);

    // 1. 到达启动延迟：发现 0.4.18，点亮顶栏更新图标并发送 1 次系统通知。
    app.executor().advance_clock(Duration::from_millis(15));
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 1);
    assert_eq!(notifications_port.calls.load(Ordering::SeqCst), 1);
    app.read(|cx| {
        let indicator = panel
            .read(cx)
            .titlebar_indicator()
            .expect("0.4.18 indicator visible");
        assert!(indicator.tooltip.contains("v0.4.18"));
    });

    // 2. 第一个复检周期：远端仍为 0.4.18，保持顶栏图标但不重复发送系统通知。
    app.executor().advance_clock(Duration::from_millis(55));
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 2);
    assert_eq!(
        notifications_port.calls.load(Ordering::SeqCst),
        1,
        "相同版本周期复检不得重复弹出系统通知"
    );

    // 3. 第二个复检周期：遭遇离线网络故障，静默保留已发现的 0.4.18 且不展示错误状态。
    app.executor().advance_clock(Duration::from_millis(55));
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 3);
    app.read(|cx| {
        let panel = panel.read(cx);
        assert!(!panel.has_error_status());
        assert!(panel.status.is_none());
        let indicator = panel
            .titlebar_indicator()
            .expect("offline background refresh must preserve known candidate");
        assert_eq!(indicator.tone, TitlebarUpdateTone::Accent);
        assert!(indicator.tooltip.contains("v0.4.18"));
    });

    // 4. 第三个复检周期：远端发布更高版本 0.4.19，更新顶栏提示并再次发送 1 次通知。
    app.executor().advance_clock(Duration::from_millis(55));
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 4);
    assert_eq!(notifications_port.calls.load(Ordering::SeqCst), 2);
    app.read(|cx| {
        let indicator = panel
            .read(cx)
            .titlebar_indicator()
            .expect("0.4.19 indicator visible");
        assert!(indicator.tooltip.contains("v0.4.19"));
    });
}

/// 关闭自动检查开关后不再触发定时请求，且未配置更新源的构建绝不发起检查。
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabling_auto_check_or_unconfigured_updater_suppresses_background_checks(
    app: &mut TestAppContext,
) {
    app.update(crate::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolated runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());

    let configured_port = Arc::new(ScriptedUpdatePort::configured(vec![Ok(Some(candidate(
        "0.4.18",
    )))]));
    let configured_panel = app.new(|_| {
        UpdatesPanel::new(
            Some(UpdateService::new(configured_port.clone())),
            executor.clone(),
        )
    });
    let unavailable_port = Arc::new(ScriptedUpdatePort::unavailable());
    let unavailable_panel = app
        .new(|_| UpdatesPanel::new(Some(UpdateService::new(unavailable_port.clone())), executor));

    app.update(|cx| {
        configured_panel.update(cx, |panel, cx| {
            panel.auto_check_startup_delay = Duration::from_millis(20);
            panel.auto_check_interval = Duration::from_millis(40);
            panel.set_auto_check_enabled(true, cx);
            panel.set_auto_check_enabled(false, cx);
            assert!(!panel.auto_check_enabled);
        });
        unavailable_panel.update(cx, |panel, cx| {
            panel.auto_check_startup_delay = Duration::from_millis(10);
            panel.auto_check_interval = Duration::from_millis(20);
            panel.set_auto_check_enabled(true, cx);
        });
    });

    app.executor().advance_clock(Duration::from_millis(100));
    for _ in 0..4 {
        app.executor().run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    assert_eq!(configured_port.checks.load(Ordering::SeqCst), 0);
    assert_eq!(unavailable_port.checks.load(Ordering::SeqCst), 0);
}

/// 验证后台静默探测与前台状态机完全解耦：
/// 1. 后台复检在途期间，关于页已发现的候选版本绝不翻转为「检查中」，「安装」按钮保持可点、顶栏图标零闪烁；
/// 2. 手动检查失败后，后台静默探测遭遇离线绝不抹掉用户的手动错误提示；
/// 3. 后台静默探测在途时用户点击手动「检查」，直接原地接管同一在途请求而不发重复请求；
/// 4. 界面语言在中英文间切换时，更新状态详情、不可用提示与终态恢复动作实时响应无旧语言残留。
///
/// @author kongweiguang
#[gpui_kit::test]
fn silent_auto_check_never_hijacks_foreground_ui_and_locales_switch_dynamically(
    app: &mut TestAppContext,
) {
    app.update(crate::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolated runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());

    let gate = Arc::new(Notify::new());
    let port = Arc::new(ScriptedUpdatePort::gated(
        vec![
            Ok(Some(candidate("0.4.19"))),
            Err(AppError::infrastructure("离线")),
            Ok(Some(candidate("0.4.20"))),
        ],
        gate.clone(),
    ));
    let panel =
        app.new(|_| UpdatesPanel::new(Some(UpdateService::new(port.clone())), executor.clone()));

    let pump = |app: &TestAppContext| {
        for _ in 0..6 {
            app.executor().run_until_parked();
            runtime.block_on(tokio::task::yield_now());
        }
        app.executor().run_until_parked();
    };

    // 场景 1：已有 v0.4.18 候选时触发后台复检，请求挂起在途期间前台仍保持可更新/可安装，不翻转 Checking。
    app.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.auto_check_enabled = true;
            panel.state = UpdatePanelState::Available(candidate("0.4.18"));
            panel.trigger_automatic_check(cx);
        });
    });
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 1);
    app.read(|cx| {
        let panel_ref = panel.read(cx);
        let projection = panel_ref.settings_projection();
        assert!(
            !projection.checking && projection.available && projection.can_install,
            "后台静默复检在途期间不得禁用关于页「安装」按钮或翻转为检查中"
        );
        let indicator = panel_ref
            .titlebar_indicator()
            .expect("顶栏图标在后台复检在途期间保持可见");
        assert!(indicator.tooltip.contains("v0.4.18"));
    });
    gate.notify_one();
    pump(app);
    app.read(|cx| {
        assert!(
            panel
                .read(cx)
                .titlebar_indicator()
                .expect("升级到 0.4.19")
                .tooltip
                .contains("v0.4.19")
        );
    });

    // 场景 2：用户手动检查遇到离线错误后，后台静默复检再次离线失败，不得抹掉手动错误提示。
    app.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.state = UpdatePanelState::Idle;
            panel.status = Some(UpdateStatusMessage::OperationError(
                PublicErrorCode::Timeout,
            ));
            panel.trigger_automatic_check(cx);
        });
    });
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 2);
    app.read(|cx| {
        let projection = panel.read(cx).settings_projection();
        assert!(
            !projection.checking && projection.failed,
            "后台探测在途时不得把手动错误页混显为检查中"
        );
    });
    gate.notify_one();
    pump(app);
    app.read(|cx| {
        let projection = panel.read(cx).settings_projection();
        assert!(
            projection.failed,
            "后台离线探测失败后必须保留此前的手动检查错误现场"
        );
    });

    // 场景 3：后台静默探测在途时用户点击手动「检查」，应原地接管为前台 Checking 且不重复发起第 4 次请求。
    app.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.trigger_automatic_check(cx);
        });
    });
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 3);
    app.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.check_for_updates(cx);
        });
    });
    pump(app);
    assert_eq!(
        port.checks.load(Ordering::SeqCst),
        3,
        "接管在途后台探测不得重复发起网络请求"
    );
    app.read(|cx| {
        assert!(panel.read(cx).settings_projection().checking);
    });
    gate.notify_one();
    pump(app);
    app.read(|cx| {
        assert!(
            panel
                .read(cx)
                .titlebar_indicator()
                .expect("接管完成后更新为 0.4.20")
                .tooltip
                .contains("v0.4.20")
        );
    });

    // 场景 4：切换界面语言（zh-CN ↔ en-US）与安装终态恢复动作闭环。
    let unavailable_panel = app.new(|_| {
        UpdatesPanel::new(
            Some(UpdateService::new(Arc::new(
                ScriptedUpdatePort::unavailable(),
            ))),
            executor,
        )
    });
    let emitted = Arc::new(Mutex::new(Vec::<UpdatesEvent>::new()));
    let emitted_listener = emitted.clone();
    app.update(|cx| {
        cx.subscribe(&panel, move |_, event, _| {
            emitted_listener
                .lock()
                .expect("lock emitted events")
                .push(event.clone());
        })
        .detach();

        crate::locale::apply_interface_language(InterfaceLanguage::ZhCn, "zh-CN");
        assert!(
            unavailable_panel
                .read(cx)
                .settings_projection()
                .detail
                .contains("更新源或签名公钥")
        );
        crate::locale::apply_interface_language(InterfaceLanguage::EnUs, "en-US");
        assert!(
            unavailable_panel
                .read(cx)
                .settings_projection()
                .detail
                .contains("update feed or signing key"),
            "切换语言后不可用原因必须立即按新语言投影，无旧语言缓存残留"
        );

        let update_id = DownloadedUpdateId::new();
        panel.update(cx, |panel, cx| {
            panel.state = UpdatePanelState::Installing(DownloadedUpdate {
                id: update_id,
                version: "0.4.20".to_owned(),
            });
            panel.finish_host_install(
                update_id,
                UpdateInstallResult::FailedNoEffect(AppError::infrastructure("安装器未就绪")),
                cx,
            );
            let en_proj = panel.settings_projection();
            assert!(en_proj.can_retry_install && en_proj.can_exit_app);
            assert!(en_proj.detail.contains("Application services are stopped"));

            crate::locale::apply_interface_language(InterfaceLanguage::ZhCn, "zh-CN");
            let zh_proj = panel.settings_projection();
            assert!(zh_proj.detail.contains("应用后台服务已停止"));

            panel.settings_action(AboutUpdateAction::ExitAfterFailure, cx);
            panel.settings_action(AboutUpdateAction::RetryInstall, cx);
        });
    });

    let events = emitted.lock().expect("read emitted events");
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        UpdatesEvent::ExitAfterUpdateFailure { .. }
    ));
    assert!(matches!(
        events[1],
        UpdatesEvent::RetryInstallRequested { .. }
    ));
}
