//! Terminal input is written to the gate, and wheel priority is used for sending messages along with the receipt recovery.
//!
//! @author kongweiguang

use super::*;

///
/// @author kongweiguang
pub(super) async fn write_session_input_with_receipt(
    session: Arc<ManagedSession>,
    bytes: Vec<u8>,
) -> AppResult<TerminalWriteReceipt> {
    zmodem_runtime::ensure_input(&session).await?;
    let input_gate = match session.input_gate.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            interrupt_active_shell_command(&session, COMMAND_INTERRUPT_USER_INPUT).await;
            return Err(AppError::conflict("终端正在执行受管命令，输入未发送"));
        }
    };
    let shell_dialect = *session.shell_dialect.read().await;
    let shell_integration_enabled = *session.shell_integration_enabled.read().await;
    let cancellation = CancellationToken::new();
    let bytes_written = Arc::new(AtomicUsize::new(0));
    let (input_generation, admission) = {
        let state = session.state.lock().await;
        if state.info.lifecycle != SessionLifecycle::Running {
            return Err(AppError::conflict("终端会话当前不可写入"));
        }
        if bytes.is_empty() {
            (None, None)
        } else {
            let mut shell = session.shell_integration.lock().await;
            if shell.pending_input_write.is_some() {
                return Err(AppError::conflict("上一条终端输入仍在有界 writer 队列中"));
            }
            let input_generation_before = shell.input_generation;
            let mut admission = TerminalWriteAdmission {
                session_id: session.session_id.clone(),
                owner: state.info.owner.clone(),
                lifecycle: state.info.lifecycle,
                session_generation: shell.session_generation,
                prompt_epoch: shell.prompt_epoch,
                input_generation_before,
                accepted_input_generation: input_generation_before,
                shell_dialect,
                shell_integration_enabled,
                shell_integration_observed: shell.observed,
                prompt_ready: shell.prompt_ready,
                prompt_line_empty: shell.prompt_ready && !shell.prompt_line_dirty,
                alternate_screen: state.engine.input_modes().alternate_screen,
            };
            let session_generation = shell.session_generation;
            let prompt_epoch = shell.prompt_epoch;
            let generation = mark_shell_input(&mut shell, ShellInputOrigin::External);
            admission.accepted_input_generation = generation;
            shell.pending_input_write = Some(PendingTerminalInputWrite {
                generation,
                cancellation: cancellation.clone(),
                bytes_written: Arc::clone(&bytes_written),
                expected_bytes: bytes.len(),
                session_generation,
                prompt_epoch,
                block_id: None,
                command_finished: false,
                prompt_started_after_command: false,
                prompt_ended_after_command: false,
            });
            (Some(generation), Some(admission))
        }
    };
    drop(input_gate);

    let acknowledged_bytes = bytes.len();
    let result = write_input_bytes(&session, &bytes, &cancellation, &bytes_written).await;
    if let Some(generation) = input_generation {
        finish_terminal_input_write(&session, generation, result.is_err()).await;
    }
    result?;
    Ok(TerminalWriteReceipt {
        acknowledged_bytes,
        admission,
    })
}

/// UI writes the identity check, generation registration, and ordered writer calls within the same session gate.
///
/// For normal inputs, the suggestion context is validated as needed. Submissions through the
/// command panel or command palette bypass the optional validation step, but still share the same
/// owner/generation information. The text entered in the command panel or by pressing Enter is
/// encoded according to the current terminal mode, and then submitted as a single operation.
///
/// @author kongweiguang
pub(super) async fn write_ui_input_inner(
    session: Arc<ManagedSession>,
    request: UiInputWriteRequest,
) -> AppResult<TerminalCommandContext> {
    write_ui_input_inner_with_receipt(session, request)
        .await
        .map(|receipt| receipt.context)
}

