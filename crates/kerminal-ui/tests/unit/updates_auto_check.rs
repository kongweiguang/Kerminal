//! Regression testing involves automated checks for scheduling, offline candidate protection, duplicate elimination due to notifications of the same version, and projection of top column status in the background.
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
    /// Records the number of notifications delivered in memory, without triggering real desktop pop-ups on the host system.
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
    /// It creates an isolated port that returns a predefined set of checks, facilitating the reproduction of issues related to version checks, offline failures, and upgrades to new versions.
    fn configured(outcomes: Vec<AppResult<Option<UpdateCandidate>>>) -> Self {
        Self {
            availability: UpdateAvailability::Configured,
            checks: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into()),
            hold_checks: None,
        }
    }

    /// The system is configured to block the ports used for in-process checking, ensuring that background processes do not interfere with the front-end UI or installation buttons during the processing phase.
    fn gated(outcomes: Vec<AppResult<Option<UpdateCandidate>>>, gate: Arc<Notify>) -> Self {
        Self {
            availability: UpdateAvailability::Configured,
            checks: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into()),
            hold_checks: Some(gate),
        }
    }

    /// The ports used for construction do not have update sources configured. It is ensured that neither the development version nor the system package construction processes trigger any background polling operations.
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

/// The update icons in the top bar appear only when they are available for operation. They are distinguished by different colors to indicate whether there are any issues or not. These icons will remain unblinking during the 24-hour downtime period.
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

/// Verified that the initial verification and the 24-hour periodic recheck are carried out properly: For systems of the same version, no duplicate notifications should be sent. If the offline recheck fails, the original candidate should be retained silently. For versions higher than this one, additional notifications will be sent.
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

    // No background network requests will be initiated until the startup delay has been resolved.
    app.executor().advance_clock(Duration::from_millis(10));
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 0);

    // 1. Arrival delay: Version 0.4.18 is detected. The update icon in the top bar is illuminated, and a system notification is sent once.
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

    // 2. In the first review cycle, the version remains at 0.4.18. The icon in the top bar will remain visible, but no system notifications will be sent again.
    app.executor().advance_clock(Duration::from_millis(55));
    pump(app);
    assert_eq!(port.checks.load(Ordering::SeqCst), 2);
    assert_eq!(
        notifications_port.calls.load(Ordering::SeqCst),
        1,
        "相同版本周期复检不得重复弹出系统通知"
    );

    // 3. Second review cycle: Encountered an offline network failure. The detected issues related to version 0.4.18 were kept silent, and no error messages were displayed.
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

    // 4. Third review cycle: Release version 0.4.19 from the remote side. Update the top bar notifications, and send another notification once.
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

/// After the automatic check function is disabled, scheduled requests will no longer be triggered. Additionally, builds that do not have a configured update source will never trigger any checks at all.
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

/// It has been verified that the background silent detection is completely decoupled from the foreground state machine.
/// 1. During the background review process, any candidate versions that are found on the page will not be switched to the “Under Review” status. The “Install” button remains accessible, and the icon in the top bar does not flash at all.
/// 2. After the manual inspection fails, the system will still attempt a silent detection process in the background. If the user is offline during this process, the manual error messages will still be retained.
/// 3. When the background silent detection is in progress, if the user clicks on “Check” manually, the system will directly take over the ongoing request without sending any duplicate requests.
/// 4. When switching between Chinese and English as the interface language, the status details, unavailable notifications, and final state restoration actions are updated in real time, with no remnants of the previous language remaining.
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

    // Scenario 1: When the candidate version is v0.4.18, a background review is triggered. During the waiting period for the request to be processed, the application remains updatable and installable. The status of “Checking” does not change.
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

    // Scenario 2: When the user manually checks the status and encounters an offline error, the system attempts a silent recheck. However, this recheck also fails, and the manual error message must remain intact.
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

    // Scenario 3: When the backend performs a silent detection process, if the user clicks on “Check” manually, the system should immediately take over and proceed with the checking process, without re-emitting the fourth request.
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

    // Scenario 4: Switching the interface language (zh-CN ↔ en-US) and implementing the end-to-end recovery action.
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
