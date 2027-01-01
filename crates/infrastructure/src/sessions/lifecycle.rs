//! Session lifecycle transition, historical access to the gate, graceful shutdown, and resource reclaiming.
//!
//! @author kongweiguang

use super::*;

/// Advance the same session incarnation through the domain state machine. Reject any reader receipts that arrive after the session has been closed.
///
/// @author kongweiguang
pub(super) fn transition_session_lifecycle(
    state: &mut SessionState,
    event: SessionLifecycleEvent,
) -> Result<(), kerminal_domain::sessions::SessionLifecycleTransitionError> {
    let next = state.info.lifecycle.transition(event)?;
    if matches!(
        event,
        SessionLifecycleEvent::ReconnectStarted | SessionLifecycleEvent::RestartStarted
    ) {
        state.close_history_proof = None;
    }
    state.info.lifecycle = next;
    Ok(())
}

/// Captures history eligibility before Closing is published; retries preserve proof, while live closes clear it.
///
/// @author kongweiguang
pub(super) fn prepare_close_history_proof(
    state: &mut SessionState,
    shell_session_generation: Option<u64>,
    transport_generation: u64,
) -> Option<CloseHistoryProof> {
    match state.info.lifecycle {
        SessionLifecycle::Exited | SessionLifecycle::Failed => {
            state.close_history_proof =
                shell_session_generation.map(|generation| CloseHistoryProof {
                    origin: state.info.lifecycle,
                    owner: state.info.owner.clone(),
                    shell_session_generation: generation,
                    transport_generation,
                    recorder_cleanup_failed: false,
                });
        }
        SessionLifecycle::Starting | SessionLifecycle::Running => {
            state.close_history_proof = None;
        }
        SessionLifecycle::Closing | SessionLifecycle::Closed => {}
    }
    state.close_history_proof.clone()
}

/// Centralizes bound history admission; Closed is readable only while its ended-origin cleanup owner remains.
///
/// @author kongweiguang
/// Lock-free version: Directly relies on `PublishedFrame` to verify the visibility of terminal bindings and historical access rights, using immutable metadata for verification.
///
/// @author kongweiguang
pub(super) fn ui_history_access_is_current_meta(
    owner: &SessionOwner,
    lifecycle: SessionLifecycle,
    shell_session_generation: u64,
    transport_generation: u64,
    close_history_proof: Option<&CloseHistoryProof>,
    binding: &UiSessionBinding,
) -> bool {
    let visible_owner = matches!(owner, SessionOwner::Ui { .. } | SessionOwner::Agent { .. });
    if !visible_owner
        || *owner != binding.owner
        || shell_session_generation != binding.session_generation
    {
        return false;
    }

    match lifecycle {
        SessionLifecycle::Running | SessionLifecycle::Exited | SessionLifecycle::Failed => true,
        SessionLifecycle::Closed => close_history_proof.is_some_and(|proof| {
            matches!(
                proof.origin,
                SessionLifecycle::Exited | SessionLifecycle::Failed
            ) && proof.recorder_cleanup_failed
                && proof.owner == binding.owner
                && proof.shell_session_generation == binding.session_generation
                && proof.transport_generation == transport_generation
        }),
        SessionLifecycle::Starting | SessionLifecycle::Closing => false,
    }
}

pub(super) fn ui_history_access_is_current(
    session: &ManagedSession,
    state: &SessionState,
    shell: &ShellIntegrationState,
    binding: &UiSessionBinding,
) -> bool {
    ui_history_access_is_current_meta(
        &state.info.owner,
        state.info.lifecycle,
        shell.session_generation,
        session.transport_generation.load(Ordering::Acquire),
        state.close_history_proof.as_ref(),
        binding,
    )
}

/// The same atomic selection can support both old revision CAS-based methods and viewport coordinates that can be re-referenced during output.
///
/// @author kongweiguang
pub(super) enum UiSelectionCoordinates {
    Revision(Option<OutputRevision>),
    Viewport(SelectionViewport),
}