/// The actual write path shares the same owner/input gate, returning the command candidate and
/// matched input as a one-time acknowledgment. Focus reports are only written to the same bounded
/// writer after verification, without occupying any command-line resources or affecting the
/// projection process. Focus and the scroll wheel represent temporary inputs that can be discarded;
/// they cannot interrupt the ongoing command execution when it is using a certain gate. The scroll
/// wheel waits for the bounded writer before reading the encoding mode, preventing changes in the
/// mode during queuing periods from causing the output to revert to the old protocol. Isolated IME
/// diagnostics only compare the encoding mode, length, and actual acknowledgment messages, without
/// recording the actual submitted content or resource information.
///
/// @author kongweiguang
pub(super) async fn write_ui_input_inner_with_receipt(
    session: Arc<ManagedSession>,
    request: UiInputWriteRequest,
) -> AppResult<UiTerminalCommandSubmissionReceipt> {
    zmodem_runtime::ensure_input(&session).await?;
    let focus_report = matches!(
        &request.payload,
        UiInputPayload::Event(TerminalInputEvent::Focus(_))
    );
    let wheel_report = matches!(
        &request.payload,
        UiInputPayload::Event(TerminalInputEvent::Wheel { .. })
    );
    let input_guard = match session.input_gate.try_lock() {
        Ok(guard) => Some(guard),
        Err(_) if focus_report || wheel_report => None,
        Err(_) => {
            interrupt_active_shell_command(&session, COMMAND_INTERRUPT_USER_INPUT).await;
            return Err(AppError::conflict("终端正在执行受管命令，UI 输入未发送"));
        }
    };

    let mut wheel_writer = if wheel_report && input_guard.is_some() {
        tokio::time::timeout(TERMINAL_INPUT_WRITE_TIMEOUT, session.writer.lock())
            .await
            .ok()
    } else {
        None
    };
    if wheel_writer.is_some() {
        zmodem_runtime::ensure_input(&session).await?;
    }

    let shell_dialect = *session.shell_dialect.read().await;
    let shell_integration_enabled = *session.shell_integration_enabled.read().await;
    let state = session.state.lock().await;
    let mut shell = session.shell_integration.lock().await;
    let current = terminal_command_context_from_state(
        &session,
        &state,
        &shell,
        shell_dialect,
        shell_integration_enabled,
    );
    if matches!(&request.payload, UiInputPayload::CommandLine(_))
        && !matches!(
            &request.binding.owner,
            kerminal_core::model::sessions::SessionOwner::Ui { .. }
        )
    {
        return Err(AppError::conflict("普通命令行提交仅允许当前可见 UI owner"));
    }
    if !matches!(
        &request.binding.owner,
        kerminal_core::model::sessions::SessionOwner::Ui { .. }
            | kerminal_core::model::sessions::SessionOwner::Agent { .. }
    ) || request.binding.owner != current.owner
        || request.binding.session_generation != current.session_generation
    {
        return Err(AppError::conflict("可见终端输入目标或 generation 已失效"));
    }
    let expected_context_matches = request
        .expected_context
        .is_some_and(|expected| current.version() == expected);
    if request.require_valid_context
        && request.expected_context.is_some()
        && (!expected_context_matches
            || current.availability != TerminalCommandAvailability::Available
            || request.projection != UiInputProjection::Tracked)
    {
        return Err(AppError::conflict("终端命令建议上下文已变化"));
    }
    if state.info.lifecycle != SessionLifecycle::Running {
        return Err(AppError::conflict("终端会话当前不可写入"));
    }
    if input_guard.is_none() || (wheel_report && wheel_writer.is_none()) {
        return Ok(UiTerminalCommandSubmissionReceipt {
            context: current,
            command_associated: false,
        });
    }
    if shell.pending_input_write.is_some() {
        if focus_report || wheel_report {
            return Ok(UiTerminalCommandSubmissionReceipt {
                context: current,
                command_associated: false,
            });
        }
        return Err(AppError::conflict("上一条终端输入仍在有界 writer 队列中"));
    }
    let modes = state.engine.input_modes();
    let text_probe_units = if resize_diagnostics_enabled() {
        match &request.payload {
            UiInputPayload::Event(TerminalInputEvent::Text(text)) => {
                Some(text.encode_utf16().count() as u64)
            }
            _ => None,
        }
    } else {
        None
    };
    if let Some(utf16_units) = text_probe_units {
        tracing::info!(
            event = "TERMINAL_IME_DIAGNOSTIC",
            phase = 30_u64,
            count = utf16_units,
            ime_session_generation = request.binding.session_generation,
            kitty_keyboard_flags = modes.kitty_keyboard_flags
        );
    }
    let encoded = match &request.payload {
        UiInputPayload::Event(event) => encode_input(event, modes),
        UiInputPayload::CommandLine(command) => {
            if (command.contains('\n') || command.contains('\r'))
                && !modes.bracketed_paste
                && !request.allow_unbracketed_multiline
            {
                return Err(AppError::unsupported("目标终端未启用多行安全粘贴模式"));
            }
            let mut bytes = encode_input(&TerminalInputEvent::Paste(command.clone()), modes)
                .ok_or_else(|| AppError::unsupported("当前终端模式不支持粘贴文本"))?;
            let enter = encode_input(
                &TerminalInputEvent::Key(TerminalKeyEvent {
                    key: TerminalKey::Enter,
                    phase: KeyPhase::Press,
                    modifiers: InputModifiers::default(),
                }),
                modes,
            )
            .ok_or_else(|| AppError::unsupported("当前终端模式不支持 Enter 输入"))?;
            bytes.extend_from_slice(&enter);
            Some(bytes)
        }
    };
    if let Some(utf16_units) = text_probe_units {
        tracing::info!(
            event = "TERMINAL_IME_DIAGNOSTIC",
            phase = 31_u64,
            count = utf16_units,
            kitty_keyboard_flags = modes.kitty_keyboard_flags,
            ime_accepted = u64::from(encoded.is_some()),
            bytes = encoded.as_ref().map_or(0, |bytes| bytes.len() as u64)
        );
    }
    if focus_report {
        let Some(bytes) = encoded.filter(|bytes| !bytes.is_empty()) else {
            return Ok(UiTerminalCommandSubmissionReceipt {
                context: current,
                command_associated: false,
            });
        };
        let cancellation = CancellationToken::new();
        let bytes_written = AtomicUsize::new(0);
        drop(shell);
        drop(state);
        // The focus report consists of fixed short protocol frames. The shared input gate and writer lock ensure that commands are executed in the correct order, and they are not registered as part of the user’s edit operations.
        write_input_bytes(&session, &bytes, &cancellation, &bytes_written).await?;
        return Ok(UiTerminalCommandSubmissionReceipt {
            context: terminal_command_context_for(&session).await.1,
            command_associated: false,
        });
    }
    let Some(bytes) = encoded else {
        if !matches!(
            &request.payload,
            UiInputPayload::Event(TerminalInputEvent::Wheel { .. })
        ) {
            shell.pending_command_submission = None;
        }
        return Ok(UiTerminalCommandSubmissionReceipt {
            context: current,
            command_associated: false,
        });
    };
    if bytes.is_empty() {
        shell.pending_command_submission = None;
        return Ok(UiTerminalCommandSubmissionReceipt {
            context: current,
            command_associated: false,
        });
    }

    let first_written = if let Some(writer) = wheel_writer.as_mut() {
        match poll_wheel_first_write(writer, &bytes)
            .await
            .map_err(io_transport_error)?
        {
            None => {
                return Ok(UiTerminalCommandSubmissionReceipt {
                    context: current,
                    command_associated: false,
                });
            }
            Some(0) => return Err(AppError::infrastructure("终端输入 writer 未接受任何字节")),
            Some(written) => written,
        }
    } else {
        0
    };

    let capture_command = request.command_submission.is_some()
        && expected_context_matches
        && current.availability == TerminalCommandAvailability::Available
        && request.projection == UiInputProjection::Tracked
        && matches!(
            &request.binding.owner,
            kerminal_core::model::sessions::SessionOwner::Ui { .. }
        )
        && matches!(
            &request.payload,
            UiInputPayload::Event(event) if is_plain_command_enter(event)
        )
        && bytes.len() == 1
        && (bytes[0] == b'\r' || bytes[0] == b'\n');
    let projection = ui_input_projection_for_write(&request);
    let cancellation = CancellationToken::new();
    let bytes_written = Arc::new(AtomicUsize::new(first_written));
    let session_generation = shell.session_generation;
    let prompt_epoch = shell.prompt_epoch;
    let generation = mark_shell_input(
        &mut shell,
        ShellInputOrigin::Ui {
            projection,
            submitted: match &request.payload {
                UiInputPayload::Event(event) => input_submits_prompt(event),
                UiInputPayload::CommandLine(_) => true,
            },
        },
    );
    shell.pending_command_submission = if capture_command {
        request
            .command_submission
            .map(|command| PendingCommandBlockSubmission {
                session_generation: shell.session_generation,
                prompt_epoch: shell.prompt_epoch,
                input_generation: generation,
                command,
                acknowledged: false,
                block_id: None,
            })
    } else {
        None
    };
    shell.pending_input_write = Some(PendingTerminalInputWrite {
        generation,
        cancellation: cancellation.clone(),
        bytes_written: Arc::clone(&bytes_written),
        expected_bytes: bytes.len(),
        session_generation,
        prompt_epoch,
        block_id: None,
        command_finished: false,
        prompt_started_after_command: false,
        prompt_ended_after_command: false,
    });
    drop(shell);
    drop(state);
    drop(input_guard);

    let result = if let Some(writer) = wheel_writer.as_mut() {
        write_input_bytes_locked(writer, &bytes, &cancellation, &bytes_written).await
    } else {
        write_input_bytes(&session, &bytes, &cancellation, &bytes_written).await
    };
    drop(wheel_writer);
    if let Some(utf16_units) = text_probe_units {
        tracing::info!(
            event = "TERMINAL_IME_DIAGNOSTIC",
            phase = 32_u64,
            count = utf16_units,
            ime_session_generation = session_generation,
            bytes = bytes.len() as u64,
            ime_accepted = u64::from(result.is_ok())
        );
    }
    finish_terminal_input_write(&session, generation, result.is_err()).await;
    result?;
    Ok(UiTerminalCommandSubmissionReceipt {
        context: terminal_command_context_for(&session).await.1,
        command_associated: capture_command,
    })
}

