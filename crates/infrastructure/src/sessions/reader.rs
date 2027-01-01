//! Terminal readback, batch delivery, 8ms interval for updating status information, and handling exit/fault conditions.
//!
//! @author kongweiguang

use super::*;

impl SessionManager {
    /// Consumes bounded PTY output on the injected Tokio runtime; logging, parsing, response and close are still processed in order, and condition merging must not truncate the reader.
    ///
    /// @author kongweiguang
    /// In the original SSH implementation, the ownership of the file is shared with the terminal’s view. The file must be returned to its original state after the transmission is completed.
    pub(super) fn spawn_reader(
        &self,
        session: Arc<ManagedSession>,
        reader: std::pin::Pin<Box<dyn AsyncRead + Send + 'static>>,
        cancellation: CancellationToken,
        control: Arc<dyn SessionTransportControl>,
        transport_generation: u64,
        coalesce_cursor: bool,
    ) -> JoinHandle<()> {
        let maximum_chunk = self.config.read_chunk_bytes.clamp(1, 1024 * 1024);
        let close_wait = self.config.close_wait;
        let output_recorder = self.output_recorder.clone();
        let manager = self.clone();
        self.runtime.spawn(async move {
            let session_generation = session.shell_session_generation();
            let bell_stop = CancellationToken::new();
            // When the reader is abruptly terminated, the sub-task should also be canceled. There should be no ringing notifications left that indicate the task has left the session.
            let _bell_stop_guard = bell_stop.clone().drop_guard();
            let bell_worker = tokio::spawn({
                let publisher = session.host_signals.clone();
                let session_id = session.session_id.clone();
                let cancellation = bell_stop.clone();
                async move {
                    publisher
                        .run_bells(session_id, session_generation, cancellation)
                        .await
                }
            });
            let mut buffer = vec![0_u8; maximum_chunk];
            // Gating only reads the current generation. Reconnecting will replace the clone of the old reader, but the clone will automatically become invalid due to mismatched generations.
            let bash_probe = editing_runtime::BashProbeGate::new(
                Arc::clone(&session.shell_editing),
                transport_generation,
            );
            let mut reader =
                SessionOutputReader::new(reader, cancellation.clone(), coalesce_cursor)
                    .with_bash_probe(Some(bash_probe));
            if zmodem_runtime::enabled(&session).await {
                reader.enable_zmodem();
            }
            // The absolute deadline left after the write-back failure, to ensure that the read pump
            // can accurately detect a real exit; "Some" indicates that no more data will be
            // delivered to the faulty writer. This feature is only enabled for identified SSH
            // generations, to avoid misinterpreting any I/O errors as potentially reconnectionable
            // disconnections.
            let mut exit_confirmation_deadline: Option<Instant> = None;
            let mut pending_frame_deadline: Option<Instant> = None;
            loop {
                let event = match (exit_confirmation_deadline, pending_frame_deadline) {
                    (Some(deadline), _) => {
                        match tokio::time::timeout_at(deadline, reader.read(&mut buffer)).await {
                            Ok(event) => event,
                            Err(_) => {
                                let mut state = session.state.lock().await;
                                flush_pending_frame(&session, &mut state);
                                drop(state);
                                cancellation.cancel();
                                mark_writer_failure(&session, transport_generation).await;
                                break;
                            }
                        }
                    }
                    (None, Some(frame_deadline)) => {
                        tokio::select! {
                            event = reader.read(&mut buffer) => event,
                            _ = tokio::time::sleep_until(frame_deadline) => {
                                let mut state = session.state.lock().await;
                                flush_pending_frame(&session, &mut state);
                                pending_frame_deadline = session.frame_slot.pending_deadline();
                                continue;
                            }
                        }
                    }
                    (None, None) => reader.read(&mut buffer).await,
                };
                match event {
                    ReaderEvent::Cancelled => break,
                    ReaderEvent::End => {
                        let remaining = reader.finish();
                        // Even if the write operation fails, the remaining regular prefixes will still be parsed and notifications will be sent. Only bad writers will not be allowed to be written to anymore.
                        let write_responses = exit_confirmation_deadline.is_none();
                        let mut confirmation_deadline = exit_confirmation_deadline;
                        let context = ReaderDeliveryContext {
                            output_recorder: output_recorder.as_ref(),
                            control: control.as_ref(),
                            transport_generation,
                            close_wait,
                            editing_invalidated: false,
                            write_responses,
                        };
                        if deliver_reader_batch(&session, &remaining, &[], context)
                            .await
                            .is_err()
                        {
                            if !ssh_parser_failure_keeps_reader(&session, transport_generation)
                                .await
                            {
                                cancellation.cancel();
                                mark_writer_failure(&session, transport_generation).await;
                                break;
                            }
                            // A confirmation deadline is only established during the first attempt at writing; it is not extended repeatedly.
                            confirmation_deadline.get_or_insert(Instant::now() + close_wait);
                        }
                        // EOF has confirmed that the read end has ended: Even if the write
                        // operation fails, it will be handed over to wait_exit to obtain a typed
                        // result. Whether to retry or not is determined by the currently
                        // reconnecting gate, rather than treating the write failure as a
                        // disconnection.
                        {
                            let mut state = session.state.lock().await;
                            flush_pending_frame(&session, &mut state);
                        }
                        if let Some(error) = mark_reader_exit(
                            &session,
                            control.as_ref(),
                            transport_generation,
                            close_wait,
                            confirmation_deadline,
                        )
                        .await
                        {
                            tracing::debug!(
                                session_id = %session.session_id,
                                error = %error,
                                "terminal reader ended without a confirmed exit status"
                            );
                            let lifecycle = session.state.lock().await.info.lifecycle;
                            if lifecycle != SessionLifecycle::Exited {
                                manager
                                    .schedule_auto_reconnect(Arc::clone(&session), error)
                                    .await;
                            }
                        }
                        break;
                    }
                    ReaderEvent::Failed(error) => {
                        let remaining = reader.finish();
                        let write_responses = exit_confirmation_deadline.is_none();
                        let context = ReaderDeliveryContext {
                            output_recorder: output_recorder.as_ref(),
                            control: control.as_ref(),
                            transport_generation,
                            close_wait,
                            editing_invalidated: false,
                            write_responses,
                        };
                        if deliver_reader_batch(&session, &remaining, &[], context)
                            .await
                            .is_err()
                            && !ssh_parser_failure_keeps_reader(&session, transport_generation)
                                .await
                        {
                            cancellation.cancel();
                            mark_writer_failure(&session, transport_generation).await;
                            break;
                        }
                        {
                            let mut state = session.state.lock().await;
                            flush_pending_frame(&session, &mut state);
                        }
                        mark_reader_failure(&session, transport_generation, error).await;
                        break;
                    }
                    ReaderEvent::Data(filtered) => {
                        // If the write operation fails, the system will continue to process the
                        // data in the original order, log the events, and send notifications.
                        // However, no more retries will be attempted on those writers that have
                        // already failed, to avoid causing additional stress or misjudgments due to
                        // repeated attempts.
                        let write_responses = exit_confirmation_deadline.is_none();
                        let detected = reader.take_zmodem();
                        let write_responses = write_responses && detected.is_none();
                        let editing_invalidated = filtered.overflowed
                            && editing_runtime::invalidate(&session, transport_generation);
                        let context = ReaderDeliveryContext {
                            output_recorder: output_recorder.as_ref(),
                            control: control.as_ref(),
                            transport_generation,
                            close_wait,
                            editing_invalidated,
                            write_responses,
                        };
                        let batch_result = deliver_reader_batch(
                            &session,
                            &filtered.visible,
                            &filtered.frames,
                            context,
                        )
                        .await;
                        pending_frame_deadline = session.frame_slot.pending_deadline();
                        if batch_result.is_err() {
                            if !ssh_parser_failure_keeps_reader(&session, transport_generation)
                                .await
                            {
                                cancellation.cancel();
                                mark_writer_failure(&session, transport_generation).await;
                                break;
                            }
                            // Only the first failure moment is registered; if the confirmation window expires, the system will still attempt to recover using the original failed path.
                            if exit_confirmation_deadline.is_none() {
                                // Stop merging batches, but keep the private frame filtering enabled. This ensures that timed reads will not discard any bytes stored during the await phase.
                                reader.disable_coalescing();
                                exit_confirmation_deadline = Some(Instant::now() + close_wait);
                            }
                        }
                        if let Some((handshake, pending)) = detected
                            && exit_confirmation_deadline.is_none()
                        {
                            let (terminal, end) = zmodem_runtime::run(
                                &session,
                                transport_generation,
                                &cancellation,
                                handshake,
                                pending,
                                reader.zmodem_reader(),
                            )
                            .await;
                            reader.resume_zmodem(terminal, end);
                        }
                    }
                }
            }
            bell_stop.cancel();
            if let Err(error) = bell_worker.await {
                tracing::warn!(%error, "terminal bell worker failed");
            }
        })
    }