/// Commits the selection while the visible owner, session generation and engine locks are held, preventing late UI gestures from polluting the new session.
///
/// The cancel operation must be performed after the lock. If the coordinate verification fails, no changes should be made to the confirmed selection, and no drawing revisions should be published.
///
/// @author kongweiguang
pub(super) async fn apply_ui_selection(
    session: &ManagedSession,
    binding: &UiSessionBinding,
    selection: Option<TerminalSelection>,
    gesture_id: Option<u64>,
    coordinates: UiSelectionCoordinates,
    cancellation: CancellationToken,
) -> AppResult<()> {
    let mut state = session.state.lock().await;
    let shell = session.shell_integration.lock().await;
    if !ui_history_access_is_current(session, &state, &shell, binding) {
        return Err(AppError::conflict("可见终端选择目标或 generation 已失效"));
    }
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("终端选择更新已取消"));
    }

    match (gesture_id, selection) {
        (_, None) => state.engine.set_selection(None),
        (Some(gesture_id), Some(selection)) => {
            let accepted = match coordinates {
                UiSelectionCoordinates::Revision(expected_revision) => state
                    .engine
                    .update_selection_gesture_at_revision(gesture_id, selection, expected_revision),
                UiSelectionCoordinates::Viewport(viewport) => state
                    .engine
                    .update_selection_gesture_in_viewport(gesture_id, selection, viewport),
            };
            if !accepted {
                return Err(AppError::conflict("终端内容或选区已变化，请重新拖选"));
            }
        }
        (None, Some(selection)) => state.engine.set_selection(Some(selection)),
    }

    publish_frame_now(session, &mut state, SessionChangeKind::Output);
    Ok(())
}

/// After the close ACK, the exit waiting results are interpreted uniformly to avoid different reclaim proofs for the same resource during reconnection and shutdown.
///
/// A typed remote disconnect only makes the exit code unknown; other errors or deadline expiry cannot prove the worker has been reclaimed.
///
/// @author kongweiguang
pub(super) async fn wait_for_closed_transport_exit(
    control: &dyn SessionTransportControl,
    session_id: &SessionId,
    deadline: Instant,
    was_disconnected: bool,
) -> AppResult<SessionExitStatus> {
    match tokio::time::timeout_at(deadline, control.wait_exit()).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(error)) if was_disconnected && error.is_retryable_remote_disconnect() => {
            tracing::debug!(
                error = %error,
                session_id = %session_id,
                "closed terminal transport has no confirmed remote exit status"
            );
            Ok(SessionExitStatus {
                code: None,
                signal: None,
                success: false,
            })
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(AppError::infrastructure(
            "等待终端退出状态或 transport worker 收尾超时",
        )),
    }
}

