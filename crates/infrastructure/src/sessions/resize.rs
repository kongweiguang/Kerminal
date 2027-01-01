//! Terminal size adjustment, transport compensation, and opt-in size resizing functionality.
//!
//! @author kongweiguang

use super::*;

/// Caller must hold the session operation gate; this helper preserves the engine-first transport ACK and compensation contract.
///
/// @author kongweiguang
pub(super) async fn resize_session_locked(
    session: &ManagedSession,
    size: TerminalSize,
    terminal_limits: TerminalLimits,
) -> AppResult<()> {
    TerminalEngine::validate_size(size, terminal_limits).map_err(engine_error)?;
    let control = session.control.read().await.clone();
    let diagnostics_enabled = resize_diagnostics_enabled();
    let native_process_id = if diagnostics_enabled {
        session.process_id.read().await.unwrap_or_default()
    } else {
        0
    };
    let (old_size, diagnostic_context, cursor_before, cursor_after) = {
        let mut state = session.state.lock().await;
        if state.info.lifecycle != SessionLifecycle::Running {
            return Err(AppError::conflict("终端会话当前不能调整尺寸"));
        }
        let old_size = state.info.size;
        let target_kind = SessionTargetKind::from_target(&state.info.target);
        let diagnostics_requested = diagnostics_enabled
            && matches!(
                target_kind,
                SessionTargetKind::Local | SessionTargetKind::Ssh
            );
        let transport_kind = match target_kind {
            SessionTargetKind::Local => 0,
            SessionTargetKind::Ssh => 1,
            _ => 2,
        };
        let reader_sequence_before = session.output_sequence.load(Ordering::Acquire);
        let cursor_before = diagnostics_requested
            .then(|| sample_resize_diagnostic_cursor(&state.engine, reader_sequence_before));
        state.engine.resize(size).map_err(engine_error)?;
        let reader_sequence_after = session.output_sequence.load(Ordering::Acquire);
        let diagnostic_context = diagnostics_requested.then(|| {
            let resize_generation = session
                .resize_diagnostic_generation
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            session
                .resize_diagnostic_cpr_generation
                .store(resize_generation, Ordering::Release);
            if target_kind == SessionTargetKind::Ssh {
                reset_resize_reader_diagnostic_budget(&session.resize_diagnostic_reader_budget);
            }
            ResizeDiagnosticContext {
                session_sequence: session.resize_diagnostic_session_sequence,
                transport_generation: session.transport_generation.load(Ordering::Acquire),
                resize_generation,
                native_process_id,
                transport_kind,
                old_size,
                new_size: size,
            }
        });
        let cursor_after = diagnostics_requested
            .then(|| sample_resize_diagnostic_cursor(&state.engine, reader_sequence_after));
        publish_frame_now(session, &mut state, SessionChangeKind::Resized);
        (old_size, diagnostic_context, cursor_before, cursor_after)
    };
    if let (Some(context), Some(before), Some(after)) =
        (diagnostic_context, cursor_before, cursor_after)
    {
        log_resize_engine_diagnostic(context, 0, before);
        log_resize_engine_diagnostic(context, 1, after);
    }

    if let Some(context) = diagnostic_context {
        log_resize_transport_diagnostic(
            context,
            2,
            size,
            None,
            session.output_sequence.load(Ordering::Acquire),
        );
    }
    let primary_started = Instant::now();
    let primary_result = control.resize(size).await;
    if let Some(context) = diagnostic_context {
        log_resize_transport_diagnostic(
            context,
            if primary_result.is_ok() { 3 } else { 4 },
            size,
            Some(primary_started.elapsed()),
            session.output_sequence.load(Ordering::Acquire),
        );
    }
    if let Err(primary_error) = primary_result {
        if let Err(engine_error) = restore_resize_engine(session, old_size).await {
            return Err(AppError::infrastructure_with_source(
                "本地终端网格恢复失败；transport 尺寸未确认",
                engine_error.with_source(primary_error),
            ));
        }
        if resize_lifecycle_is_ended(session.state.lock().await.info.lifecycle) {
            return Err(AppError::conflict("会话已结束，未提交尺寸变更").with_source(primary_error));
        }

        if let Some(context) = diagnostic_context {
            log_resize_transport_diagnostic(
                context,
                5,
                old_size,
                None,
                session.output_sequence.load(Ordering::Acquire),
            );
        }
        let compensation_started = Instant::now();
        let compensation_result = control.resize(old_size).await;
        if let Some(context) = diagnostic_context {
            log_resize_transport_diagnostic(
                context,
                if compensation_result.is_ok() { 6 } else { 7 },
                old_size,
                Some(compensation_started.elapsed()),
                session.output_sequence.load(Ordering::Acquire),
            );
        }
        return match compensation_result {
            Ok(()) => {
                let lifecycle = session.state.lock().await.info.lifecycle;
                if resize_lifecycle_is_ended(lifecycle) {
                    Err(AppError::conflict("会话已结束，未提交尺寸变更").with_source(primary_error))
                } else {
                    Err(AppError::infrastructure_with_source(
                        "终端尺寸调整失败，已恢复到原尺寸",
                        primary_error,
                    ))
                }
            }
            Err(recovery_error) => {
                let lifecycle = session.state.lock().await.info.lifecycle;
                if resize_lifecycle_is_ended(lifecycle) {
                    Err(AppError::conflict("会话已结束，未提交尺寸变更")
                        .with_source(recovery_error.with_source(primary_error)))
                } else {
                    tracing::error!(
                        session_id = %session.session_id,
                        primary_error = %primary_error,
                        recovery_error = %recovery_error,
                        "terminal resize failed and the confirmed transport size could not be restored"
                    );
                    Err(AppError::infrastructure_with_source(
                        "终端尺寸状态未确认；请检查会话后显式重试",
                        recovery_error.with_source(primary_error),
                    ))
                }
            }
        };
    }

    let lifecycle_after_native = {
        let mut state = session.state.lock().await;
        if state.info.lifecycle != SessionLifecycle::Running {
            state.info.lifecycle
        } else {
            state.info.size = size;
            publish_frame_now(session, &mut state, SessionChangeKind::Resized);
            SessionLifecycle::Running
        }
    };
    if lifecycle_after_native == SessionLifecycle::Running {
        return Ok(());
    }

    if let Err(engine_error) = restore_resize_engine(session, old_size).await {
        return Err(AppError::infrastructure_with_source(
            "会话状态变化后本地终端网格恢复失败",
            engine_error,
        ));
    }
    let lifecycle_after_restore = session.state.lock().await.info.lifecycle;
    if resize_lifecycle_is_ended(lifecycle_after_restore) {
        return Err(AppError::conflict("会话已结束，未提交尺寸变更"));
    }
    if let Some(context) = diagnostic_context {
        log_resize_transport_diagnostic(
            context,
            5,
            old_size,
            None,
            session.output_sequence.load(Ordering::Acquire),
        );
    }
    let compensation_started = Instant::now();
    let compensation_result = control.resize(old_size).await;
    if let Some(context) = diagnostic_context {
        log_resize_transport_diagnostic(
            context,
            if compensation_result.is_ok() { 6 } else { 7 },
            old_size,
            Some(compensation_started.elapsed()),
            session.output_sequence.load(Ordering::Acquire),
        );
    }
    match compensation_result {
        Ok(()) => {
            let lifecycle = session.state.lock().await.info.lifecycle;
            if resize_lifecycle_is_ended(lifecycle) {
                Err(AppError::conflict("会话已结束，未提交尺寸变更"))
            } else if lifecycle_after_native == SessionLifecycle::Failed
                || lifecycle == SessionLifecycle::Failed
            {
                Err(AppError::infrastructure(
                    "终端传输已发生故障；尺寸未提交，原尺寸补偿已确认",
                ))
            } else {
                Err(AppError::conflict(
                    "终端会话在调整尺寸期间已停止，原尺寸已恢复",
                ))
            }
        }
        Err(recovery_error) => {
            let lifecycle = session.state.lock().await.info.lifecycle;
            if resize_lifecycle_is_ended(lifecycle) {
                Err(AppError::conflict("会话已结束，未提交尺寸变更").with_source(recovery_error))
            } else {
                tracing::error!(
                    session_id = %session.session_id,
                    recovery_error = %recovery_error,
                    "terminal stopped during resize and the confirmed transport size could not be restored"
                );
                Err(AppError::infrastructure_with_source(
                    "终端会话已停止且尺寸状态未确认；请检查会话后显式重试",
                    recovery_error,
                ))
            }
        }
    }
}