    /// Observes the native child in a dedicated managed task; after state confirmation only a non-destructive release is started, without terminating reader/writer.
    ///
    /// @author kongweiguang
    pub(super) fn spawn_child_exit_observer(
        &self,
        session: Arc<ManagedSession>,
        control: Arc<dyn SessionTransportControl>,
        transport_generation: u64,
    ) -> JoinHandle<()> {
        let close_wait = self.config.close_wait;
        self.runtime.spawn(async move {
            match control.observe_child_exit().await {
                Ok(Some(status)) => {
                    let candidate_deadline = Instant::now() + close_wait;
                    let Some(deadline) = publish_native_child_exit(
                        &session,
                        transport_generation,
                        status,
                        candidate_deadline,
                    )
                    .await
                    else {
                        return;
                    };
                    match tokio::time::timeout_at(
                        deadline,
                        control.release_after_child_exit_until(deadline),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => tracing::debug!(
                            event = "LOCAL_PTY_NATURAL_RELEASE_UNAVAILABLE_OR_FAILED",
                            code = error.public_code().as_str(),
                            "native child exited; output reader retains its owner"
                        ),
                        Err(_) => tracing::warn!(
                            event = "LOCAL_PTY_NATURAL_RELEASE_TIMEOUT",
                            code = "timeout",
                            "native child exited; PTY release owner remains pending"
                        ),
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    event = "SESSION_NATIVE_EXIT_OBSERVATION_FAILED",
                    code = error.public_code().as_str(),
                    "transport could not confirm a native child exit"
                ),
            }
        })
    }
}

/// The cumulative visible output results for a particular batch. Operations such as writing data to the transport system, closing connections, and making changes to the release schedule are all delayed until the end of the batch.
#[derive(Default)]
pub(super) struct ReaderBatchDelivery {
    pub(super) writes: Vec<Vec<u8>>,
    pub(super) close_requested: bool,
    pub(super) title_changed: bool,
    /// Any of these segments can trigger shell/transcription events. These batches cannot rely solely on the title to inform consumers.
    pub(super) had_events: bool,
}

/// Transport context needed for batch delivery; _reader-side state and the output_recorder remain owned by the caller.
#[derive(Clone, Copy)]
pub(super) struct ReaderDeliveryContext<'a> {
    pub(super) output_recorder: Option<&'a Arc<dyn SessionOutputRecorder>>,
    pub(super) control: &'a dyn SessionTransportControl,
    pub(super) transport_generation: u64,
    pub(super) close_wait: Duration,
    pub(super) editing_invalidated: bool,
    /// Even if the write operation fails, the output will still be delivered. However, no further attempts will be made to send PTY responses to the faulty writer.
    pub(super) write_responses: bool,
}

