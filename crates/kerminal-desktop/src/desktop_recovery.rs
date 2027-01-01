//! Startup recovery window session state machine and user recovery action handlers.
//!
//! @author kongweiguang

use super::*;

/// 只修改协调器阶段，不在持有 RefCell borrow 时打开窗口或派发事件，避免重入借用 panic。
///
/// @author kongweiguang
pub(super) fn set_startup_phase(shared: &UiShared, phase: DesktopStartupPhase) {
    shared.coordinator.borrow_mut().transition(phase);
}

/// 创建恢复会话并异步打开恢复窗口；订阅句柄由 RecoveryWindow 持有，成功切换后 drops 订阅并打破会话引用环。
///
/// @author kongweiguang
pub(super) fn show_recovery_session(
    shared: &UiShared,
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    initial_feedback: Option<StartupRecoveryFeedback>,
    cx: &mut App,
) {
    let session = Rc::new(RefCell::new(RecoverySession {
        shared: shared.clone(),
        context,
        presentation: presentation.clone(),
        window: None,
        generation: 0,
    }));
    let event_session = session.clone();
    let open_task = open_recovery_window(cx, presentation, move |event, cx| {
        handle_recovery_event(&event_session, event, cx);
    });
    let shared = shared.clone();
    cx.spawn(async move |cx| {
        let result = open_task.await;
        cx.update(|cx| match result {
            Ok(window) => {
                session.borrow_mut().window = Some(window);
                if let Some(feedback) = initial_feedback {
                    set_recovery_feedback(&session, feedback, cx);
                }
            }
            Err(error) => {
                record_startup_error(&shared.startup_error, error);
                cx.quit();
            }
        });
    })
    .detach();
}

/// 恢复视图只发出意图；所有可能访问磁盘或启动服务的分支都在这里转入后台任务。
///
/// @author kongweiguang
pub(super) fn handle_recovery_event(
    session: &Rc<RefCell<RecoverySession>>,
    event: StartupRecoveryEvent,
    cx: &mut App,
) {
    match event {
        StartupRecoveryEvent::OpenDirectoryRequested => {
            handle_recovery_open_directory(session, cx);
        }
        StartupRecoveryEvent::ActionRequested(RecoveryAction::Exit) => {
            let shared = session.borrow().shared.clone();
            set_startup_phase(&shared, DesktopStartupPhase::Closing);
            cx.quit();
        }
        StartupRecoveryEvent::ActionRequested(RecoveryAction::OpenDataDirectory) => {
            handle_recovery_open_directory(session, cx);
        }
        StartupRecoveryEvent::ActionRequested(RecoveryAction::CopyDiagnostics) => {}
        StartupRecoveryEvent::ActionRequested(action) => {
            let (shared, context, window, generation, reacquire_primary, instance_id) = {
                let mut session = session.borrow_mut();
                let Some(window) = session.window.clone() else {
                    return;
                };
                if window.busy_state(cx) != Some(StartupRecoveryBusyState::Idle) {
                    return;
                }
                session.generation = session.generation.wrapping_add(1);
                let generation = session.generation;
                let shared = session.shared.clone();
                let reacquire_primary = shared.launch_state.borrow().primary.is_none();
                let instance_id = shared.launch_state.borrow().instance_id.clone();
                (
                    shared,
                    session.context.clone(),
                    window,
                    generation,
                    reacquire_primary,
                    instance_id,
                )
            };
            window.set_busy(busy_state_for(action), cx);
            set_startup_phase(&shared, DesktopStartupPhase::Maintaining);
            let runtime = shared.runtime_handle.clone();
            let logging = shared.logging.clone();
            let task_session = session.clone();
            #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
            let host_list_acceptance = shared.host_list_acceptance;
            let cleanup_queue = shared.launch_state.borrow().cleanup_tasks.clone();
            // 恢复等待使用独立预算，不能提前消耗之后活动工作台的关闭截止时间。
            let cleanup_deadline = TokioInstant::now() + SHUTDOWN_TIMEOUT;
            let (cleanup_receiver, cleanup_gate_id) = spawn_cleanup_gate(
                &shared.runtime_handle,
                cleanup_queue.clone(),
                cleanup_deadline,
            );
            cx.spawn(async move |cx| {
                let cleanup_failure = match cleanup_receiver.await {
                    Ok(failure) => failure,
                    Err(_) => Some(AppError::infrastructure("桌面清理任务未返回结果")),
                };
                if let Some(error) = cleanup_failure.as_ref() {
                    cleanup_queue.record_failure(error.clone());
                }
                cleanup_queue.reap(cleanup_gate_id);
                if let Some(error) = cleanup_failure {
                    cx.update(|cx| {
                        if task_session.borrow().generation == generation {
                            let (context, presentation) = {
                                let session = task_session.borrow();
                                (session.context.clone(), session.presentation.clone())
                            };
                            let message = recovery_error_message(&error, &presentation);
                            apply_recovery_failure(
                                &task_session,
                                context,
                                presentation_with_error(&presentation, &error),
                                message,
                                cx,
                            );
                        }
                    });
                    return;
                }
                let task_runtime = runtime.clone();
                let task = runtime.spawn_blocking(move || {
                    perform_recovery_action(
                        task_runtime.clone(),
                        context,
                        action,
                        logging,
                        reacquire_primary,
                        instance_id,
                        #[cfg(all(
                            feature = "acceptance-metrics",
                            feature = "right-rail-acceptance"
                        ))]
                        host_list_acceptance,
                    )
                });
                let result = task.await;
                cx.update(|cx| {
                    handle_recovery_result(&task_session, generation, result, cx);
                });
            })
            .detach();
        }
    }
}

