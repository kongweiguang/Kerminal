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
    UpdateCandidate, UpdateCandidateId, UpdateInstallResult, UpdatePort, UpdateProgress,
    UpdateService,
    platform::{
        DesktopNotificationService, NotificationPayload, NotificationPort, WindowVisibility,
    },
    preferences::settings::DesktopNotificationSettings,
    updates::UpdateAvailability,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{TitlebarUpdateTone, UpdatePanelState, UpdatesPanel};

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
}

impl ScriptedUpdatePort {
    /// 构造返回预设检查序列的隔离端口，方便复现同版本复检、离线失败与新版本升级。
    fn configured(outcomes: Vec<AppResult<Option<UpdateCandidate>>>) -> Self {
        Self {
            availability: UpdateAvailability::Configured,
            checks: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into()),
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
        }
    }
}

#[async_trait]
impl UpdatePort for ScriptedUpdatePort {
    fn availability(&self) -> UpdateAvailability {
        self.availability
    }

    async fn check(&self, _: CancellationToken) -> AppResult<Option<UpdateCandidate>> {
        self.checks.fetch_add(1, Ordering::SeqCst);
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

            // 后台 24 小时复检期间若已有候选版本，顶栏图标应保持可见不闪烁。
            panel.retained_available_during_auto_check = Some(candidate("0.4.18"));
            let retained = panel
                .titlebar_indicator()
                .expect("retained candidate keeps titlebar button visible during background check");
            assert_eq!(retained.tone, TitlebarUpdateTone::Accent);
            assert!(retained.tooltip.contains("v0.4.18"));
            panel.retained_available_during_auto_check = None;

            panel.state = UpdatePanelState::Available(candidate("0.4.18"));
            let available = panel
                .titlebar_indicator()
                .expect("available shows indicator");
            assert_eq!(available.tone, TitlebarUpdateTone::Accent);
            assert!(available.tooltip.contains("v0.4.18"));

            panel.status_is_error = true;
            let download_failed = panel
                .titlebar_indicator()
                .expect("download failure shows error indicator");
            assert_eq!(download_failed.tone, TitlebarUpdateTone::Error);
            panel.status_is_error = false;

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
        assert!(!panel.status_is_error);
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