/// The association key for one-time opt-in resizing operations includes both the current size and the desired new size. The session number is not exposed; instead, a random SessionId is used instead.
#[derive(Clone, Copy)]
pub(super) struct ResizeDiagnosticContext {
    pub(super) session_sequence: u64,
    pub(super) transport_generation: u64,
    pub(super) resize_generation: u64,
    pub(super) native_process_id: u32,
    pub(super) transport_kind: u64,
    pub(super) old_size: TerminalSize,
    pub(super) new_size: TerminalSize,
}

/// The resize operation only updates the cursor coordinates, dimensions, revision number, and reader’s position. The visible text remains unchanged.
#[derive(Clone, Copy)]
pub(super) struct ResizeDiagnosticCursor {
    pub(super) row: u16,
    pub(super) column: u16,
    pub(super) revision: u64,
    pub(super) size: TerminalSize,
    pub(super) reader_sequence: u64,
}

/// The reader diagnosis only saves the digital sequence number of the same session and the chunk length, without saving the output bytes.
#[derive(Clone, Copy)]
pub(super) struct ResizeReaderDiagnosticContext {
    pub(super) session_sequence: u64,
    pub(super) transport_generation: u64,
    pub(super) resize_generation: u64,
    pub(super) reader_sequence: u64,
    pub(super) chunk_bytes: u64,
}