/// It can be seen that UI input involves the submission of ordinary events or commands through a unified writer gateway.
///
/// @author kongweiguang
pub(super) struct UiInputWriteRequest {
    pub(super) binding: UiSessionBinding,
    pub(super) expected_context: Option<TerminalCommandContextVersion>,
    pub(super) projection: UiInputProjection,
    pub(super) payload: UiInputPayload,
    pub(super) command_submission: Option<CommandBlockText>,
    pub(super) require_valid_context: bool,
    /// Only partial updates are sent using the standard multi-line syntax of the “Paste” function. This does not enhance the ability to submit general commands.
    pub(super) allow_unbracketed_multiline: bool,
}

/// Ensure that the encoding boundaries for regular keyboard events and command-line paste operations are clearly defined. This helps prevent the UI from transmitting encoded bytes that bypass the terminal mode.
///
/// @author kongweiguang
pub(super) enum UiInputPayload {
    Event(TerminalInputEvent),
    CommandLine(String),
}

/// The projection chosen by Root after the line editing process is respected. The writer does not
/// rely on the available context to determine the credibility of the text. Actions, command panels,
/// mouse movements, and focus changes are still handled by the adapter. The IME’s pre-edited
/// content does not affect this interface.
///
/// @author kongweiguang
pub(super) fn ui_input_projection_for_write(request: &UiInputWriteRequest) -> UiInputProjection {
    if matches!(
        &request.binding.owner,
        kerminal_core::model::sessions::SessionOwner::Agent { .. }
    ) || matches!(
        &request.payload,
        UiInputPayload::CommandLine(_)
            | UiInputPayload::Event(
                TerminalInputEvent::Mouse(_)
                    | TerminalInputEvent::Wheel { .. }
                    | TerminalInputEvent::Focus(_)
            )
    ) {
        UiInputProjection::Invalidates
    } else {
        request.projection
    }
}

