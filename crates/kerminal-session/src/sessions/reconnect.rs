//! Session auto-reconnection monitoring, backoff scheduling, and explicit reconnection/restart recovery.
//!
//! @author kongweiguang

use super::*;

impl SessionManager {
    /// First, copy the live owner, then cancel the supervisor. The synchronization of the registry lock does not involve any asynchronous waits.
    ///
    /// @author kongweiguang
    pub(super) async fn update_auto_reconnect_setting(&self, enabled: bool) -> AppResult<()> {
        self.auto_reconnect_enabled
            .store(enabled, Ordering::Release);
        if enabled {
            return Ok(());
        }

        let sessions = {
            let registry = self
                .sessions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            registry.live.values().cloned().collect::<Vec<_>>()
        };
        for session in sessions {
            let state = session.auto_reconnect.lock().await;
            if let Some(cancellation) = &state.cancellation {
                cancellation.cancel();
            }
            drop(state);
            session.auto_reconnect_changed.notify_one();
        }
        Ok(())
    }

    /// Only a typed disconnect from the actual wait_exit is handed to the retry supervisor uniquely owned per session.
    ///
    /// Sets `active` to `true` and broadcasts the lifecycle change immediately after confirming auto-reconnect eligibility, avoiding a
    /// brief disconnected flash in the UI when entering backoff.
    ///
    /// @author kongweiguang
    pub(super) async fn schedule_auto_reconnect(
        &self,
        session: Arc<ManagedSession>,
        failure: AppError,
    ) {
        if !self.auto_reconnect_enabled.load(Ordering::Acquire)
            || self.shutting_down.load(Ordering::Acquire)
            || !failure.is_retryable_remote_disconnect()
        {
            return;
        }

        let (info, generation, command_active) = {
            let state = session.state.lock().await;
            let shell = session.shell_integration.lock().await;
            (
                state.info.clone(),
                shell.session_generation,
                shell.active_command.is_some(),
            )
        };
        if info.lifecycle != SessionLifecycle::Failed || command_active {
            return;
        }

        let mut runtime = session.auto_reconnect.lock().await;
        let decision = self.auto_reconnect_policy.decide(
            self.auto_reconnect_enabled.load(Ordering::Acquire),
            AutoReconnectContext {
                owner: &info.owner,
                target: &info.target,
                failure: &failure,
                manually_closed: false,
                exit_status: info.exit_status.as_ref(),
                attempts_started: runtime.attempts_started,
                session_generation: generation,
            },
        );
        if !matches!(decision, AutoReconnectDecision::Retry(_)) {
            return;
        }

        runtime.active = true;
        runtime.max_attempts = self.auto_reconnect_policy.max_attempts();
        runtime.last_error = Some(failure.public_message().to_owned());
        runtime.pending_failure = Some(failure);
        if !runtime
            .task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            let cancellation = self.shutdown_cancel.child_token();
            runtime.cancellation = Some(cancellation.clone());
            let manager = self.clone();
            let task_session = Arc::clone(&session);
            runtime.task = Some(self.runtime.spawn(async move {
                manager
                    .run_auto_reconnect_supervisor(task_session, cancellation)
                    .await;
            }));
        }
        drop(runtime);
        session.auto_reconnect_changed.notify_one();
        notify_lifecycle_change(&session);
    }

    /// Reconnect an interactive SSH session within the fixed backoff budget, while retaining the
    /// attempt count for cross-fast disconnections. Notifications may come from processed failures,
    /// and the stabilization window will only end in case of new pending failures or cancels.
    ///
    /// @author kongweiguang
    pub(super) async fn run_auto_reconnect_supervisor(
        &self,
        session: Arc<ManagedSession>,
        cancellation: CancellationToken,
    ) {
        'supervisor: loop {
            loop {
                if cancellation.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                let pending = session.auto_reconnect.lock().await.pending_failure.take();
                let Some(failure) = pending else {
                    let changed = session.auto_reconnect_changed.notified();
                    tokio::pin!(changed);
                    if session
                        .auto_reconnect
                        .lock()
                        .await
                        .pending_failure
                        .is_some()
                    {
                        continue;
                    }
                    tokio::select! {
                        _ = cancellation.cancelled() => break,
                        _ = changed => continue,
                    }
                };

                let (info, generation, command_active) = {
                    let state = session.state.lock().await;
                    let shell = session.shell_integration.lock().await;
                    (
                        state.info.clone(),
                        shell.session_generation,
                        shell.active_command.is_some(),
                    )
                };
                if info.lifecycle != SessionLifecycle::Failed {
                    tracing::debug!(
                        session_id = %session.session_id,
                        lifecycle = ?info.lifecycle,
                        "automatic reconnect ignored a stale failure"
                    );
                    break;
                }
                if command_active {
                    tracing::debug!(
                        session_id = %session.session_id,
                        "automatic reconnect suppressed while a managed shell command is active"
                    );
                    break;
                }
                let attempts_started = session.auto_reconnect.lock().await.attempts_started;
                let decision = self.auto_reconnect_policy.decide(
                    self.auto_reconnect_enabled.load(Ordering::Acquire),
                    AutoReconnectContext {
                        owner: &info.owner,
                        target: &info.target,
                        failure: &failure,
                        manually_closed: false,
                        exit_status: info.exit_status.as_ref(),
                        attempts_started,
                        session_generation: generation,
                    },
                );
                let plan = match decision {
                    AutoReconnectDecision::Retry(plan) => plan,
                    AutoReconnectDecision::Suppressed(reason) => {
                        tracing::debug!(
                            session_id = %session.session_id,
                            ?reason,
                            "automatic reconnect suppressed"
                        );
                        break;
                    }
                };
                {
                    let mut runtime = session.auto_reconnect.lock().await;
                    runtime.active = true;
                    runtime.attempts_started = plan.attempt;
                    runtime.max_attempts = self.auto_reconnect_policy.max_attempts();
                    runtime.last_error = Some(failure.public_message().to_owned());
                }
                notify_lifecycle_change(&session);

                tokio::select! {
                    _ = cancellation.cancelled() => break,
                    _ = tokio::time::sleep(plan.delay) => {}
                }
                let host_id = match &info.target {
                    SessionTarget::Ssh(target) => Some(target.host_id.clone()),
                    _ => None,
                };
                // Multiple sessions on the same host will automatically reconnect in sequence. The gate is coordinated by the host to share failed cooldowns, preventing simultaneous connection storms.
                let host_permit = if let Some(host_id) = host_id.as_ref() {
                    let Some(permit) = self
                        .host_reconnect_coordinator
                        .acquire(host_id, &cancellation)
                        .await
                    else {
                        break;
                    };
                    Some(permit)
                } else {
                    None
                };
                let (current_lifecycle, current_generation) = {
                    let state = session.state.lock().await;
                    let shell = session.shell_integration.lock().await;
                    (state.info.lifecycle, shell.session_generation)
                };
                let plan_is_current = self
                    .auto_reconnect_policy
                    .validate_plan(
                        plan,
                        self.auto_reconnect_enabled.load(Ordering::Acquire),
                        cancellation.is_cancelled() || self.shutting_down.load(Ordering::Acquire),
                        current_generation,
                    )
                    .is_ok()
                    && current_lifecycle == SessionLifecycle::Failed;
                if !plan_is_current {
                    drop(host_permit);
                    break;
                }

                let recovery_result = self
                    .recover_session_cancellable_mode(
                        session.session_id.clone(),
                        cancellation.clone(),
                        SessionRecoveryMode::AutomaticReconnect,
                    )
                    .await;
                if let Some(host_id) = host_id.as_ref() {
                    match &recovery_result {
                        Ok(_) => self.host_reconnect_coordinator.record_auto_success(host_id),
                        Err(error)
                            if error.public_code()
                                != kerminal_application::PublicErrorCode::Cancelled =>
                        {
                            // Except for active cancellation, authentication failures, changes in host
                            // keys, network timeouts, etc. will all trigger the shared host cooling
                            // mechanism. This prevents other processes on the same host from
                            // continuously failing to authenticate within 0ms, thereby triggering
                            // fail2ban bans.
                            self.host_reconnect_coordinator.record_auto_failure(host_id);
                        }
                        Err(_) => {}
                    }
                }
                // Immediately release the host’s gate protection. Do not hold the lock during the 30-second stabilization period.
                drop(host_permit);

                match recovery_result {
                    Ok(_) => {
                        let connected_generation = {
                            let shell = session.shell_integration.lock().await;
                            shell.session_generation
                        };
                        let stability_deadline = Instant::now() + AUTO_RECONNECT_STABILITY_WINDOW;
                        loop {
                            tokio::select! {
                                _ = cancellation.cancelled() => break,
                                _ = session.auto_reconnect_changed.notified() => {
                                    if session
                                        .auto_reconnect
                                        .lock()
                                        .await
                                        .pending_failure
                                        .is_some()
                                    {
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep_until(stability_deadline) => break,
                            }
                        }
                        if cancellation.is_cancelled() {
                            break;
                        }
                        let (lifecycle, generation) = {
                            let state = session.state.lock().await;
                            let shell = session.shell_integration.lock().await;
                            (state.info.lifecycle, shell.session_generation)
                        };
                        if lifecycle == SessionLifecycle::Running
                            && generation == connected_generation
                        {
                            let mut runtime = session.auto_reconnect.lock().await;
                            if runtime.pending_failure.is_none() {
                                runtime.attempts_started = 0;
                                break;
                            }
                        } else if lifecycle != SessionLifecycle::Failed {
                            break;
                        }
                    }
                    // Even after reconnection due to a disconnection, it is still possible that the
                    // connection fails again due to reasons such as sshd restarting, docking
                    // station switching, or old transport cleanup timeout. These situations only
                    // indicate that the recovery process is not complete and can still be retried.
                    // A permanent downgrade from a network-disconnected state to a read-only
                    // terminal is not allowed. Authentication, host keys, conflicts, and
                    // cancellations will continue to operate as usual.
                    Err(error)
                        if error.is_retryable_remote_disconnect()
                            || matches!(
                                error.public_code(),
                                kerminal_application::PublicErrorCode::Timeout
                                    | kerminal_application::PublicErrorCode::Infrastructure
                            ) =>
                    {
                        tracing::debug!(
                            event = "TERMINAL_AUTO_RECONNECT_ATTEMPT_FAILED",
                            session_id = %session.session_id,
                            attempt = plan.attempt,
                            code = error.public_code().as_str(),
                            "automatic reconnect attempt failed; retry remains eligible"
                        );
                        let mut runtime = session.auto_reconnect.lock().await;
                        runtime.last_error = Some(error.public_message().to_owned());
                        runtime.pending_failure = Some(error);
                        drop(runtime);
                        session.auto_reconnect_changed.notify_one();
                    }
                    Err(error) => {
                        tracing::debug!(
                            event = "TERMINAL_AUTO_RECONNECT_ATTEMPT_STOPPED",
                            session_id = %session.session_id,
                            attempt = plan.attempt,
                            code = error.public_code().as_str(),
                            "automatic reconnect stopped after a non-retryable failure"
                        );
                        if error.public_code() != kerminal_application::PublicErrorCode::Cancelled {
                            session.auto_reconnect.lock().await.last_error =
                                Some(error.public_message().to_owned());
                        }
                        break;
                    }
                }
            }

            let session_failed =
                session.state.lock().await.info.lifecycle == SessionLifecycle::Failed;
            let mut runtime = session.auto_reconnect.lock().await;
            let has_retry_to_process = session_failed
                && self.auto_reconnect_enabled.load(Ordering::Acquire)
                && !self.shutting_down.load(Ordering::Acquire)
                && runtime.pending_failure.is_some();
            if has_retry_to_process {
                drop(runtime);
                session.auto_reconnect_changed.notify_one();
                continue 'supervisor;
            }
            let was_active = runtime.active;
            runtime.active = false;
            runtime.attempts_started = 0;
            runtime.pending_failure = None;
            runtime.cancellation = None;
            runtime.task = None;
            drop(runtime);
            session.auto_reconnect_changed.notify_one();
            if was_active {
                notify_lifecycle_change(&session);
            }
            return;
        }
    }

    /// Cancel and rejoin the current reconnect supervisor; keep the task owner after a timeout to retry when closing next time.
    ///
    /// @author kongweiguang
    pub(super) async fn cancel_auto_reconnect_until(
        session: &ManagedSession,
        deadline: Instant,
    ) -> AppResult<()> {
        {
            let runtime = tokio::time::timeout_at(deadline, session.auto_reconnect.lock())
                .await
                .map_err(|_| AppError::timeout("等待自动重连状态锁"))?;
            if let Some(cancellation) = &runtime.cancellation {
                cancellation.cancel();
            }
            session.auto_reconnect_changed.notify_one();
        }

        loop {
            let changed = session.auto_reconnect_changed.notified();
            tokio::pin!(changed);
            let finished = {
                let mut runtime = tokio::time::timeout_at(deadline, session.auto_reconnect.lock())
                    .await
                    .map_err(|_| AppError::timeout("等待自动重连清理锁"))?;
                if let Some(cancellation) = &runtime.cancellation {
                    cancellation.cancel();
                }
                let has_task = runtime.task.is_some();
                let task_finished = runtime.task.as_ref().is_some_and(|task| task.is_finished());
                match (has_task, task_finished) {
                    (true, true) => {
                        runtime.cancellation = None;
                        runtime.pending_failure = None;
                        runtime.task.take()
                    }
                    (true, false) => None,
                    (false, _) => {
                        runtime.cancellation = None;
                        runtime.pending_failure = None;
                        return Ok(());
                    }
                }
            };
            if let Some(task) = finished {
                tokio::time::timeout_at(deadline, task)
                    .await
                    .map_err(|_| AppError::timeout("等待自动重连 task join"))?
                    .map_err(|error| {
                        AppError::infrastructure_with_source("自动重连 task 失败", error)
                    })?;
                return Ok(());
            }
            tokio::time::timeout_at(deadline, changed)
                .await
                .map_err(|_| AppError::timeout("等待自动重连取消"))?;
        }
    }

    /// Reconnect, explicit reconnection, and proactive restarts share the same resource release path. The status entry is still strictly distinguished by the `mode` parameter.
    ///
    /// The exit code of the old transport may be unknown due to a remote disconnection, but the
    /// cancellation must receive an ACK. If it fails, it returns to the Failed state and continues
    /// to hold the original control, avoiding overwriting resources that still need to be cleaned
    /// up or leaving Starting states that cannot be retried. Opening an alternative transport
    /// simply borrows the cancellation from the old one, without changing the lock, deadline, or
    /// the order in which the old reader empties. Before Starting, the old generation is placed in
    /// the retirement gate. If the close operation fails, the gate is retained with the old owner;
    /// otherwise, the new generation is cleared later, thereby isolating the old read/write failure
    /// receipts during the closing/reader joining race condition.
    ///
    /// @author kongweiguang
    pub(super) async fn recover_session_cancellable_mode(
        &self,
        session_id: SessionId,
        caller_cancellation: CancellationToken,
        mode: SessionRecoveryMode,
    ) -> AppResult<SessionInfo> {
        if caller_cancellation.is_cancelled() {
            return Err(mode.cancelled_error());
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(mode.runtime_closing_error());
        }
        let session = self.session(&session_id).await?;
        let deadline = Instant::now() + self.config.close_wait;
        if mode != SessionRecoveryMode::AutomaticReconnect {
            Self::cancel_auto_reconnect_until(&session, deadline).await?;
            session.auto_reconnect.lock().await.attempts_started = 0;
        }
        self.retry_pending_cleanup(&session_id, deadline).await?;
        interrupt_active_shell_command(&session, COMMAND_INTERRUPT_DISCONNECT).await;
        let _operation = tokio::select! {
            _ = caller_cancellation.cancelled() => return Err(mode.cancelled_error()),
            result = tokio::time::timeout_at(deadline, session.operation_gate.lock()) => {
                result.map_err(|_| AppError::infrastructure("等待终端重连操作锁超时"))?
            }
        };
        let _input = tokio::select! {
            _ = caller_cancellation.cancelled() => return Err(mode.cancelled_error()),
            result = tokio::time::timeout_at(deadline, session.input_gate.lock()) => {
                result.map_err(|_| AppError::infrastructure("等待终端输入锁超时"))?
            }
        };
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(mode.runtime_closing_error());
        }
        let retiring_transport_generation = session.transport_generation.load(Ordering::Acquire);
        let previous = {
            // Gate and lifecycle use the same lock order as failure callbacks: retirement first, state second.
            // Installing the generation before `Starting` makes any racing old-reader error either finish
            // before recovery starts or observe retirement and leave the new owner untouched.
            let mut retirement = session.retiring_transport_generation.lock().await;
            let previous_retirement = *retirement;
            *retirement = Some(retiring_transport_generation);
            let mut state = session.state.lock().await;
            let previous = state.info.clone();
            let event = mode.started_event();
            let conflict = match mode {
                SessionRecoveryMode::ExplicitRestart => "当前终端生命周期不允许原位重启",
                SessionRecoveryMode::AutomaticReconnect
                | SessionRecoveryMode::ExplicitReconnect => "当前终端生命周期不允许原位重连",
            };
            if transition_session_lifecycle(&mut state, event).is_err() {
                *retirement = previous_retirement;
                return Err(AppError::conflict(conflict));
            }
            let revision = state.engine.revision().wrapping_add(1);
            publish_frame_meta_only(&session, &mut state, revision, SessionChangeKind::Lifecycle);
            previous
        };

        let was_disconnected = mode.accepts_unknown_exit_status(previous.lifecycle);
        // Retire the transport first so the old reader drains naturally; control is never replaced nor the reader cancelled until the whole phase fails.
        let retirement = async {
            shutdown_session_writer(&session, deadline).await?;
            let old_control = tokio::time::timeout_at(deadline, session.control.read())
                .await
                .map_err(|_| AppError::infrastructure("等待终端 transport 控制锁超时"))?
                .clone();
            old_control.close_until(deadline).await?;
            wait_for_closed_transport_exit(
                old_control.as_ref(),
                &session.session_id,
                deadline,
                was_disconnected,
            )
            .await?;
            join_reader(&session, deadline).await?;
            join_child_exit_observer(&session, deadline).await?;
            Ok::<(), AppError>(())
        }
        .await;
        if let Err(error) = retirement {
            mark_reconnect_failed(&session, Some(&error)).await;
            return Err(error);
        }
        if let Ok(current_cancellation) =
            tokio::time::timeout_at(deadline, session.cancellation.lock()).await
        {
            current_cancellation.cancel();
        }

        if caller_cancellation.is_cancelled() {
            mark_reconnect_failed(&session, None).await;
            return Err(mode.cancelled_error());
        }
        let cancellation = self.shutdown_cancel.child_token();
        let mut pending = match self.register_pending_creation(cancellation.clone()).await {
            Ok(pending) => pending,
            Err(error) => {
                mark_reconnect_failed(&session, Some(&error)).await;
                return Err(error);
            }
        };
        let transport = match self
            .open_transport_cancellable(
                self.factory.as_ref(),
                &previous.target,
                previous.size,
                SessionOpenContext {
                    session_id: session_id.clone(),
                    reservation: None,
                    slot: None,
                    cancellations: SessionOpenCancellation {
                        runtime: cancellation.clone(),
                        caller: caller_cancellation.clone(),
                    },
                },
            )
            .await
        {
            Ok((transport, _open_context)) => transport,
            Err(error) => {
                mark_reconnect_failed(&session, Some(&error)).await;
                return Err(error);
            }
        };
        let resized = tokio::select! {
            _ = caller_cancellation.cancelled() => {
                cancellation.cancel();
                let cleanup = self.cleanup_unpublished_transport(
                    session_id.clone(),
                    Arc::clone(&transport.control),
                    None,
                    mode.cancelled_error(),
                ).await;
                mark_reconnect_failed(&session, Some(&cleanup)).await;
                return Err(cleanup);
            }
            _ = cancellation.cancelled() => {
                let cleanup = self.cleanup_unpublished_transport(
                    session_id.clone(),
                    Arc::clone(&transport.control),
                    None,
                    mode.runtime_closing_error(),
                ).await;
                mark_reconnect_failed(&session, Some(&cleanup)).await;
                return Err(cleanup);
            }
            result = transport.control.resize(previous.size) => result,
        };
        if let Err(error) = resized {
            let error = self
                .cleanup_unpublished_transport(
                    session_id.clone(),
                    Arc::clone(&transport.control),
                    None,
                    error,
                )
                .await;
            mark_reconnect_failed(&session, Some(&error)).await;
            return Err(error);
        }

        let publication = tokio::select! {
            _ = caller_cancellation.cancelled() => None,
            _ = cancellation.cancelled() => None,
            guard = self.lifecycle_gate.read() => Some(guard),
        };
        let Some(_publication) = publication else {
            let primary = if caller_cancellation.is_cancelled() {
                mode.cancelled_error()
            } else {
                mode.runtime_closing_error()
            };
            let cleanup = self
                .cleanup_unpublished_transport(
                    session_id.clone(),
                    Arc::clone(&transport.control),
                    None,
                    primary,
                )
                .await;
            mark_reconnect_failed(&session, Some(&cleanup)).await;
            return Err(cleanup);
        };
        if cancellation.is_cancelled()
            || caller_cancellation.is_cancelled()
            || self.shutting_down.load(Ordering::Acquire)
        {
            drop(_publication);
            let primary = if caller_cancellation.is_cancelled() {
                mode.cancelled_error()
            } else {
                mode.runtime_closing_error()
            };
            let cleanup = self
                .cleanup_unpublished_transport(
                    session_id.clone(),
                    Arc::clone(&transport.control),
                    None,
                    primary,
                )
                .await;
            mark_reconnect_failed(&session, Some(&cleanup)).await;
            return Err(cleanup);
        }

        {
            let mut state = session.state.lock().await;
            if cancellation.is_cancelled()
                || caller_cancellation.is_cancelled()
                || self.shutting_down.load(Ordering::Acquire)
            {
                drop(state);
                drop(_publication);
                let primary = if caller_cancellation.is_cancelled() {
                    mode.cancelled_error()
                } else {
                    mode.runtime_closing_error()
                };
                let cleanup = self
                    .cleanup_unpublished_transport(
                        session_id.clone(),
                        Arc::clone(&transport.control),
                        None,
                        primary,
                    )
                    .await;
                mark_reconnect_failed(&session, Some(&cleanup)).await;
                return Err(cleanup);
            }
            if let Err(error) = state.engine.reset_for_reconnect() {
                drop(state);
                drop(_publication);
                let error = self
                    .cleanup_unpublished_transport(
                        session_id.clone(),
                        Arc::clone(&transport.control),
                        None,
                        engine_error(error),
                    )
                    .await;
                mark_reconnect_failed(&session, Some(&error)).await;
                return Err(error);
            }
            let mut shell = session.shell_integration.lock().await;
            shell.reset_for_reconnect();
            session.set_shell_session_generation(shell.session_generation);
            drop(shell);
            publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        }
        *session.shell_dialect.write().await = transport.shell_dialect;
        *session.process_id.write().await = transport.process_id;
        *session.shell_integration_enabled.write().await = transport.shell_integration_enabled;
        let coalesce_cursor = conpty_output_coalescer::enabled(&previous.target, &transport);
        let new_control = Arc::clone(&transport.control);
        let transport_generation = session
            .transport_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        {
            let mut state = session.state.lock().await;
            let revision = state.engine.revision();
            publish_frame_meta_only(&session, &mut state, revision, SessionChangeKind::Output);
        }
        *session
            .shell_editing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            editing_runtime::EditingRuntime::new(
                transport_generation,
                transport.shell_editing_nonce,
            );
        *session.native_exit_deadline.lock().await = None;
        *session.writer.lock().await = transport.writer;
        session.writer_shutdown.store(false, Ordering::Release);
        *session.control.write().await = Arc::clone(&new_control);
        {
            let mut current_cancellation = session.cancellation.lock().await;
            *current_cancellation = cancellation.clone();
        }
        {
            let mut state = session.state.lock().await;
            if cancellation.is_cancelled()
                || caller_cancellation.is_cancelled()
                || self.shutting_down.load(Ordering::Acquire)
            {
                let _ =
                    transition_session_lifecycle(&mut state, SessionLifecycleEvent::CloseRequested);
                drop(state);
                drop(_publication);
                let primary = if caller_cancellation.is_cancelled() {
                    mode.cancelled_error()
                } else {
                    mode.runtime_closing_error()
                };
                let cleanup = self
                    .cleanup_unpublished_transport(
                        session_id.clone(),
                        Arc::clone(&new_control),
                        None,
                        primary,
                    )
                    .await;
                mark_reconnect_failed(&session, Some(&cleanup)).await;
                return Err(cleanup);
            }
            if transition_session_lifecycle(&mut state, SessionLifecycleEvent::ReconnectSucceeded)
                .is_err()
            {
                drop(state);
                drop(_publication);
                let cleanup = self
                    .cleanup_unpublished_transport(
                        session_id.clone(),
                        Arc::clone(&new_control),
                        None,
                        AppError::conflict("终端会话恢复结果已过期，不能复活已关闭会话"),
                    )
                    .await;
                mark_reconnect_failed(&session, Some(&cleanup)).await;
                return Err(cleanup);
            }
            state.info.exit_status = None;
            let shell_generation = session.shell_session_generation();
            new_control.bind_session(&session_id, shell_generation);
            {
                // Before publishing the Running status, clear the flag indicating automatic reconnection and the old reasons for failures. This prevents the subscriber from receiving outdated information about reconnections.
                let mut runtime = session.auto_reconnect.lock().await;
                runtime.active = false;
                runtime.last_error = None;
            }
            let revision = state.engine.revision();
            publish_frame_meta_only(&session, &mut state, revision, SessionChangeKind::Lifecycle);
        }
        {
            // The old reader has been joined before publication; clear only its marker before the new
            // reader is spawned, so a new-generation write failure is never treated as retirement noise.
            let mut retirement = session.retiring_transport_generation.lock().await;
            if *retirement == Some(retiring_transport_generation) {
                *retirement = None;
            }
        }
        let child_exit_task = self.spawn_child_exit_observer(
            Arc::clone(&session),
            Arc::clone(&new_control),
            transport_generation,
        );
        *session.child_exit_task.lock().await = Some(child_exit_task);
        let reader_task = self.spawn_reader(
            Arc::clone(&session),
            transport.reader,
            cancellation,
            new_control,
            transport_generation,
            coalesce_cursor,
        );
        *session.reader_task.lock().await = Some(reader_task);
        if mode != SessionRecoveryMode::AutomaticReconnect
            && let SessionTarget::Ssh(target) = &previous.target
        {
            self.host_reconnect_coordinator
                .clear_cooldown(&target.host_id);
        }
        pending.disarm();
        drop(_publication);
        Ok(session.state.lock().await.info.clone())
    }
}