/// Samples the visible cursor via TerminalEngine's pure getter without changing the user scrollback viewport or cache.
///
/// @author kongweiguang
pub(super) fn sample_resize_diagnostic_cursor(
    engine: &TerminalEngine,
    reader_sequence: u64,
) -> ResizeDiagnosticCursor {
    let (row, column) = engine.diagnostic_cursor_position();
    ResizeDiagnosticCursor {
        row,
        column,
        revision: engine.revision(),
        size: engine.size(),
        reader_sequence,
    }
}

/// The system records the values of the engine before and after resizing. It does not record the
/// actual lines of data, commands, headers, or the original VT bytes. The phase indicator is
/// represented as follows: 0/1 for engine before/after; 2/3/4 for primary resize requests, ACK
/// responses, or errors; 5/6/7 for compensation requests, ACK responses, or errors. The
/// transportKind indicator is set to 0 for Local, and 1 for SSH. The local PTY adapter uses numbers
/// 8/9/10 to indicate native call/ACK/error responses, while the SSH reader uses numbers 20/21 to
/// indicate the differences before and after processing processOutput data.
///
/// @author kongweiguang
pub(super) fn log_resize_engine_diagnostic(
    context: ResizeDiagnosticContext,
    phase: u64,
    cursor: ResizeDiagnosticCursor,
) {
    tracing::info!(
        event = "TERMINAL_RESIZE_DIAGNOSTIC",
        phase,
        session_sequence = context.session_sequence,
        transport_generation = context.transport_generation,
        resize_generation = context.resize_generation,
        transport_kind = context.transport_kind,
        native_process_id = context.native_process_id,
        reader_sequence = cursor.reader_sequence,
        engine_columns = u64::from(cursor.size.columns()),
        engine_rows = u64::from(cursor.size.rows()),
        old_columns = u64::from(context.old_size.columns()),
        old_rows = u64::from(context.old_size.rows()),
        old_pixel_width = u64::from(context.old_size.pixel_width()),
        old_pixel_height = u64::from(context.old_size.pixel_height()),
        new_columns = u64::from(context.new_size.columns()),
        new_rows = u64::from(context.new_size.rows()),
        new_pixel_width = u64::from(context.new_size.pixel_width()),
        new_pixel_height = u64::from(context.new_size.pixel_height()),
        cursor_row = u64::from(cursor.row),
        cursor_column = u64::from(cursor.column),
        engine_revision = cursor.revision,
    );
}

/// Records requests, acknowledgments, errors, and compensation targets related to session transport. Detailed error messages are kept in the call chain, without being logged in the logs.
///
/// @author kongweiguang
pub(super) fn log_resize_transport_diagnostic(
    context: ResizeDiagnosticContext,
    phase: u64,
    target: TerminalSize,
    elapsed: Option<Duration>,
    reader_sequence: u64,
) {
    let elapsed_ms = elapsed
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default();
    tracing::info!(
        event = "TERMINAL_RESIZE_DIAGNOSTIC",
        phase,
        session_sequence = context.session_sequence,
        transport_generation = context.transport_generation,
        resize_generation = context.resize_generation,
        transport_kind = context.transport_kind,
        native_process_id = context.native_process_id,
        reader_sequence,
        old_columns = u64::from(context.old_size.columns()),
        old_rows = u64::from(context.old_size.rows()),
        new_columns = u64::from(context.new_size.columns()),
        new_rows = u64::from(context.new_size.rows()),
        target_columns = u64::from(target.columns()),
        target_rows = u64::from(target.rows()),
        target_pixel_width = u64::from(target.pixel_width()),
        target_pixel_height = u64::from(target.pixel_height()),
        elapsed_present = u64::from(elapsed.is_some()),
        elapsed_ms,
    );
}