/// 打开目录也放到后台验证真实目录类型；完成回执只更新固定反馈槽。
///
/// @author kongweiguang
pub(super) fn handle_recovery_open_directory(session: &Rc<RefCell<RecoverySession>>, cx: &mut App) {
    let (runtime, root, generation) = {
        let session = session.borrow();
        (
            session.shared.runtime_handle.clone(),
            session.context.root.as_path().to_path_buf(),
            session.generation,
        )
    };
    let task_session = session.clone();
    let task = open_directory_in_background(&runtime, root);
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            if task_session.borrow().generation != generation {
                return;
            }
            let feedback = match result {
                Ok(Ok(())) => StartupRecoveryFeedback::info(
                    kerminal_ui::locale::text(
                        "已请求系统文件管理器打开数据目录。",
                        "The system file manager was asked to open the data folder.",
                    )
                    .to_string(),
                ),
                Ok(Err(error)) => StartupRecoveryFeedback::error(error.localized()),
                Err(_) => StartupRecoveryFeedback::error(
                    kerminal_ui::locale::text(
                        "目录打开任务意外终止，请重试。",
                        "The folder-open task stopped unexpectedly. Please retry.",
                    )
                    .to_string(),
                ),
            };
            set_recovery_feedback(&task_session, feedback, cx);
        });
    })
    .detach();
}