/// Closes a single transport and fully joins the reader; after close_until confirms cleanup, a
/// cancelled state only means the exit code is unknown. Other errors or deadlines still fail, and
/// the registry remains intact. Unconfirmed resources cannot be considered successful after
/// reclaiming them.
///
/// @author kongweiguang
pub(super) async fn close_managed_session(
    session: Arc<ManagedSession>,
    deadline: Instant,
    disconnected_before_batch: Option<bool>,
    notified_close: Option<AppResult<()>>,
) -> AppResult<SessionExitStatus> {
    SessionManager::cancel_auto_reconnect_until(&session, deadline).await?;
    tokio::time::timeout_at(
        deadline,
        interrupt_active_shell_command(&session, COMMAND_INTERRUPT_DISCONNECT),
    )
    .await
    .map_err(|_| AppError::infrastructure("等待受管命令中断超时"))?;
    let _operation = tokio::time::timeout_at(deadline, session.operation_gate.lock())
        .await
        .map_err(|_| AppError::infrastructure("等待终端会话操作锁超时"))?;
    let _input = tokio::time::timeout_at(deadline, session.input_gate.lock())
        .await
        .map_err(|_| AppError::infrastructure("等待终端输入锁超时"))?;
    // Read shell generation before taking the state lock so this short proof capture never reverses lock order.
    let shell_session_generation = session.shell_session_generation();
    let transport_generation = session.transport_generation.load(Ordering::Acquire);
    let (was_disconnected, existing_status, close_history_proof) = {
        let mut state = tokio::time::timeout_at(deadline, session.state.lock())
            .await
            .map_err(|_| AppError::infrastructure("等待终端会话状态锁超时"))?;
        if state.info.lifecycle == SessionLifecycle::Closed {
            return Ok(state.info.exit_status.clone().unwrap_or(SessionExitStatus {
                code: None,
                signal: None,
                success: false,
            }));
        }
        state
            .engine
            .invalidate_active_transcript(TranscriptIncompleteReason::Closed);
        let was_disconnected = disconnected_before_batch.unwrap_or_else(|| {
            matches!(
                state.info.lifecycle,
                SessionLifecycle::Exited | SessionLifecycle::Failed
            ) || state.info.exit_status.is_some()
        });
        let existing_status = state.info.exit_status.clone();
        let close_history_proof = prepare_close_history_proof(
            &mut state,
            Some(shell_session_generation),
            transport_generation,
        );
        transition_session_lifecycle(&mut state, SessionLifecycleEvent::CloseRequested)
            .map_err(|_| AppError::conflict("当前终端生命周期不能关闭"))?;
        let revision = state.engine.revision().wrapping_add(1);
        publish_frame_meta_only(&session, &mut state, revision, SessionChangeKind::Lifecycle);
        (was_disconnected, existing_status, close_history_proof)
    };
    let close_attempt: AppResult<SessionExitStatus> = async {
        let mut shell = tokio::time::timeout_at(deadline, session.shell_integration.lock())
            .await
            .map_err(|_| AppError::infrastructure("等待终端输入状态锁超时"))?;
        let command_block_changed = shell.end_command_tracking(CommandBlockUnknownReason::Closed);
        if let Some(pending) = shell.pending_input_write.take() {
            pending.cancellation.cancel();
        }
        drop(shell);
        if command_block_changed {
            let mut state = tokio::time::timeout_at(deadline, session.state.lock())
                .await
                .map_err(|_| AppError::infrastructure("等待终端会话状态锁超时"))?;
            let revision = state.engine.revision();
            publish_frame_meta_only(&session, &mut state, revision, SessionChangeKind::Lifecycle);
        }
        shutdown_session_writer(&session, deadline).await?;
        let control = tokio::time::timeout_at(deadline, session.control.read())
            .await
            .map_err(|_| AppError::infrastructure("等待终端 transport 控制锁超时"))?
            .clone();
        let close_result = match notified_close {
            Some(result) => result,
            None => control.close_until(deadline).await,
        };
        // @author kongweiguang
        // A remote disconnect only makes the exit code unknown; close_until still owns channel and reader cleanup confirmation, and any failure must retain the session owner for retry.
        close_result?;
        let observed_status = match wait_for_closed_transport_exit(
            control.as_ref(),
            &session.session_id,
            deadline,
            was_disconnected,
        )
        .await
        {
            Ok(status) => status,
            Err(error)
                if error.public_code() == kerminal_application::PublicErrorCode::Cancelled =>
            {
                // The close_until operation has confirmed the successful completion of the
                // transport recovery process. The SSH PTY reader indicates that the operation was
                // canceled due to a locally initiated close. In this case, canceling the operation
                // simply means that there is no reliable exit code available; therefore, the
                // completed close cannot be recorded as a failure.
                tracing::debug!(
                    session_id = %session.session_id,
                    "transport close was confirmed; exit status ended through intentional cancellation"
                );
                SessionExitStatus {
                    code: None,
                    signal: None,
                    success: false,
                }
            }
            Err(error) => return Err(error),
        };
        if let Err(error) = join_reader(&session, deadline).await {
            if let Ok(cancellation) =
                tokio::time::timeout_at(deadline, session.cancellation.lock()).await
            {
                cancellation.cancel();
            }
            return Err(error);
        }
        join_child_exit_observer(&session, deadline).await?;
        let status = existing_status.unwrap_or(observed_status);
        if let Ok(cancellation) =
            tokio::time::timeout_at(deadline, session.cancellation.lock()).await
        {
            cancellation.cancel();
        }
        let mut state = tokio::time::timeout_at(deadline, session.state.lock())
            .await
            .map_err(|_| AppError::infrastructure("等待终端会话最终状态锁超时"))?;
        transition_session_lifecycle(&mut state, SessionLifecycleEvent::CloseSucceeded)
            .map_err(|_| AppError::conflict("终端会话关闭状态已过期"))?;
        state.info.exit_status = Some(status.clone());
        let revision = state.engine.revision().wrapping_add(1);
        publish_frame_meta_only(&session, &mut state, revision, SessionChangeKind::Closed);
        Ok(status)
    }
    .await;
    if let Err(error) = close_attempt {
        // Only restore an ended history lifecycle if this same owner and transport generation still prove it.
        if let Some(proof) = close_history_proof {
            let mut state = session.state.lock().await;
            if state.info.lifecycle == SessionLifecycle::Closing
                && state.info.owner == proof.owner
                && state.close_history_proof.as_ref() == Some(&proof)
                && session.transport_generation.load(Ordering::Acquire)
                    == proof.transport_generation
                && transition_session_lifecycle(
                    &mut state,
                    SessionLifecycleEvent::CloseFailedToHistory {
                        previous: proof.origin,
                    },
                )
                .is_ok()
            {
                let revision = state.engine.revision().wrapping_add(1);
                publish_frame_meta_only(
                    &session,
                    &mut state,
                    revision,
                    SessionChangeKind::Lifecycle,
                );
            }
        }
        return Err(error);
    }
    close_attempt
}