/// Deliver the visible output and private frames to a specific batch of readers. Within the same
/// state management system, the original order of VT and frame authentication should be maintained.
/// Only one change per batch will be published at the end of the batch. The PTY response is sent
/// only after the state has been released. Any intermediate rendering changes between
/// hiding/recovering phases will not be visible to external parties.
///
/// When `write_responses` is false, parsing, logging, frame lifecycle management, and notification
/// operations still proceed as normal. Only those parsers that have already encountered errors will
/// respond. This ensures that no output is lost, and no duplicate attempts to communicate with the
/// transport occur during the SSH connection termination process.
///
/// @author kongweiguang
pub(super) async fn deliver_reader_batch(
    session: &ManagedSession,
    visible: &[u8],
    frames: &[kerminal_terminal::shell_editing::ShellEditingFrame],
    context: ReaderDeliveryContext<'_>,
) -> AppResult<()> {
    let mut delivery = ReaderBatchDelivery::default();
    let mut delivered = false;
    let mut accepted = false;
    {
        let mut state = session.state.lock().await;
        let mut offset = 0;
        for frame in frames {
            // The frame offsets come from the same filtering results. Protective truncation is used to prevent abnormal offsets from causing repeated processing of the last bytes of the frame.
            let boundary = frame.visible_offset.min(visible.len());
            delivered |= deliver_visible_segment(
                session,
                &mut state,
                &visible[offset..boundary],
                context.output_recorder,
                context.transport_generation,
                &mut delivery,
            )
            .await;
            accepted |= editing_runtime::accept_frame_locked(
                session,
                &state,
                context.transport_generation,
                &frame.payload,
            )
            .await;
            offset = boundary;
        }
        delivered |= deliver_visible_segment(
            session,
            &mut state,
            &visible[offset..],
            context.output_recorder,
            context.transport_generation,
            &mut delivery,
        )
        .await;
        if delivered || accepted || context.editing_invalidated {
            // Editing the acceptance/rejection status, or changing any parsing events, can affect
            // the visible state of the component. The “Title” field cannot be used to override
            // these changes. Only batches where there is a change in the title retain the original
            // semantic meaning; all other batches continue to trigger consumers based on the
            // “Output” field.
            let output_change = accepted || context.editing_invalidated || delivery.had_events;
            let title_only = delivery.title_changed && !output_change;
            let _ = publish_reader_batch(session, &mut state, title_only);
        }
    }
    if context.write_responses {
        write_parser_responses(session, delivery.writes, context.close_wait).await?;
    }
    if delivery.close_requested
        && let Err(error) = context
            .control
            .close_until(Instant::now() + context.close_wait)
            .await
    {
        tracing::warn!(error = %error, "terminal parser close request failed");
    }
    Ok(())
}