/// 后台执行一个恢复动作并完成服务装配；此函数绝不在 GPUI 线程调用。
/// 日志守卫检查与动作判断合并为短路条件，保持原有执行顺序。
///
/// @author kongweiguang
pub(super) fn perform_recovery_action(
    runtime: tokio::runtime::Handle,
    context: StartupContext,
    action: RecoveryAction,
    logging: SharedLogGuard,
    reacquire_primary: bool,
    instance_id: String,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_acceptance: bool,
) -> Result<PreparedComposition, Box<RecoveryFailure>> {
    let original_context = context.clone();
    let mut context = context;
    let mut reacquired_primary = None;
    let mut action_instance_id = instance_id.clone();
    let mut switch_instance = false;

    // 所有可能改写原根的动作都先取得监听器；二次实例必须在仓储检查或迁移前拒绝。
    let mutates_original_root = matches!(
        action,
        RecoveryAction::Retry
            | RecoveryAction::ResumeTransaction
            | RecoveryAction::BackupAndInitialize
    );
    if mutates_original_root {
        if action == RecoveryAction::BackupAndInitialize
            && let Err(error) = ensure_no_open_log_guard(&logging)
        {
            return Err(recovery_action_failure(
                &runtime,
                &mut reacquired_primary,
                &original_context,
                None,
                error,
            ));
        }
        if reacquire_primary {
            match acquire_recovery_primary(&runtime, &instance_id) {
                Ok(primary) => reacquired_primary = Some(primary),
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        None,
                        error,
                    ));
                }
            }
        }
    }

    let (context, report) = match action {
        RecoveryAction::Retry | RecoveryAction::ResumeTransaction => {
            let inspection = match context.migration.inspect() {
                Ok(inspection) => inspection,
                Err(error) => {
                    context.recovery_state.read_only_failure = true;
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &context,
                        None,
                        error,
                    ));
                }
            };
            context.recovery_state.read_only_failure = false;
            context.recovery_state.observe_inspection(&inspection);
            if inspection.is_blocked() && !inspection.recovery_pending {
                return Err(recovery_action_failure(
                    &runtime,
                    &mut reacquired_primary,
                    &context,
                    Some(inspection),
                    AppError::conflict("用户数据迁移预检存在阻断项"),
                ));
            }
            context.recovery_state.mutation_attempted = true;
            let report = match bootstrap::run_startup_migration(&context.migration) {
                Ok(report) => report,
                Err(failure) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &context,
                        failure.inspection,
                        failure.error,
                    ));
                }
            };
            (context.clone(), report)
        }
        RecoveryAction::OpenIsolatedWorkspace => {
            let isolated = match context.migration.create_isolated_workspace() {
                Ok(report) => report,
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        original_context.migration.inspect().ok(),
                        error,
                    ));
                }
            };
            let new_instance_id = match single_instance_id(&isolated.isolated_root) {
                Ok(instance_id) => instance_id,
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        None,
                        AppError::infrastructure_with_source("无法计算隔离工作区单实例身份", error),
                    ));
                }
            };
            // 新根监听器必须在装配和开窗前取得；二次实例说明新根已有主实例，不能切换。
            match acquire_recovery_primary(&runtime, &new_instance_id) {
                Ok(primary) => reacquired_primary = Some(primary),
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        None,
                        error,
                    ));
                }
            }
            action_instance_id = new_instance_id;
            switch_instance = true;
            let prepared_migration =
                match bootstrap::prepare_migration_service(&isolated.isolated_root, None) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        return Err(recovery_action_failure(
                            &runtime,
                            &mut reacquired_primary,
                            &original_context,
                            None,
                            error,
                        ));
                    }
                };
            let next_context = StartupContext::new(
                ConfigRoot::from_path(isolated.isolated_root.clone()),
                prepared_migration.service,
                None,
                prepared_migration.host_types,
            );
            (next_context, isolated.migration_report)
        }
        RecoveryAction::BackupAndInitialize => {
            context.recovery_state.backup_attempted = true;
            let backup = match context.migration.backup_and_initialize() {
                Ok(report) => report,
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &context,
                        context.migration.inspect().ok(),
                        error,
                    ));
                }
            };
            // 整根改名后重新绑定同一路径的仓储，保留旧窗口来源与主机 codec 的显式策略。
            let migration = bootstrap::migration_service(
                context.root.as_path(),
                context.legacy_window_state.as_deref(),
                context.host_types.clone(),
            );
            let mut next_context = StartupContext::new(
                context.root.clone(),
                migration,
                context.legacy_window_state.clone(),
                context.host_types.clone(),
            );
            next_context.recovery_state = context.recovery_state.clone();
            next_context.recovery_state.previous_root_backup_name =
                Some(backup.backup_directory_name.clone());
            next_context.recovery_state.mutation_attempted = true;
            next_context.recovery_state.backup_attempted = false;
            (next_context, backup.migration_report)
        }
        RecoveryAction::OpenDataDirectory
        | RecoveryAction::CopyDiagnostics
        | RecoveryAction::Exit => {
            return Err(recovery_action_failure(
                &runtime,
                &mut reacquired_primary,
                &context,
                None,
                AppError::invalid("该恢复动作不需要后台迁移"),
            ));
        }
    };

    let mut prepared = match runtime.block_on(prepare_composition(
        runtime.clone(),
        context.clone(),
        report,
        action_instance_id,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_acceptance,
    )) {
        Ok(prepared) => prepared,
        Err(failure) => {
            if switch_instance {
                return Err(recovery_action_failure(
                    &runtime,
                    &mut reacquired_primary,
                    &original_context,
                    original_context.migration.inspect().ok(),
                    failure.error,
                ));
            }
            return Err(Box::new(RecoveryFailure {
                context: failure.context,
                presentation: failure.presentation,
                error: failure.error,
                pending_primary_cleanup: reacquired_primary.take(),
            }));
        }
    };
    prepared.reacquired_primary = reacquired_primary;
    Ok(prepared)
}