/// Copies the live handle then tears down within the unified budget; the Arc owner is checked on removal and the registry lock never spans an await.
///
/// @author kongweiguang
pub(super) async fn close_all_until(manager: &SessionManager, deadline: Instant) -> AppResult<()> {
    manager.shutting_down.store(true, Ordering::Release);
    manager.shutdown_cancel.cancel();
    let _shutdown = tokio::time::timeout_at(deadline, manager.shutdown_gate.lock())
        .await
        .map_err(|_| AppError::infrastructure("等待终端全局关闭锁超时"))?;
    if manager.shutdown_complete.load(Ordering::Acquire) {
        return Ok(());
    }

    let publication = tokio::time::timeout_at(deadline, manager.lifecycle_gate.write())
        .await
        .map_err(|_| AppError::infrastructure("等待终端发布门禁关闭超时"))?;
    manager.create_tasks.close();
    drop(publication);

    let mut failures = Vec::new();
    if !manager.wait_for_pending_creates(deadline).await {
        let pending = manager.pending_creates.load(Ordering::Acquire);
        tracing::error!(
            pending,
            "pending terminal creates did not finish before shutdown deadline"
        );
        failures.push(AppError::infrastructure("等待未完成的终端创建清理超时"));
    }
    if tokio::time::timeout_at(deadline, manager.create_tasks.wait())
        .await
        .is_err()
    {
        tracing::error!("manager-owned terminal create tasks remain pending at shutdown deadline");
        failures.push(AppError::infrastructure("等待终端创建任务清理超时"));
    }

    let open_sessions = manager
        .sessions
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .live
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let mut sessions: Vec<(Arc<ManagedSession>, bool)> = Vec::with_capacity(open_sessions.len());
    for session in open_sessions {
        if tokio::time::timeout_at(
            deadline,
            interrupt_active_shell_command(&session, COMMAND_INTERRUPT_DISCONNECT),
        )
        .await
        .is_err()
        {
            failures.push(AppError::infrastructure("等待受管命令中断超时"));
        }
        let shell_session_generation =
            tokio::time::timeout_at(deadline, session.shell_integration.lock())
                .await
                .ok()
                .map(|shell| shell.session_generation);
        let transport_generation = session.transport_generation.load(Ordering::Acquire);
        let was_disconnected = match tokio::time::timeout_at(deadline, session.state.lock()).await {
            Ok(mut state) => {
                let disconnected = matches!(
                    state.info.lifecycle,
                    SessionLifecycle::Exited | SessionLifecycle::Failed
                ) || state.info.exit_status.is_some();
                let _ = prepare_close_history_proof(
                    &mut state,
                    shell_session_generation,
                    transport_generation,
                );
                if state.info.lifecycle != SessionLifecycle::Closed {
                    if transition_session_lifecycle(
                        &mut state,
                        SessionLifecycleEvent::CloseRequested,
                    )
                    .is_err()
                    {
                        failures.push(AppError::conflict("批量关闭遇到已过期的终端生命周期事件"));
                    }
                    let revision = state.engine.revision().wrapping_add(1);
                    publish_frame_meta_only(
                        &session,
                        &mut state,
                        revision,
                        SessionChangeKind::Lifecycle,
                    );
                }
                disconnected
            }
            Err(_) => {
                failures.push(AppError::infrastructure("等待终端会话状态锁超时"));
                false
            }
        };
        sessions.push((session, was_disconnected));
    }

    // First, stop all write ends from issuing the `close` command concurrently. Then, wait for each session to exit one by one to prevent the current session from delaying the rest of the sessions.
    let mut notifications = tokio::task::JoinSet::new();
    for (session, _) in &sessions {
        let session = Arc::clone(session);
        notifications.spawn(async move {
            let session_id = session.session_id.clone();
            let mut task_failures = Vec::new();
            if let Err(error) =
                SessionManager::cancel_auto_reconnect_until(&session, deadline).await
            {
                task_failures.push(error);
            }
            if let Err(error) = shutdown_session_writer(&session, deadline).await {
                task_failures.push(error);
            }
            let control = match tokio::time::timeout_at(deadline, session.control.read()).await {
                Ok(control) => Arc::clone(&control),
                Err(_) => {
                    task_failures.push(AppError::infrastructure("等待终端控制锁超时"));
                    return (session_id, task_failures, None);
                }
            };
            let close_result = control.close_until(deadline).await;
            (session_id, task_failures, Some(close_result))
        });
    }

    let mut close_results = HashMap::with_capacity(sessions.len());
    while let Some(result) = notifications.join_next().await {
        match result {
            Ok((session_id, task_failures, close_result)) => {
                failures.extend(task_failures);
                if let Some(close_result) = close_result {
                    close_results.insert(session_id, close_result);
                }
            }
            Err(error) => {
                tracing::error!(error = %error, "terminal close notification task failed");
                failures.push(AppError::infrastructure_with_source(
                    "终端关闭通知任务失败",
                    error,
                ));
            }
        }
    }

    let mut cleanups = tokio::task::JoinSet::new();
    let output_recorder = manager.output_recorder.clone();
    for (session, was_disconnected) in sessions {
        let session_id = session.session_id.clone();
        let close_result = close_results.remove(&session_id);
        let output_recorder = output_recorder.clone();
        cleanups.spawn(async move {
            let result = match close_managed_session(
                Arc::clone(&session),
                deadline,
                Some(was_disconnected),
                close_result,
            )
            .await
            {
                Ok(status) => match output_recorder {
                    Some(recorder) => {
                        match finish_output_recording(recorder.as_ref(), &session_id, deadline)
                            .await
                        {
                            Ok(()) => Ok(status),
                            Err(error) => {
                                mark_closed_history_recording_failure(&session).await;
                                Err(error)
                            }
                        }
                    }
                    None => Ok(status),
                },
                Err(error) => Err(error),
            };
            (session_id, session, result)
        });
    }
    while let Some(result) = cleanups.join_next().await {
        match result {
            Ok((session_id, session, Ok(_))) => {
                let mut registry = manager
                    .sessions
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if registry
                    .live
                    .get(&session_id)
                    .is_some_and(|current| Arc::ptr_eq(current, &session))
                {
                    registry.live.remove(&session_id);
                }
            }
            Ok((session_id, _session, Err(error))) => {
                tracing::error!(session_id = %session_id, error = %error, "terminal session cleanup failed");
                failures.push(error);
            }
            Err(error) => {
                tracing::error!(error = %error, "terminal cleanup task failed");
                failures.push(AppError::infrastructure_with_source(
                    "终端清理任务失败",
                    error,
                ));
            }
        }
    }

    if let Err(error) = manager.retry_all_pending_cleanup(deadline).await {
        failures.push(error);
    }
    let remaining_cleanups = manager.pending_cleanup.lock().await.len();
    if remaining_cleanups > 0 {
        tracing::error!(
            remaining_cleanups,
            "terminal cleanup owners remain after shutdown attempt"
        );
        failures.push(AppError::infrastructure("终端仍有资源处于待回收状态"));
    }

    if let Some(recorder) = &manager.output_recorder {
        match tokio::time::timeout_at(deadline, recorder.shutdown_until(deadline.into_std())).await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(error = %error, "terminal output recorder shutdown failed");
                failures.push(error);
            }
            Err(_) => {
                tracing::error!("terminal output recorder shutdown timed out");
                failures.push(AppError::infrastructure("等待终端日志全局 flush 超时"));
            }
        }
    }

    if failures.is_empty() {
        manager.shutdown_complete.store(true, Ordering::Release);
        Ok(())
    } else {
        Err(AppError::infrastructure_with_source(
            "部分终端会话未能完整关闭",
            SessionCleanupSummary {
                failed_count: failures.len(),
            },
        ))
    }
}