/// Write data block by block, and release the exact number of bytes before flushing. This ensures that the reader only processes complete entries, without having to wait for any incomplete inputs.
///
/// @author kongweiguang
pub(super) async fn write_input_bytes(
    session: &ManagedSession,
    bytes: &[u8],
    cancellation: &CancellationToken,
    bytes_written: &AtomicUsize,
) -> AppResult<()> {
    let mut writer = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            return Err(AppError::conflict("终端输入上下文在写入期间已变化"));
        }
        writer = session.writer.lock() => writer,
    };
    zmodem_runtime::ensure_input(session).await?;
    write_input_bytes_locked(&mut writer, bytes, cancellation, bytes_written).await
}

/// The roller emits an alarm only during the first poll when writing can be performed immediately.
/// If no write occurs, it can be safely discarded. During the waiting period, the screen generation
/// is invalidated. The immediate poll occurs within the terminal state lock; when in the Pending
/// state, it synchronously probes to release any uncommitted writes, without waiting across the
/// Pending state.
///
/// @author kongweiguang
pub(super) async fn poll_wheel_first_write(
    writer: &mut std::pin::Pin<Box<dyn AsyncWrite + Send + 'static>>,
    bytes: &[u8],
) -> std::io::Result<Option<usize>> {
    std::future::poll_fn(|context| {
        std::task::Poll::Ready(match writer.as_mut().poll_write(context, bytes) {
            std::task::Poll::Ready(result) => result.map(Some),
            std::task::Poll::Pending => match writer.as_mut().poll_flush(context) {
                std::task::Poll::Ready(Err(error)) => Err(error),
                std::task::Poll::Ready(Ok(())) | std::task::Poll::Pending => Ok(None),
            },
        })
    })
    .await
}