/// Process a visible segment within the session lock held by the batch; only register PTY responses
/// and close requests. Write operations should be performed after the batch is completed to avoid
/// waiting for I/O while holding the lock.
///
/// @author kongweiguang
pub(super) async fn deliver_visible_segment(
    session: &ManagedSession,
    state: &mut SessionState,
    bytes: &[u8],
    output_recorder: Option<&Arc<dyn SessionOutputRecorder>>,
    transport_generation: u64,
    delivery: &mut ReaderBatchDelivery,
) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let sequence = session
        .output_sequence
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1);
    if let Some(recorder) = output_recorder
        && let OutputRecordResult::Failed {
            first_missing_sequence,
            reason,
        } = recorder.try_record_output(&session.session_id, sequence, bytes)
    {
        tracing::warn!(session_id = %session.session_id, first_missing_sequence, ?reason,
            "terminal session log stopped at bounded output queue boundary");
    }
    let diagnostic = if resize_diagnostics_enabled()
        && matches!(&state.info.target, SessionTarget::Ssh(_))
        && claim_resize_reader_diagnostic_chunk(&session.resize_diagnostic_reader_budget)
    {
        Some(ResizeReaderDiagnosticContext {
            session_sequence: session.resize_diagnostic_session_sequence,
            transport_generation,
            resize_generation: session.resize_diagnostic_generation.load(Ordering::Acquire),
            reader_sequence: sequence,
            chunk_bytes: bytes.len() as u64,
        })
    } else {
        None
    };
    let before = diagnostic.map(|_| (state.engine.size(), state.engine.revision()));
    let output = state.engine.process_output(bytes);
    let after = diagnostic.map(|_| (state.engine.size(), state.engine.revision()));
    let session_generation = session.shell_session_generation();
    session.host_signals.publish_output(
        &session.session_id,
        session_generation,
        output.host_events,
        output.bell_count,
    );
    apply_terminal_output_events(
        session,
        &output.events,
        state.info.lifecycle == SessionLifecycle::Running,
    )
    .await;
    if let Some(((context, before), after)) = diagnostic.zip(before).zip(after) {
        log_resize_reader_diagnostic(context, 20, before.0, before.1);
        log_resize_reader_diagnostic(context, 21, after.0, after.1);
    }
    delivery.title_changed |= output.title_changed.is_some();
    delivery.had_events |= !output.events.is_empty();
    delivery.close_requested |= output.close_requested;
    delivery.writes.extend(output.pty_writes);
    true
}