/// Closes the write half of the managed writer so the bounded PTY bridge receives EOF and finishes its blocking task.
///
/// @author kongweiguang
pub(super) async fn shutdown_session_writer(
    session: &ManagedSession,
    deadline: Instant,
) -> AppResult<()> {
    if session.writer_shutdown.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let mut writer = tokio::time::timeout_at(deadline, session.writer.lock())
        .await
        .map_err(|_| {
            session.writer_shutdown.store(false, Ordering::Release);
            AppError::infrastructure("等待终端 writer 锁超时")
        })?;
    let result = match tokio::time::timeout_at(deadline, writer.shutdown()).await {
        Ok(result) => result.map_err(io_transport_error),
        Err(_) => Err(AppError::infrastructure("关闭终端 writer 超时")),
    };
    if result.is_err() {
        session.writer_shutdown.store(false, Ordering::Release);
    }
    result
}

/// When the session is terminated, the original output queue should be cleared, and the log writer should be engaged again. All processes must adhere to the same deadline.
///
/// @author kongweiguang
pub(super) async fn finish_output_recording(
    recorder: &dyn SessionOutputRecorder,
    session_id: &SessionId,
    deadline: Instant,
) -> AppResult<()> {
    let result = tokio::time::timeout_at(
        deadline,
        recorder.finish_session(session_id, deadline.into_std()),
    )
    .await
    .map_err(|_| AppError::infrastructure("等待终端日志 flush 超时"))??;
    if result.active {
        return Err(AppError::conflict("终端日志 writer 关闭后仍处于活动状态"));
    }
    if result.truncated {
        tracing::warn!(
            session_id = %session_id,
            first_missing_sequence = ?result.first_missing_sequence,
            failure_reason = ?result.failure_reason,
            "terminal output recording closed with a known gap"
        );
    }
    Ok(())
}