/// 备份前拒绝仍持有旧根日志的 worker；正常恢复态尚未初始化文件日志。
///
/// @author kongweiguang
pub(super) fn ensure_no_open_log_guard(logging: &SharedLogGuard) -> AppResult<()> {
    let guard = logging
        .lock()
        .map_err(|_| AppError::infrastructure("桌面日志状态不可用"))?;
    if guard.is_some() {
        return Err(AppError::conflict(
            "旧工作台日志仍持有数据根，请先完成清理后重试",
        ));
    }
    Ok(())
}

/// 在恢复 worker 中取得监听器；二次实例是明确冲突，不能静默接管其他根。
///
/// @author kongweiguang
pub(super) fn acquire_recovery_primary(
    runtime: &tokio::runtime::Handle,
    instance_id: &str,
) -> AppResult<PrimaryInstance<String>> {
    match acquire_single_instance_on_handle(runtime, instance_id) {
        Ok(SingleApplication::PrimaryInstance(primary)) => Ok(primary),
        Ok(SingleApplication::SecondaryInstance(_)) => Err(AppError::conflict(
            "另一个 Kerminal 实例已占用当前数据根，请先切换到该实例",
        )),
        Err(error) => Err(AppError::infrastructure_with_source(
            "无法恢复单实例监听器",
            error,
        )),
    }
}

/// 清理尚未移交的新监听器，并保留调用方选择的原恢复上下文。
///
/// @author kongweiguang
pub(super) fn recovery_action_failure(
    _runtime: &tokio::runtime::Handle,
    primary: &mut Option<PrimaryInstance<String>>,
    context: &StartupContext,
    inspection: Option<DataMigrationInspection>,
    error: AppError,
) -> Box<RecoveryFailure> {
    let mut context = context.clone();
    context
        .recovery_state
        .observe_error(inspection.as_ref(), &error);
    let presentation = presentation_for_context(&context, inspection, error.clone());
    Box::new(RecoveryFailure {
        context,
        presentation,
        error,
        pending_primary_cleanup: primary.take(),
    })
}

/// 将失败回执中的未移交监听器交给 GPUI owner异步回收，worker 不再 block_on。
///
/// @author kongweiguang
pub(super) fn track_recovery_failure_primary(shared: &UiShared, failure: &mut RecoveryFailure) {
    if let Some(primary) = failure.pending_primary_cleanup.take() {
        track_primary_cleanup(shared, primary, "恢复主实例监听器收尾失败");
    }
}

/// @author kongweiguang
pub(super) fn commit_workbench_instance(
    shared: &UiShared,
    instance_id: &str,
    switch_instance: bool,
) {
    if !switch_instance {
        return;
    }
    let previous = {
        let mut state = shared.launch_state.borrow_mut();
        state.instance_id = instance_id.to_owned();
        state.primary.take()
    };
    let Some(primary) = previous else {
        return;
    };
    track_primary_cleanup(shared, primary, "旧单实例监听器收尾失败");
}

