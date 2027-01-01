//! 终端读泵、批次交付、8ms 尾部刷新与退出/故障状态收口。
//!
//! @author kongweiguang

use super::*;

impl SessionManager {
    /// 在注入的 Tokio runtime 上消费有界 PTY 输出；日志、解析、响应与关闭仍顺序处理，条件合并不截断 reader。
    ///
    /// @author kongweiguang
    /// 原始 SSH 读取与终端视图共用一个所有者，传输结束后才能交还尾随输出。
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
            // reader 被异常中止时也要取消子任务，不能留下脱离会话的响铃 owner。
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
            // 门控只读当前代 EditingRuntime；重连替换后旧 reader 的克隆会因代次不符自动失效。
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
            // 回写失败后留给读泵确认真实退出的绝对截止时间；Some 表示不再向坏 writer 交付。
            // 只对已识别的 SSH 当前代启用，避免把任意 I/O 错误猜成可重连的断线。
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
                        // 回写已失败时仍解析剩余普通前缀并发布通知，只不再写坏 writer。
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
                            // 只在首次写失败时建立确认 deadline，不重复延长。
                            confirmation_deadline.get_or_insert(Instant::now() + close_wait);
                        }
                        // EOF 已确认读端结束：即使回写失败也交给 wait_exit 取得 typed 结果，
                        // 由现有重连门禁决定是否重试，而不是把写失败本身当成断线。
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
                        // 回写失败后继续按原顺序解析、记录日志、推进帧与发布通知，
                        // 但不再向已经失败的 writer 重试，避免背压挂住或误判断线。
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
                            // 只登记首个失败时刻；确认窗口到期后仍按原失败路径收口。
                            if exit_confirmation_deadline.is_none() {
                                // 停止合批但保留私有帧过滤，保证定时读取不会丢弃跨 await 暂存的字节。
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

    /// 在独立受管 task 中观察 native child；状态确认后只启动非破坏性 release，不结束 reader/writer。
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

/// 一个批次内累积的可见输出结果；transport 写入、关闭与变更发布都延迟到批次末尾。
#[derive(Default)]
pub(super) struct ReaderBatchDelivery {
    pub(super) writes: Vec<Vec<u8>>,
    pub(super) close_requested: bool,
    pub(super) title_changed: bool,
    /// 任一片段产生了 shell/转录事件；这类批次不能只靠 Title 通知消费者。
    pub(super) had_events: bool,
}

/// 批次交付所需的 transport 上下文；_reader 侧状态与 output_recorder 仍由调用方持有。
#[derive(Clone, Copy)]
pub(super) struct ReaderDeliveryContext<'a> {
    pub(super) output_recorder: Option<&'a Arc<dyn SessionOutputRecorder>>,
    pub(super) control: &'a dyn SessionTransportControl,
    pub(super) transport_generation: u64,
    pub(super) close_wait: Duration,
    pub(super) editing_invalidated: bool,
    /// 回写失败后仍交付输出，但不再向坏 writer 重试 PTY 响应。
    pub(super) write_responses: bool,
}

/// 交付一个 reader 批次的可见输出与私有帧：同一状态守护内保持 VT 与帧认证的原始顺序，
/// 批次末尾只发布一次变更，释放状态后才写 PTY 响应，隐藏/恢复之间的中间重绘不会对外可见。
///
/// `write_responses` 为 false 时仍完成解析、日志、帧生命周期和通知，只跳过已失败 writer 的
/// parser 响应，保证 SSH 断线确认窗口内不丢失输出也不重复撞坏 transport。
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
            // 帧偏移来自同一过滤结果，防御性截断避免异常偏移越界后重复处理尾部字节。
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
            // 编辑接受/失效或任一解析事件都可能改变可见状态，不能用 Title 覆盖；只有
            // 纯标题变化的批次保留既有 Title 语义，其余仍按 Output 唤醒消费者。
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

/// 在批次已持有的会话状态锁内处理一个可见片段；只登记 PTY 响应和关闭请求，
/// transport 写入留到批次结束后，避免持锁等待 I/O。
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

/// 将 VT 响应按序写回对应 transport；施加有界 deadline 防止半开 SSH 连接拖住 reader 主循环。
///
/// opt-in 只摘录首个 CPR 坐标，且不能把它当作 native resize 确认。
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

/// 发布与当前 transport generation 匹配的原生退出状态，并只为首次观察建立共享收尾 deadline。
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

/// 在同一绝对 deadline 内 join native-exit observer；超时保留 JoinHandle 供关闭或重连重试。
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

/// reader EOF 后使用 native exit 首次建立的同一 deadline 完成输入收口、transport drain 与状态确认。
///
/// @author kongweiguang
pub(super) async fn mark_reader_exit(
    session: &ManagedSession,
    control: &dyn SessionTransportControl,
    transport_generation: u64,
    close_wait: Duration,
    confirmation_deadline: Option<Instant>,
) -> Option<AppError> {
    // 回写失败后的确认窗口沿用首次失败建立的绝对 deadline，writer 收尾不能延长总预算。
    let fallback_deadline = confirmation_deadline.unwrap_or_else(|| Instant::now() + close_wait);
    let mut failure = None;
    match tokio::time::timeout_at(fallback_deadline, control.observe_child_exit()).await {
        Ok(Ok(Some(status))) => {
            if let Some(deadline) =
                publish_native_child_exit(session, transport_generation, status, fallback_deadline)
                    .await
            {
                // EOF 已证明管道读端结束；Unsupported 可安全降级到 drain 后显式 Close。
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

    // EOF 表示 writer bridge 不再能被 PTY 读取；只在此处关闭 app 写半部，保留 native writer 到此刻。
    if let Err(error) = shutdown_session_writer(session, deadline).await {
        failure.get_or_insert(error);
    }
    let observed_status = match tokio::time::timeout_at(deadline, control.wait_exit()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(error)) => {
            // 回写已失败时 writer shutdown 错误先记录；wait_exit 的 typed 断线必须覆盖它，
            // 否则自动重连门禁会把这次真实断线误判为普通写失败。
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

/// 把当前 transport 的 reader I/O 失败发布为 failed；退役门禁和 generation 一起隔离旧 owner 回执。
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

/// parser response 写失败本身不足以证明连接已断；只让已识别 SSH 当前代的读泵继续确认。
///
/// 退役中的旧代、已换代、非 SSH 目标和已离开 Running 的会话仍走原立即失败路径，
/// 不把任意 I/O 错误当成可重试的远端断线。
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

/// parser response 写失败只影响当前 transport；旧 generation 在退役门禁中不得污染 Starting owner。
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