/// Enables only the exact ended-history view after recorder cleanup is known to have failed; transport state stays Closed.
///
/// @author kongweiguang
pub(super) async fn mark_closed_history_recording_failure(session: &ManagedSession) {
    let mut state = session.state.lock().await;
    let current_transport_generation = session.transport_generation.load(Ordering::Acquire);
    let proof_matches = state.close_history_proof.as_ref().is_some_and(|proof| {
        state.info.lifecycle == SessionLifecycle::Closed
            && matches!(
                proof.origin,
                SessionLifecycle::Exited | SessionLifecycle::Failed
            )
            && proof.owner == state.info.owner
            && proof.transport_generation == current_transport_generation
    });
    if proof_matches && let Some(proof) = state.close_history_proof.as_mut() {
        proof.recorder_cleanup_failed = true;
        let revision = state.engine.revision();
        publish_frame_meta_only(session, &mut state, revision, SessionChangeKind::Lifecycle);
    }
}

/// Reclaim transports that are not yet in the registry, to avoid canceling or capacity errors that could lock out callers from closing requests.
///
/// @author kongweiguang
pub(super) async fn close_unpublished_transport(
    control: &Arc<dyn SessionTransportControl>,
    deadline: Instant,
) -> AppResult<()> {
    let close = control.close_until(deadline).await;
    let exit = tokio::time::timeout_at(deadline, control.wait_exit()).await;
    if let Err(error) = &close {
        tracing::error!(error = %error, "unpublished terminal transport close failed");
    }
    if let Err(error) = &exit {
        tracing::error!(error = %error, "unpublished terminal transport exit wait failed");
    }
    match (close, exit) {
        (Ok(()), Ok(Ok(_))) => Ok(()),
        (Err(error), _) => Err(error),
        (Ok(()), Ok(Err(error))) => Err(error),
        (Ok(()), Err(_)) => Err(AppError::infrastructure("等待未发布终端退出超时")),
    }
}