/// The grid size and revision levels of the limited number of reader samples are recorded. Stages 20/21 correspond to the state before and after processing.
///
/// @author kongweiguang
pub(super) fn log_resize_reader_diagnostic(
    context: ResizeReaderDiagnosticContext,
    phase: u64,
    size: TerminalSize,
    revision: u64,
) {
    tracing::info!(
        event = "TERMINAL_RESIZE_DIAGNOSTIC",
        phase,
        transport_kind = 1_u64,
        session_sequence = context.session_sequence,
        transport_generation = context.transport_generation,
        resize_generation = context.resize_generation,
        reader_sequence = context.reader_sequence,
        chunk_bytes = context.chunk_bytes,
        engine_columns = u64::from(size.columns()),
        engine_rows = u64::from(size.rows()),
        engine_revision = revision,
    );
}

/// Each time the SSH command is used to adjust the size, the fixed budget is reset, and the number of diagnostic outputs is limited to 16 read chunks.
///
/// @author kongweiguang
pub(super) fn reset_resize_reader_diagnostic_budget(remaining: &AtomicU64) {
    remaining.store(MAX_RESIZE_DIAGNOSTIC_READER_CHUNKS, Ordering::Release);
}

/// With CAS, only a limited number of samples can be collected. Once these samples are used up, no more queues will be generated, and no more diagnostic events will be assigned.
///
/// @author kongweiguang
pub(super) fn claim_resize_reader_diagnostic_chunk(remaining: &AtomicU64) -> bool {
    remaining
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_sub(1)
        })
        .is_ok()
}

/// CPR records keep only coordinates and in-process session/transport/resize sequence numbers, enabling correlation without exposing session IDs.
///
/// @author kongweiguang
pub(super) fn log_resize_cpr_diagnostic(
    session_sequence: u64,
    transport_generation: u64,
    resize_generation: u64,
    row: u16,
    column: u16,
) {
    tracing::info!(
        event = "TERMINAL_CPR_DIAGNOSTIC",
        session_sequence,
        transport_generation,
        resize_generation,
        cpr_row = u64::from(row),
        cpr_column = u64::from(column),
    );
}

/// Only the complete CSI row generated by the engine is recognized. Other VT responses are not sampled at all.
///
/// @author kongweiguang
pub(super) fn parse_cursor_position_report(bytes: &[u8]) -> Option<(u16, u16)> {
    let coordinates = bytes.strip_prefix(b"\x1b[")?.strip_suffix(b"R")?;
    let separator = coordinates.iter().position(|byte| *byte == b';')?;
    if coordinates[separator + 1..].contains(&b';') {
        return None;
    }
    let row = parse_cpr_coordinate(&coordinates[..separator])?;
    let column = parse_cpr_coordinate(&coordinates[separator + 1..])?;
    Some((row, column))
}

/// Constrain the decimal coordinates of CPR to non-zero u16 values. Additional characters, overflow situations, and non-standard response types are not allowed.
///
/// @author kongweiguang
pub(super) fn parse_cpr_coordinate(digits: &[u8]) -> Option<u16> {
    if digits.is_empty() || digits.iter().any(|digit| !digit.is_ascii_digit()) {
        return None;
    }
    let value = digits.iter().try_fold(0_u32, |value, digit| {
        value
            .checked_mul(10)?
            .checked_add(u32::from(digit.saturating_sub(b'0')))
    })?;
    u16::try_from(value)
        .ok()
        .filter(|coordinate| *coordinate > 0)
}

/// Each time the size is changed, only one subsequent CPR can be associated with it. This ensures that any queries related to terminals that are no longer relevant are not attributed to the previous size changes.
///
/// @author kongweiguang
pub(super) fn claim_resize_cpr_diagnostic_generation(pending: &AtomicU64, generation: u64) -> bool {
    generation > 0
        && pending
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

/// Only during the short state lock period should the VT grid be restored to its last known state,
/// and a new revision should be published. Whether transport compensation is valid or not is
/// determined by the caller. These two steps are designed to ensure that only the historical state
/// is restored after a natural exit occurs, thereby avoiding sending requests to already completed
/// controls, or escalating a normal exit as a infrastructure failure.
///
/// @author kongweiguang
pub(super) async fn restore_resize_engine(
    session: &ManagedSession,
    confirmed_size: TerminalSize,
) -> AppResult<()> {
    let mut state = session.state.lock().await;
    state.engine.resize(confirmed_size).map_err(engine_error)?;
    publish_frame_now(session, &mut state, SessionChangeKind::Resized);
    Ok(())
}

/// Only Exited/Closed prove resize has no live transport left to call safely; Failed keeps the real failure classification.
///
/// @author kongweiguang
pub(super) fn resize_lifecycle_is_ended(lifecycle: SessionLifecycle) -> bool {
    matches!(
        lifecycle,
        SessionLifecycle::Exited | SessionLifecycle::Closed
    )
}
