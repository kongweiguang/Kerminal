//! Workbench window creation, activation handshake, and host command projection.
//!
//! @author kongweiguang

use super::*;

/// Open the workbench asynchronously in an already running GPUI loop; creates no Application and performs no migration or blocking service assembly.
///
/// @author kongweiguang
pub(super) fn open_workbench(
    launch: WorkbenchLaunch,
    shared: &UiShared,
    cx: &mut App,
) -> gpui_kit::Task<Result<PendingWorkbenchOpen, RecoveryOpenError>> {
    let WorkbenchLaunch {
        context,
        instance_id,
        switch_instance,
        report,
        services,
        mcp_startup,
        host_sender,
        runtime_handle,
        window_state_repository,
        window_state_load,
        startup_plugins,
        builtin_plugins_only,
        presentation,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_telemetry,
    } = launch;
    let startup_error = shared.startup_error.clone();
    let _ = &startup_error;
    #[cfg(target_os = "macos")]
    let reopen_window_handle = shared.reopen_window_handle.clone();
    #[cfg(target_os = "macos")]
    let macos_quit_root = shared.macos_quit_root.clone();

    #[cfg(feature = "acceptance-metrics")]
    let window_title =
        acceptance_metrics::diagnostic_window_title().unwrap_or_else(|| "Kerminal".to_owned());
    #[cfg(not(feature = "acceptance-metrics"))]
    let window_title = "Kerminal";
    let desktop_windows = Rc::new(RefCell::new(DesktopWindows {
        coordinator: Rc::new(RefCell::new(WindowCoordinator::default())),
        primary: None,
        secondary: BTreeMap::new(),
        pending_quit: None,
    }));
    let window_options = WindowOptions {
        window_background: WindowBackgroundAppearance::Opaque,
        window_bounds: restored_window_bounds(&window_state_load, cx)
            .or_else(|| first_run_window_bounds(cx)),
        titlebar: Some(kerminal_title_bar_options(window_title)),
        #[cfg(target_os = "linux")]
        window_decorations: Some(WindowDecorations::Client),
        ..TitleBar::window_options()
    };
    let pending_context = context.clone();
    let pending_presentation = presentation.clone();
    let shared_for_window = shared.clone();
    let opened = gpui_kit::open_window(window_options, cx, move |window, cx| {
        let root = cx.new(|cx| RootView::new(services.clone(), window, cx));
        root.update(cx, |root, _| {
            root.set_window_coordinator(desktop_windows.borrow().coordinator.clone())
        });
        desktop_windows.borrow_mut().primary = Some((root.downgrade(), window.window_handle()));
        // Performance drivers run only under an explicit report env var, reusing the formal instance and shared executor.
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        if let Err(error) = plugin_performance_acceptance::install(
            services.clone(),
            root.clone(),
            host_list_telemetry.clone(),
            window,
            cx,
        ) {
            record_startup_error(&startup_error, error.public_message().to_owned());
            cx.quit();
            return root;
        }
        // Restart acceptance reuses the normal main entry and HostCoordinator; no task is set up outside the explicit isolated env vars.
        #[cfg(all(windows, feature = "right-rail-acceptance"))]
        if let Err(error) = plugin_restart_acceptance::install(
            services.clone(),
            root.clone(),
            window,
            cx,
            startup_plugins.clone(),
        ) {
            record_startup_error(&startup_error, error.public_message().to_owned());
            cx.quit();
            return root;
        }
        // Resume listening after the first frame so the window stays interactive when workspace sync is slow.
        let mcp_root = root.downgrade();
        window.on_next_frame(move |_, app| {
            app.spawn(async move |app| {
                if let Err(error) = mcp_startup.await {
                    tracing::warn!(
                        event = "MCP_RUNTIME_RESTORE_FAILED",
                        code = error.public_code().as_str(),
                    );
                }
                let _ = mcp_root.update(app, |root, cx| root.refresh_mcp_runtime(cx));
            })
            .detach();
        });
        // Only the real first frame in normal plugin mode commits the health marker; recovery windows and built-in mode never write .boot.toml.
        if !builtin_plugins_only {
            let boot = startup_plugins.clone();
            let executor = services.executor.clone();
            window.on_next_frame(move |_, app| {
                app.spawn(async move |_| {
                    let result = executor
                        .run(move |_| async move {
                            tokio::task::spawn_blocking(move || {
                                boot.store
                                    .mark_boot_phase(
                                        &boot.snapshot.boot_id,
                                        kerminal_domain::plugins::PluginBootPhase::FirstFrame,
                                    )
                                    .map_err(|source| {
                                        AppError::infrastructure_with_source(
                                            "插件首帧标记失败",
                                            source,
                                        )
                                    })
                            })
                            .await
                            .map_err(|source| {
                                AppError::infrastructure_with_source("插件首帧标记任务失败", source)
                            })??;
                            Ok(())
                        })
                        .await;
                    if let Err(error) = result {
                        tracing::error!(
                            event = "PLUGIN_FIRST_FRAME_COMMIT_FAILED",
                            code = error.public_code().as_str()
                        );
                    }
                })
                .detach();
            });
        }
        #[cfg(target_os = "macos")]
        {
            *reopen_window_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(window.window_handle());
            *macos_quit_root.borrow_mut() = Some(root.downgrade());

            install_macos_menus(desktop_windows.clone(), root.clone(), cx);
        }
        #[cfg(feature = "acceptance-metrics")]
        match acceptance_metrics::install(window, cx, services.executor.clone()) {
            Ok(acceptance_metrics::InstallDisposition::Disabled) => {}
            Ok(acceptance_metrics::InstallDisposition::Scheduled) => {
                tracing::info!(event = "ACCEPTANCE_METRICS_SCHEDULED");
            }
            Err(error) => {
                let reason = match error {
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidEnableValue => {
                            "invalid_enable_value"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::MissingDuration => {
                            "missing_duration"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidDuration => {
                            "invalid_duration"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::DurationOutOfRange => {
                            "duration_out_of_range"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidWarmupDuration => {
                            "invalid_warmup_duration"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::WarmupDurationOutOfRange => {
                            "warmup_duration_out_of_range"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::MissingOutput => {
                            "missing_output"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::OutputMustBeAbsoluteFile => {
                            "output_must_be_absolute_file"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidTextEnvironmentValue => {
                            "invalid_text_environment_value"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidLabel => {
                            "invalid_label"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidExpectedSessionCount => {
                            "expected_session_count_must_be_1_10_or_50"
                        }
                    };
                tracing::warn!(
                    event = "ACCEPTANCE_METRICS_CONFIGURATION_REJECTED",
                    reason = reason,
                );
            }
        }
        let window_state_binding = root.update(cx, |root_view, root_cx| {
            WindowStateBinding::install(
                root_view,
                window,
                services.executor.clone(),
                window_state_repository.clone(),
                window_state_load.clone(),
                services.notifications.clone(),
                root_cx,
            )
        });
        let window_state_handle = window_state_binding.handle();
        cx.set_global(window_state_binding);
        register_workbench_activation_target(&shared_for_window, &root, window.window_handle(), cx);
        let completion_signal = host_sender.clone();
        let routing_windows = desktop_windows.clone();
        let routing_services = services.clone();
        let primary_handle = window.window_handle();
        let completion_subscription = cx.subscribe(&root, move |root_entity, event, app| {
            let event = event.clone();
            match &event {
                RootViewEvent::OpenNewWindow => {
                    open_secondary_window(
                        routing_windows.clone(),
                        routing_services.clone(),
                        root_entity.clone(),
                        primary_handle,
                        None,
                        app,
                    );
                    return;
                }
                RootViewEvent::DetachTabToNewWindow(transfer) => {
                    open_secondary_window(
                        routing_windows.clone(),
                        routing_services.clone(),
                        root_entity.clone(),
                        primary_handle,
                        Some(transfer.clone()),
                        app,
                    );
                    return;
                }
                RootViewEvent::PreferencesCommitted => {
                    broadcast_peer_window_sync(&routing_windows, primary_handle, true, app);
                    return;
                }
                RootViewEvent::HostDirectoryCommitted => {
                    broadcast_peer_window_sync(&routing_windows, primary_handle, false, app);
                    return;
                }
                RootViewEvent::CoordinateGlobalQuit { intent, .. } => {
                    begin_global_window_close(routing_windows.clone(), intent.clone(), app);
                    return;
                }
                RootViewEvent::QuitReady { .. }
                | RootViewEvent::InstallReady { .. }
                | RootViewEvent::RetryInstallReady { .. } => {}
                _ => {
                    tracing::warn!(event = "PRIMARY_UNEXPECTED_WINDOW_EVENT");
                    return;
                }
            }
            let Some((command, deadline)) = try_host_command_from_root_event(&event) else {
                return;
            };
            let should_flush_window_state =
                !matches!(&event, RootViewEvent::RetryInstallReady { .. });
            let root_entity = root_entity.clone();
            let request_sender = completion_signal.clone();
            // Each event holds an independent handle so the flush future borrowed by the subscription callback cannot escape to the runtime.
            let flush_handle = window_state_handle.clone();
            if should_flush_window_state {
                root_entity.update(app, |root, cx| flush_handle.capture_navigation(root, cx));
            }
            let flush_receipt = should_flush_window_state.then(|| {
                spawn_window_state_flush(
                    runtime_handle.clone(),
                    async move { flush_handle.flush().await },
                    deadline,
                )
            });
            app.spawn(async move |app| {
                if let Some(flush_receipt) = flush_receipt {
                    let failure_message = match flush_receipt.await {
                        Ok(message) => message,
                        Err(_) => Some(
                            "关闭前窗口状态保存任务意外终止；将保留原状态并继续关闭。".to_owned(),
                        ),
                    };
                    if let Some(message) = failure_message {
                        app.update(|app| {
                            root_entity.update(app, |root, cx| {
                                root.report_host_status(message, cx);
                            });
                        });
                    }
                }
                let response = request_sender.submit(command).await;
                if response.is_ok() {
                    tracing::info!(event = "DESKTOP_HOST_RESPONSE_RECEIVED");
                }
                app.update(|app| {
                    apply_host_response(root_entity, event, response, app);
                });
            })
            .detach();
        });
        completion_subscription.detach();
        let tray_owner_installed =
            match platform_lifecycle::install(cx, root.clone(), window.window_handle()) {
                Ok(receipt) => {
                    let event = match receipt.availability {
                        kerminal_application::platform::PlatformAvailability::Available => {
                            "NATIVE_TRAY_SETUP_FINISHED"
                        }
                        kerminal_application::platform::PlatformAvailability::Conditional {
                            ..
                        } => "NATIVE_TRAY_CONDITIONAL",
                        kerminal_application::platform::PlatformAvailability::Unsupported {
                            ..
                        } => "NATIVE_TRAY_UNSUPPORTED",
                    };
                    tracing::info!(event = event);
                    receipt.owner_installed
                }
                Err(error) => {
                    if let Some(raw_os_error) = source_raw_os_error(&error) {
                        tracing::warn!(
                            event = "NATIVE_TRAY_INSTALL_FAILED",
                            code = error.public_code().as_str(),
                            raw_os_error,
                        );
                    } else {
                        tracing::warn!(
                            event = "NATIVE_TRAY_INSTALL_FAILED",
                            code = error.public_code().as_str(),
                        );
                    }
                    false
                }
            };
        root.update(cx, |root_view, root_cx| {
            root_view.set_tray_owner_installed(tray_owner_installed, root_cx);
        });
        root
    });
    let log_state = shared.logging.clone();
    let runtime_handle = shared.runtime_handle.clone();
    cx.spawn(async move |_| {
        let (window, _) = opened.await.map_err(|_| {
            RecoveryOpenError::from_zh("无法打开 Kerminal 主窗口，请重试。".to_owned())
        })?;
        let root = pending_context.root.clone();
        let logging_task = runtime_handle.spawn_blocking(move || {
            let _ = report;
            let _tracing_ready = initialize_logging_once(root.as_path(), &log_state);
        });
        Ok(PendingWorkbenchOpen {
            _window: window,
            context: pending_context,
            presentation: pending_presentation,
            instance_id,
            switch_instance,
            logging_task,
        })
    })
}

/// Wait for the log initialization receipt; log failure only degrades diagnostic output, and the workbench still commits the instance and closes the recovery window.
///
/// @author kongweiguang
pub(super) fn complete_workbench_open(
    pending: PendingWorkbenchOpen,
    shared: &UiShared,
    recovery: Option<Rc<RefCell<RecoverySession>>>,
    cx: &mut App,
) {
    let shared = shared.clone();
    cx.spawn(async move |cx| {
        let PendingWorkbenchOpen {
            _window,
            context,
            presentation,
            instance_id,
            switch_instance,
            logging_task,
        } = pending;
        let logging_result = logging_task.await;
        cx.update(|cx| {
            if logging_result.is_err() {
                // JoinError contains no user data that can be safely logged; write directly to stderr and never close the workbench because of it.
                eprintln!("Kerminal 启动日志任务意外终止，工作台继续运行。");
            }
            commit_workbench_instance(&shared, &instance_id, switch_instance);
            if let Some(session) = recovery {
                session.borrow_mut().context = context;
                session.borrow_mut().presentation = presentation;
                let window = session.borrow_mut().window.take();
                if let Some(window) = window {
                    window.close(cx);
                }
            }
            set_startup_phase(&shared, DesktopStartupPhase::Running);
        });
    })
    .detach();
}

/// Explicit acceptance instances use a process-unique Windows identity to avoid inheriting the launch host's AppUserModelID,
/// so window location, input-interference detection, and taskbar grouping can distinguish acceptance windows from host windows.
/// Only a valid acceptance title enables this path; the buffer stays valid during the synchronous system call.
///
/// @author kongweiguang
#[cfg(all(target_os = "windows", feature = "acceptance-metrics"))]
pub(super) fn set_diagnostic_process_identity() {
    if acceptance_metrics::diagnostic_window_title().is_none() {
        return;
    }
    let identity = format!("{APPLICATION_ID}.acceptance.{}", std::process::id())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // SAFETY: The API only reads a NUL-terminated UTF-16 string during the call and retains no pointer; it only sets the current process identity without modifying system config.
    let result = unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(identity.as_ptr())
    };
    if result < 0 {
        tracing::warn!(
            event = "ACCEPTANCE_WINDOW_IDENTITY_FAILED",
            hresult = result
        );
    }
}

/// Exit, install, and extension restart all reuse the absolute deadline Root set when closing plugins; no second budget is allocated.
///
/// @author kongweiguang
pub(super) fn try_host_command_from_root_event(
    event: &RootViewEvent,
) -> Option<(HostCommand, TokioInstant)> {
    let deadline = TokioInstant::from_std(match event {
        RootViewEvent::QuitReady { deadline, .. }
        | RootViewEvent::InstallReady { deadline, .. }
        | RootViewEvent::RetryInstallReady { deadline, .. } => *deadline,
        _ => return None,
    });
    let command = match event {
        RootViewEvent::QuitReady {
            intent: kerminal_ui::QuitIntent::RestartForExtensions,
            ..
        } => HostCommand::Restart { deadline },
        RootViewEvent::QuitReady { intent, .. } => HostCommand::Quit {
            intent: intent.clone(),
            deadline,
        },
        RootViewEvent::InstallReady {
            update_id, version, ..
        } => HostCommand::Install {
            update_id: *update_id,
            version: version.clone(),
            deadline,
            retry: false,
        },
        RootViewEvent::RetryInstallReady {
            update_id, version, ..
        } => HostCommand::Install {
            update_id: *update_id,
            version: version.clone(),
            deadline,
            retry: true,
        },
        _ => return None,
    };
    Some((command, deadline))
}

/// Run the Tokio timer and window persistence waits on the shared runtime; GPUI only receives runtime-free oneshot receipts.
pub(super) fn spawn_window_state_flush<Flush>(
    runtime: tokio::runtime::Handle,
    flush: Flush,
    host_deadline: TokioInstant,
) -> oneshot::Receiver<Option<String>>
where
    Flush: Future<Output = kerminal_application::AppResult<()>> + Send + 'static,
{
    let (sender, receiver) = oneshot::channel();
    runtime.spawn(async move {
        let flush_deadline = host_deadline.min(TokioInstant::now() + WINDOW_STATE_FLUSH_TIMEOUT);
        let failure_message = match tokio::time::timeout_at(flush_deadline, flush).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.public_message().to_owned()),
            Err(_) => Some("关闭前保存窗口位置超时；将保留原状态并继续关闭。".to_owned()),
        };
        let _ = sender.send(failure_message);
    });
    receiver
}

/// Second launches, Dock reopen, and external URLs may wake hidden or background windows; restore visibility first, then activate the window and app together.
///
/// @author kongweiguang
pub(super) fn show_and_activate_window(window: &gpui_kit::Window, app: &App) -> bool {
    if window.supports_visibility_control() && window.set_window_visibility(true).is_err() {
        return false;
    }
    window.activate_window();
    app.activate(true);
    true
}