/// Reuse the existing write count as an offset, ensuring that after the first write, the complete frame is sent continuously while maintaining the semantics of cancel and timeout.
///
/// Apply a bounded timeout for each individual write and flush operation, preventing a half-open
/// SSH connection or a blocked PTY from occupying `writer` indefinitely and `input_gate`. This will
/// prevent subsequent input operations, reconnections, or closures from being delayed.
///
/// @author kongweiguang
pub(super) async fn write_input_bytes_locked(
    writer: &mut std::pin::Pin<Box<dyn AsyncWrite + Send + 'static>>,
    bytes: &[u8],
    cancellation: &CancellationToken,
    bytes_written: &AtomicUsize,
) -> AppResult<()> {
    let mut offset = bytes_written.load(Ordering::Acquire);
    while offset < bytes.len() {
        if cancellation.is_cancelled() {
            return Err(input_write_cancelled(offset));
        }
        let written = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(input_write_cancelled(offset));
            }
            result = tokio::time::timeout(TERMINAL_INPUT_WRITE_TIMEOUT, writer.write(&bytes[offset..])) => match result {
                Ok(Ok(written)) => written,
                Ok(Err(error)) if offset > 0 => {
                    return Err(AppError::outcome_unknown_with_source(
                        "终端输入已部分发送，最终结果未知",
                        error,
                    ));
                }
                Ok(Err(error)) => return Err(io_transport_error(error)),
                Err(_) if offset > 0 => {
                    return Err(AppError::outcome_unknown(
                        "终端输入已部分发送，写入超时，最终结果未知",
                    ));
                }
                Err(_) => return Err(AppError::timeout("终端输入写入超时")),
            },
        };
        if written == 0 {
            return Err(if offset > 0 {
                AppError::outcome_unknown("终端输入已部分发送，最终结果未知")
            } else {
                AppError::infrastructure("终端输入 writer 未接受任何字节")
            });
        }
        offset += written;
        bytes_written.store(offset, Ordering::Release);
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            Err(input_write_cancelled(offset))
        }
        result = tokio::time::timeout(TERMINAL_INPUT_WRITE_TIMEOUT, writer.flush()) => match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) if offset > 0 => Err(AppError::outcome_unknown_with_source(
                "终端输入已发送但 flush 失败，最终结果未知",
                error,
            )),
            Ok(Err(error)) => Err(io_transport_error(error)),
            Err(_) if offset > 0 => Err(AppError::outcome_unknown(
                "终端输入已发送但 flush 超时，最终结果未知",
            )),
            Err(_) => Err(AppError::timeout("终端输入 flush 超时")),
        },
    }
}

/// Allow for safe retries when no bytes are sent to the transport. If some data is written, an error must be reported.
///
/// @author kongweiguang
pub(super) fn input_write_cancelled(bytes_written: usize) -> AppError {
    if bytes_written == 0 {
        AppError::conflict("终端输入上下文在写入期间已变化，未发送输入")
    } else {
        AppError::outcome_unknown("终端输入已部分发送，最终结果未知")
    }
}