/// Writes VT responses back to the corresponding transport in order; a bounded deadline prevents half-open SSH connections from stalling the reader main loop.
///
/// The opt-in mechanism only extracts the first coordinate in the CPR sequence. This cannot be used as a confirmation for native resizing operations.
///
/// @author kongweiguang
pub(super) async fn write_parser_responses(
    session: &ManagedSession,
    writes: Vec<Vec<u8>>,
    write_timeout: Duration,
) -> AppResult<()> {
    if writes.is_empty() {
        return Ok(());
    }
    let resize_generation = resize_diagnostics_enabled()
        .then(|| session.resize_diagnostic_generation.load(Ordering::Relaxed))
        .filter(|generation| *generation > 0);
    if let Some(resize_generation) = resize_generation {
        let transport_generation = session.transport_generation.load(Ordering::Acquire);
        for bytes in &writes {
            if let Some((row, column)) = parse_cursor_position_report(bytes)
                && claim_resize_cpr_diagnostic_generation(
                    &session.resize_diagnostic_cpr_generation,
                    resize_generation,
                )
            {
                log_resize_cpr_diagnostic(
                    session.resize_diagnostic_session_sequence,
                    transport_generation,
                    resize_generation,
                    row,
                    column,
                );
            }
        }
    }
    let deadline = Instant::now() + write_timeout;
    let mut writer = tokio::time::timeout_at(deadline, session.writer.lock())
        .await
        .map_err(|_| AppError::timeout("等待终端回写 writer 锁超时"))?;
    if zmodem_runtime::ensure_input(session).await.is_err() {
        return Ok(());
    }
    for bytes in writes {
        tokio::time::timeout_at(deadline, writer.write_all(&bytes))
            .await
            .map_err(|_| AppError::timeout("终端 VT 响应写入超时"))?
            .map_err(io_transport_error)?;
    }
    tokio::time::timeout_at(deadline, writer.flush())
        .await
        .map_err(|_| AppError::timeout("终端 VT 响应 flush 超时"))?
        .map_err(io_transport_error)
}

/// Publishes the native exit state matching the current transport generation, and establishes the shared teardown deadline only on first observation.
///
/// @author kongweiguang
pub(super) async fn publish_native_child_exit(
    session: &ManagedSession,
    transport_generation: u64,
    status: SessionExitStatus,
    candidate_deadline: Instant,
) -> Option<Instant> {
    if session.transport_generation.load(Ordering::Acquire) != transport_generation {
        return None;
    }
    let mut state = session.state.lock().await;
    if session.transport_generation.load(Ordering::Acquire) != transport_generation {
        return None;
    }

    let mut changed = false;
    match state.info.lifecycle {
        SessionLifecycle::Running => {
            if transition_session_lifecycle(&mut state, SessionLifecycleEvent::TransportExited)
                .is_err()
            {
                return None;
            }
            changed = true;
            session.shell_integration.lock().await.host_command_started = None;
        }
        SessionLifecycle::Exited | SessionLifecycle::Failed => {}
        SessionLifecycle::Starting | SessionLifecycle::Closing | SessionLifecycle::Closed => {
            return None;
        }
    }
    if state.info.exit_status.is_none() {
        state.info.exit_status = Some(status);
        changed = true;
    }
    let deadline = {
        let mut stored = session.native_exit_deadline.lock().await;
        *stored.get_or_insert(candidate_deadline)
    };
    if changed {
        let revision = state.engine.revision().wrapping_add(1);
        publish_frame_meta_only(session, &mut state, revision, SessionChangeKind::Lifecycle);
    }
    Some(deadline)
}