/// After a reconnect fails, update the reason for the failure and then publish the lifecycle change. This ensures that subscribers receive the latest information instead of the old value.
///
/// Canceling actively will not overwrite the existing reasons for disconnection, thus avoiding erasing the original network failures as if they never happened.
///
/// @author kongweiguang
pub(super) async fn mark_reconnect_failed(session: &ManagedSession, failure: Option<&AppError>) {
    let mut state = session.state.lock().await;
    if transition_session_lifecycle(&mut state, SessionLifecycleEvent::ReconnectFailed).is_err() {
        tracing::debug!(
            session_id = %session.session_id,
            lifecycle = ?state.info.lifecycle,
            "ignored stale terminal reconnect failure"
        );
        return;
    }
    state
        .engine
        .invalidate_active_transcript(TranscriptIncompleteReason::Disconnected);
    session
        .shell_integration
        .lock()
        .await
        .end_command_tracking(CommandBlockUnknownReason::Disconnected);
    if let Some(error) = failure
        && error.public_code() != kerminal_application::PublicErrorCode::Cancelled
    {
        session.auto_reconnect.lock().await.last_error = Some(error.public_message().to_owned());
    }
    let revision = state.engine.revision().wrapping_add(1);
    publish_frame_meta_only(session, &mut state, revision, SessionChangeKind::Lifecycle);
}

/// Waits for the reader cleanup of the same session; on timeout the JoinHandle is retained so close/reconnect can finish again.
///
/// @author kongweiguang
pub(super) async fn join_reader(session: &ManagedSession, deadline: Instant) -> AppResult<()> {
    let mut reader_task = tokio::time::timeout_at(deadline, session.reader_task.lock())
        .await
        .map_err(|_| AppError::infrastructure("等待终端 reader 锁超时"))?;
    let Some(task) = reader_task.as_mut() else {
        return Ok(());
    };
    match tokio::time::timeout_at(deadline, task).await {
        Ok(result) => {
            reader_task.take();
            result.map_err(|error| {
                AppError::infrastructure_with_source("终端 reader task 失败", error)
            })
        }
        Err(_) => Err(AppError::infrastructure("等待终端 reader 清理超时")),
    }
}

/// Broadcast the lifecycle change to the subscriber once, to avoid lag in the UI state during automatic reconnection or cancellation in the background.
///
/// @author kongweiguang
pub(super) fn notify_lifecycle_change(session: &ManagedSession) {
    let revision = session.changes.borrow().revision.wrapping_add(1);
    session.changes.send_replace(SessionChange {
        revision,
        kind: SessionChangeKind::Lifecycle,
    });
}