/// For regular inputs, the original semantic of “conservative failure” remains unchanged. It is recommended to explicitly pass zero bytes as a way to restore credentials.
///
/// @author kongweiguang
pub(super) async fn finish_terminal_input_write(
    session: &ManagedSession,
    generation: u64,
    failed: bool,
) {
    finish_terminal_input_write_with_recovery(session, generation, failed, None).await;
}

/// Cancel the original write-off ticket and associate it with ACK; only those that have been
/// canceled within the same context and are indeed zero bytes can be re-requested for snapshot. The
/// input age will not be fallbacked, nor will the old projections be made trustworthy. Partial
/// writes, external inputs, and cross-prompts remain conservative and ineffective.
///
/// @author kongweiguang
pub(super) async fn finish_terminal_input_write_with_recovery(
    session: &ManagedSession,
    generation: u64,
    failed: bool,
    recovery: Option<&UnwrittenSuggestionRecovery>,
) {
    let mut state = session.state.lock().await;
    let mut shell = session.shell_integration.lock().await;
    let mut command_block_changed = false;
    let recover_unwritten_suggestion = failed
        && recovery.is_some_and(|recovery| {
            state.info.lifecycle == SessionLifecycle::Running
                && state.info.session_id == recovery.binding.session_id
                && state.info.owner == recovery.binding.owner
                && session.transport_generation.load(Ordering::Acquire)
                    == recovery.transport_generation
                && shell.session_generation == recovery.binding.session_generation
                && shell.prompt_epoch == recovery.prompt_epoch
                && shell.input_generation == generation
                && shell.observed
                && shell.prompt_started
                && shell.prompt_ready
                && !shell.prompt_submission_sent
                && !shell.external_input_since_prompt
                && !state.engine.input_modes().alternate_screen
                && shell
                    .active_command
                    .as_ref()
                    .is_none_or(|active| active.cancellation.is_cancelled())
                && shell.pending_input_write.as_ref().is_some_and(|pending| {
                    pending.generation == generation
                        && pending.session_generation == recovery.binding.session_generation
                        && pending.prompt_epoch == recovery.prompt_epoch
                        && pending.cancellation.is_cancelled()
                        && pending.bytes_written.load(Ordering::Acquire) == 0
                })
        });
    let failed_in_current_prompt = shell
        .pending_input_write
        .as_ref()
        .filter(|pending| pending.generation == generation)
        .is_some_and(|pending| {
            pending.session_generation == shell.session_generation
                && pending.prompt_epoch == shell.prompt_epoch
        });
    if shell
        .pending_input_write
        .as_ref()
        .is_some_and(|pending| pending.generation == generation)
    {
        shell.pending_input_write = None;
        if recover_unwritten_suggestion {
            if let Some(recovery) = recovery {
                shell.prompt_line_dirty = recovery.prompt_line_dirty;
            }
            shell.ui_input_projection_valid = false;
        } else if failed && failed_in_current_prompt {
            shell.external_input_since_prompt = true;
            shell.ui_input_projection_valid = false;
        }
    }
    if shell
        .pending_command_submission
        .as_ref()
        .is_some_and(|pending| pending.input_generation == generation)
    {
        if failed {
            if let Some(pending) = shell
                .pending_command_submission
                .take()
                .filter(|pending| pending.input_generation == generation)
                && let Some(id) = pending.block_id
                && let Some(block) = shell.command_blocks.iter_mut().find(|block| block.id == id)
            {
                block.command =
                    CommandBlockText::Unknown(CommandBlockTextUnknownReason::WriteNotAcknowledged);
                command_block_changed = true;
            }
        } else {
            let attached = shell
                .pending_command_submission
                .as_ref()
                .filter(|pending| pending.input_generation == generation)
                .and_then(|pending| pending.block_id.map(|id| (id, pending.command.clone())));
            if let Some(pending) = shell.pending_command_submission.as_mut()
                && pending.input_generation == generation
            {
                pending.acknowledged = true;
            }
            if let Some((id, command)) = attached {
                if let Some(block) = shell.command_blocks.iter_mut().find(|block| block.id == id) {
                    block.command = command;
                    command_block_changed = true;
                }
                shell.pending_command_submission = None;
            }
        }
    }
    if command_block_changed {
        shell.bump_command_block_revision();
        drop(shell);
        publish_frame_now(session, &mut state, SessionChangeKind::Output);
    }
}