/// Joins the native-exit observer within the same absolute deadline; on timeout the JoinHandle is retained for close or reconnect retry.
///
/// @author kongweiguang
pub(super) async fn join_child_exit_observer(
    session: &ManagedSession,
    deadline: Instant,
) -> AppResult<()> {
    let mut observer = tokio::time::timeout_at(deadline, session.child_exit_task.lock())
        .await
        .map_err(|_| AppError::timeout("等待 native child observer 锁"))?;
    let Some(task) = observer.as_mut() else {
        return Ok(());
    };
    match tokio::time::timeout_at(deadline, task).await {
        Ok(Ok(())) => {
            observer.take();
            Ok(())
        }
        Ok(Err(error)) => {
            observer.take();
            Err(AppError::infrastructure_with_source(
                "native child observer task 失败",
                error,
            ))
        }
        Err(_) => Err(AppError::timeout("等待 native child observer 收尾")),
    }
}

/// After reader EOF, use the same deadline first established by native exit to finish input draining, transport drain and state confirmation.
///
/// @author kongweiguang
pub(super) async fn mark_reader_exit(
    session: &ManagedSession,
    control: &dyn SessionTransportControl,
    transport_generation: u64,
    close_wait: Duration,
    confirmation_deadline: Option<Instant>,
) -> Option<AppError> {
    // The confirmation window after the write-back failure follows the same absolute deadline set during the first failure. The writer’s cleanup cannot extend the total budget.
    let fallback_deadline = confirmation_deadline.unwrap_or_else(|| Instant::now() + close_wait);
    let mut failure = None;
    match tokio::time::timeout_at(fallback_deadline, control.observe_child_exit()).await {
        Ok(Ok(Some(status))) => {
            if let Some(deadline) =
                publish_native_child_exit(session, transport_generation, status, fallback_deadline)
                    .await
            {
                // EOF has been determined to represent the end of the pipeline. “Unsupported” can be safely downgraded to “drain” before explicitly closing the stream.
                if let Err(error) = control.release_after_child_exit_until(deadline).await
                    && error.public_code() != kerminal_application::PublicErrorCode::Unsupported
                {
                    tracing::debug!(
                        event = "LOCAL_PTY_NATURAL_RELEASE_RETRY_FAILED",
                        code = error.public_code().as_str(),
                        "reader reached EOF; final worker join still owns PTY cleanup"
                    );
                }
            }
        }
        Ok(Ok(None)) => {}
        Ok(Err(error)) => {
            failure = Some(error);
        }
        Err(_) => {
            failure = Some(AppError::timeout("等待 native child exit 观察"));
        }
    }
    let deadline = session
        .native_exit_deadline
        .lock()
        .await
        .unwrap_or(fallback_deadline);

    // EOF means the writer bridge can no longer be read by the PTY; only here close the app write half, keeping the native writer until this point.
    if let Err(error) = shutdown_session_writer(session, deadline).await {
        failure.get_or_insert(error);
    }
    let observed_status = match tokio::time::timeout_at(deadline, control.wait_exit()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(error)) => {
            // When the write operation fails, record the error message first. The typed disconnect
            // from wait_exit must cover this error; otherwise, the gate will automatically
            // reconnect, and the actual disconnect will be misdiagnosed as a normal write failure.
            if confirmation_deadline.is_some() && error.is_retryable_remote_disconnect() {
                failure = Some(error);
            } else {
                failure.get_or_insert(error);
            }
            None
        }
        Err(_) => {
            failure.get_or_insert_with(|| AppError::timeout("等待终端 drain 和 worker 回收"));
            None
        }
    };
    if let Err(error) = join_child_exit_observer(session, deadline).await {
        failure.get_or_insert(error);
    }

    let mut state = session.state.lock().await;
    match state.info.lifecycle {
        SessionLifecycle::Running => {
            let event = if observed_status.is_some() {
                SessionLifecycleEvent::TransportExited
            } else {
                SessionLifecycleEvent::TransportFailed
            };
            if let Err(stale) = transition_session_lifecycle(&mut state, event) {
                tracing::debug!(?stale, "ignored stale terminal reader EOF transition");
                return failure;
            }
            if let Some(status) = observed_status {
                state.info.exit_status = Some(status);
            }
        }
        SessionLifecycle::Exited | SessionLifecycle::Failed => {
            if state.info.exit_status.is_none() {
                state.info.exit_status = observed_status;
            }
        }
        SessionLifecycle::Starting | SessionLifecycle::Closing | SessionLifecycle::Closed => {
            tracing::debug!(
                lifecycle = ?state.info.lifecycle,
                "ignored stale terminal reader EOF transition"
            );
            return failure;
        }
    }
    state
        .engine
        .invalidate_active_transcript(TranscriptIncompleteReason::Disconnected);
    session
        .shell_integration
        .lock()
        .await
        .end_command_tracking(CommandBlockUnknownReason::Disconnected);
    if state.info.lifecycle == SessionLifecycle::Failed
        && let Some(error) = &failure
    {
        session.auto_reconnect.lock().await.last_error = Some(error.public_message().to_owned());
    }
    let revision = state.engine.revision().wrapping_add(1);
    publish_frame_meta_only(session, &mut state, revision, SessionChangeKind::Lifecycle);
    failure
}