/// 将后台回执应用到当前代次；成功时才关闭恢复窗口，失败时保留窗口和最新上下文。
///
/// @author kongweiguang
pub(super) fn handle_recovery_result(
    session: &Rc<RefCell<RecoverySession>>,
    generation: u64,
    result: Result<Result<PreparedComposition, Box<RecoveryFailure>>, tokio::task::JoinError>,
    cx: &mut App,
) {
    if session.borrow().generation != generation {
        // 旧动作即使已经成功装配也不能静默 drop：其运行时、插件和重取得的监听器仍需按截止时间回收。
        let shared = session.borrow().shared.clone();
        match result {
            Ok(Ok(prepared)) => {
                let task = spawn_prepared_cleanup(prepared, &shared);
                shared.launch_state.borrow_mut().cleanup_tasks.push(task);
            }
            Ok(Err(mut failure)) => track_recovery_failure_primary(&shared, &mut failure),
            Err(_) => {}
        }
        return;
    }
    match result {
        Err(_) => {
            let (context, presentation) = {
                let session = session.borrow();
                (session.context.clone(), session.presentation.clone())
            };
            let error = AppError::infrastructure("恢复后台任务意外终止");
            let message = recovery_error_message(&error, &presentation);
            apply_recovery_failure(
                session,
                context,
                presentation_with_error(&presentation, &error),
                message,
                cx,
            );
        }
        Ok(Err(failure)) => {
            let mut failure = *failure;
            let shared = session.borrow().shared.clone();
            track_recovery_failure_primary(&shared, &mut failure);
            let message = recovery_error_message(&failure.error, &failure.presentation);
            apply_recovery_failure(session, failure.context, failure.presentation, message, cx);
        }
        Ok(Ok(prepared)) => {
            let shared = session.borrow().shared.clone();
            let (previous_context, previous_presentation, switching_instance) = {
                let session = session.borrow();
                let switching_instance =
                    prepared.instance_id != session.shared.launch_state.borrow().instance_id;
                (
                    session.context.clone(),
                    session.presentation.clone(),
                    switching_instance,
                )
            };
            session.borrow_mut().context = prepared.context.clone();
            set_startup_phase(&shared, DesktopStartupPhase::Composing);
            match launch_workbench(prepared, &shared) {
                Err(failure) => {
                    if switching_instance {
                        let message =
                            recovery_error_message(&failure.error, &previous_presentation);
                        apply_recovery_failure(
                            session,
                            previous_context,
                            presentation_with_error(&previous_presentation, &failure.error),
                            message,
                            cx,
                        );
                    } else {
                        let message = recovery_error_message(&failure.error, &failure.presentation);
                        apply_recovery_failure(
                            session,
                            failure.context,
                            failure.presentation,
                            message,
                            cx,
                        );
                    }
                }
                Ok(launch) => {
                    let switch_instance = launch.switch_instance;
                    let context = launch.context.clone();
                    let presentation = launch.presentation.clone();
                    set_startup_phase(&shared, DesktopStartupPhase::Composing);
                    let open_task = open_workbench(launch, &shared, cx);
                    let shared = shared.clone();
                    let session = session.clone();
                    cx.spawn(async move |cx| {
                        let result = open_task.await;
                        cx.update(|cx| match result {
                            Ok(pending) => {
                                complete_workbench_open(
                                    pending,
                                    &shared,
                                    Some(session.clone()),
                                    cx,
                                );
                            }
                            Err(open_error) => {
                                set_startup_phase(&shared, DesktopStartupPhase::Recovering);
                                track_host_cleanup(&shared);
                                let error = AppError::infrastructure("工作台窗口打开失败");
                                if switch_instance {
                                    let message = open_error
                                        .localized_with(previous_presentation.preferred_language);
                                    apply_recovery_failure(
                                        &session,
                                        previous_context,
                                        presentation_with_error(&previous_presentation, &error),
                                        message,
                                        cx,
                                    );
                                } else {
                                    let message =
                                        open_error.localized_with(presentation.preferred_language);
                                    apply_recovery_failure(
                                        &session,
                                        context,
                                        presentation_with_error(&presentation, &error),
                                        message,
                                        cx,
                                    );
                                }
                            }
                        });
                    })
                    .detach();
                }
            }
        }
    }
}

/// 恢复内联错误跟随当前展示的语言偏好，避免中文 AppError 泄漏到英文界面。
///
/// @author kongweiguang
pub(super) fn recovery_error_message(
    error: &AppError,
    presentation: &StartupRecoveryPresentation,
) -> String {
    localized_app_error(error, presentation.preferred_language)
}

/// 失败回执原地更新恢复窗口，绝不留下零窗口或静默崩溃。
///
/// @author kongweiguang
pub(super) fn apply_recovery_failure(
    session: &Rc<RefCell<RecoverySession>>,
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    message: String,
    cx: &mut App,
) {
    let (shared, window) = {
        let mut session = session.borrow_mut();
        session.context = context;
        session.presentation = presentation.clone();
        (session.shared.clone(), session.window.clone())
    };
    set_startup_phase(&shared, DesktopStartupPhase::Recovering);
    if let Some(window) = window {
        window.set_busy(StartupRecoveryBusyState::Idle, cx);
        window.update_presentation(presentation, cx);
        window.set_feedback(Some(StartupRecoveryFeedback::error(message)), cx);
    }
}

/// 更新当前恢复窗口的内联反馈；窗口已经关闭时只保留会话状态，不假装用户已看到消息。
///
/// @author kongweiguang
pub(super) fn set_recovery_feedback(
    session: &Rc<RefCell<RecoverySession>>,
    feedback: StartupRecoveryFeedback,
    cx: &mut App,
) {
    let window = session.borrow().window.clone();
    if let Some(window) = window {
        window.set_feedback(Some(feedback), cx);
    }
}