/// Publishes reader I/O failure of the current transport as failed; the retirement gate and generation together isolate stale owner receipts.
///
/// @author kongweiguang
pub(super) async fn mark_reader_failure(
    session: &ManagedSession,
    transport_generation: u64,
    error: std::io::Error,
) {
    let retirement = session.retiring_transport_generation.lock().await;
    if *retirement == Some(transport_generation)
        || session.transport_generation.load(Ordering::Acquire) != transport_generation
    {
        tracing::debug!(
            session_id = %session.session_id,
            transport_generation,
            "ignored terminal reader failure from stale or retiring transport"
        );
        return;
    }
    let mut state = session.state.lock().await;
    if transition_session_lifecycle(&mut state, SessionLifecycleEvent::TransportFailed).is_err() {
        tracing::debug!(
            session_id = %session.session_id,
            transport_generation,
            lifecycle = ?state.info.lifecycle,
            "ignored stale terminal reader failure"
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
        .end_command_tracking(CommandBlockUnknownReason::ReaderFailed);
    tracing::debug!(error = %error, "terminal reader failed");
    session.auto_reconnect.lock().await.last_error =
        Some(io_transport_error(error).public_message().to_owned());
    let revision = state.engine.revision().wrapping_add(1);
    publish_frame_meta_only(session, &mut state, revision, SessionChangeKind::Lifecycle);
}

/// The failure to write the parser response does not necessarily indicate a connection breakdown. It’s sufficient to allow the currently identified SSH read pump to continue its operations.
///
/// Session that are in retirement, have been replaced, do not belong to SSH, or have stopped
/// running will still follow the original failure path. No I/O errors will be considered retryable
/// due to remote disconnection.
///
/// @author kongweiguang
pub(super) async fn ssh_parser_failure_keeps_reader(
    session: &ManagedSession,
    transport_generation: u64,
) -> bool {
    if session.transport_generation.load(Ordering::Acquire) != transport_generation {
        return false;
    }
    {
        let retirement = session.retiring_transport_generation.lock().await;
        if *retirement == Some(transport_generation) {
            return false;
        }
    }
    let state = session.state.lock().await;
    matches!(state.info.target, SessionTarget::Ssh(_))
        && state.info.lifecycle == SessionLifecycle::Running
}

/// A parser response write failure affects only the current transport; old generations must not pollute the Starting owner through the retirement gate.
///
/// @author kongweiguang
pub(super) async fn mark_writer_failure(session: &ManagedSession, transport_generation: u64) {
    let retirement = session.retiring_transport_generation.lock().await;
    if *retirement == Some(transport_generation)
        || session.transport_generation.load(Ordering::Acquire) != transport_generation
    {
        tracing::debug!(
            session_id = %session.session_id,
            transport_generation,
            "ignored terminal writer failure from stale or retiring transport"
        );
        return;
    }
    let mut state = session.state.lock().await;
    if transition_session_lifecycle(&mut state, SessionLifecycleEvent::TransportFailed).is_err() {
        tracing::debug!(
            session_id = %session.session_id,
            transport_generation,
            lifecycle = ?state.info.lifecycle,
            "ignored stale terminal writer failure"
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
        .end_command_tracking(CommandBlockUnknownReason::WriterFailed);
    session.auto_reconnect.lock().await.last_error = Some("终端输出通道写入失败或超时".to_owned());
    let revision = state.engine.revision().wrapping_add(1);
    publish_frame_meta_only(session, &mut state, revision, SessionChangeKind::Lifecycle);
}
