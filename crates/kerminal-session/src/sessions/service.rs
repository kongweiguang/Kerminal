//! `SessionService` Contract implementation; read the zero-lock directly from the snapshot on the hot path. `FrameSlot`
//!
//! @author kongweiguang

use super::*;

#[async_trait]
impl SessionService for SessionManager {
    /// Subscribe to the fixed-capacity broadcasts of the same manager. Slow consumers can continue to receive these broadcasts after observing any potential delays.
    ///
    /// @author kongweiguang
    fn subscribe_host_signals(&self) -> broadcast::Receiver<TerminalHostSignal> {
        self.host_signals.subscribe()
    }

    /// Clear the engine history and unfinished command timers, and immediately wake up the snapshot consumer.
    ///
    /// @author kongweiguang
    async fn clear_scrollback(&self, session_id: SessionId) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        state.engine.clear_history();
        session.shell_integration.lock().await.host_command_started = None;
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// Atomically re-verifies the visible owner/generation under the same session and shell locks before clearing screen and history, eliminating the reconnect race between check and clear.
    ///
    /// @author kongweiguang
    async fn clear_scrollback_ui(&self, binding: UiSessionBinding) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        let mut state = session.state.lock().await;
        let mut shell = session.shell_integration.lock().await;
        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端清理目标或 generation 已失效"));
        }

        state.engine.clear_history();
        shell.host_command_started = None;
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// Finding and scrolling through results is done within the same engine, thereby avoiding situations where the output changes after the historical data has been updated, leading to incorrect results.
    ///
    /// @author kongweiguang
    async fn jump_prompt(&self, session_id: SessionId, previous: bool) -> AppResult<Option<usize>> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        let offset = if previous {
            state.engine.previous_prompt_scroll_offset()
        } else {
            state.engine.next_prompt_scroll_offset()
        };
        if let Some(offset) = offset {
            state.engine.scroll_to_offset(offset);
            publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        }
        Ok(offset)
    }

    /// The multiplexing engine has completed the transcription process, and all UTF-8 byte boundaries have been properly handled. As a result, the incomplete output of active commands is no longer displayed.
    ///
    /// @author kongweiguang
    async fn last_command_output(
        &self,
        session_id: SessionId,
        max_bytes: usize,
    ) -> AppResult<Option<String>> {
        let session = self.session(&session_id).await?;
        let state = session.state.lock().await;
        Ok(state.engine.last_command_output(max_bytes))
    }

    /// Establish a unique terminal session through the injected multi-protocol factory.
    ///
    /// @author kongweiguang
    async fn create(&self, request: CreateSessionRequest) -> AppResult<SessionInfo> {
        SessionManager::create(self, request).await
    }

    /// Passes the UI or MCP cancellation token straight to the provider so unpublished PTYs or remote channels can be closed.
    ///
    /// @author kongweiguang
    async fn create_cancellable(
        &self,
        request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        SessionManager::create_cancellable(self, request, cancellation).await
    }

    /// Provide the pre-allocated IDs for internal recovery purposes to the registry gateway and the manager-owned tasks.
    ///
    /// @author kongweiguang
    async fn create_with_session_id(
        &self,
        request: CreateSessionRequest,
        session_id: SessionId,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        SessionManager::create_with_session_id(self, request, session_id, cancellation).await
    }

    /// Uses the caller's one-shot factory but reuses the manager's capacity, cancellation, publication and cleanup ownership.
    ///
    /// @author kongweiguang
    async fn create_with_transport_factory(
        &self,
        request: CreateSessionRequest,
        factory: Arc<dyn SessionTransportFactory>,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        SessionManager::create_with_transport_factory(self, request, factory, cancellation).await
    }

    /// First, copy the snapshot of the live handle and release the registry lock. Then, read the asynchronous status one by one to avoid locking across await operations.
    ///
    /// @author kongweiguang
    async fn list(&self, filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .live
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut result = Vec::new();
        for session in sessions {
            let state = session.state.lock().await;
            if filter
                .owner
                .as_ref()
                .is_some_and(|owner| owner != &state.info.owner)
                || filter
                    .target
                    .as_ref()
                    .is_some_and(|target| target != &state.info.target)
            {
                continue;
            }
            result.push(state.info.clone());
        }
        Ok(result)
    }

    /// Returns runtime information actually confirmed by the transport and OSC tracker, never guessing shell type or startup script path.
    ///
    /// @author kongweiguang
    async fn runtime_metadata(&self, session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        let session = self.session(&session_id).await?;
        let shell_dialect = *session.shell_dialect.read().await;
        let process_id = *session.process_id.read().await;
        let shell_integration_enabled = *session.shell_integration_enabled.read().await;
        let shell = session.shell_integration.lock().await;
        Ok(SessionRuntimeMetadata {
            process_id,
            shell_dialect,
            shell_integration_enabled,
            shell_integration_observed: shell.observed,
            prompt_ready: shell.prompt_ready,
        })
    }

    /// Non-view calls only process the actual shell markers, owners, and input generations.
    ///
    /// @author kongweiguang
    async fn terminal_command_context(
        &self,
        session_id: SessionId,
    ) -> AppResult<TerminalCommandContext> {
        let session = self.session(&session_id).await?;
        Ok(terminal_command_context_for(&session).await.1)
    }

    /// The workbench checks the owner, lifecycle, and generation under the same state lock to prevent errors in read-only bindings due to reconnections.
    ///
    /// @author kongweiguang
    async fn terminal_view_context(
        &self,
        session_id: SessionId,
        owner: SessionOwner,
    ) -> AppResult<Option<(SessionLifecycle, Option<TerminalCommandContext>)>> {
        let session = match self.session(&session_id).await {
            Ok(session) => session,
            Err(error)
                if error.public_code() == kerminal_application::PublicErrorCode::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let (lifecycle, context) = terminal_command_context_for(&session).await;
        Ok((context.owner == owner).then(|| {
            let context = matches!(
                lifecycle,
                SessionLifecycle::Running | SessionLifecycle::Failed | SessionLifecycle::Exited
            )
            .then_some(context);
            (lifecycle, context)
        }))
    }

    /// The verification of capability handshake and command lifecycle is separated. It allows for the restoration of invalid UI projections through real shell snapshots.
    ///
    /// @author kongweiguang
    async fn shell_editing_availability(
        &self,
        binding: UiSessionBinding,
    ) -> AppResult<kerminal_application::sessions::ShellEditingAvailability> {
        let session = self.session(&binding.session_id).await?;
        Ok(editing_runtime::availability(&session, &binding).await)
    }

    /// Only send negotiated read-only probes to the target connection. No old inputs are returned in case of version changes or cancellations.
    ///
    /// @author kongweiguang
    async fn request_shell_editing_snapshot(
        &self,
        binding: UiSessionBinding,
        cancellation: CancellationToken,
    ) -> AppResult<kerminal_application::sessions::ShellEditingSnapshot> {
        let session = self.session(&binding.session_id).await?;
        editing_runtime::request(session, binding, cancellation).await
    }

    /// Perform bounded append and read-back operations on the original snapshot, without automatically executing or replaying commands.
    ///
    /// @author kongweiguang
    async fn append_shell_editing_suffix(
        &self,
        snapshot: kerminal_application::sessions::ShellEditingSnapshot,
        suffix: String,
        cancellation: CancellationToken,
    ) -> AppResult<kerminal_application::sessions::ShellEditingSnapshot> {
        let session = self.session(&snapshot.binding.session_id).await?;
        editing_runtime::append(session, snapshot, suffix, cancellation).await
    }

    /// Protocol bytes are written to the single writer queue without any modification. Locks are used to ensure that the calls within the same session are executed in the correct order.
    ///
    /// @author kongweiguang
    /// Only the caller who originally bound to the split pane will be projected for the corresponding transmission.
    async fn zmodem_status(&self, binding: UiSessionBinding) -> AppResult<Option<ZmodemStatus>> {
        let session = self.session(&binding.session_id).await?;
        Ok(zmodem_runtime::status(&session, &binding).await)
    }

    /// Submit confirmations or cancellations using the complete generation and operation ID. Expired panel operations are prohibited.
    async fn respond_zmodem(
        &self,
        binding: UiSessionBinding,
        id: u64,
        decision: ZmodemDecision,
    ) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        zmodem_runtime::respond(&session, &binding, id, decision).await
    }

    async fn write(&self, session_id: SessionId, bytes: Vec<u8>) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        write_session_input_with_receipt(session, bytes)
            .await
            .map(|_| ())
    }

    /// Admit the previous state of the shell managed by the atomic return manager, and reuse the unique ordered pipeline for raw writes.
    ///
    /// @author kongweiguang
    async fn write_with_receipt(
        &self,
        session_id: SessionId,
        bytes: Vec<u8>,
    ) -> AppResult<TerminalWriteReceipt> {
        let session = self.session(&session_id).await?;
        write_session_input_with_receipt(session, bytes).await
    }

    /// A unique settings snapshot provided by the consumption combination root; cancels the wait-for-reconnect token for each session when canceled.
    ///
    /// @author kongweiguang
    async fn set_auto_reconnect_enabled(&self, enabled: bool) -> AppResult<()> {
        self.update_auto_reconnect_setting(enabled).await
    }

    /// Encodes keys, IME input, paste operations, mouse events, and focus changes based on the current engine negotiation mode.
    ///
    /// @author kongweiguang
    async fn write_input(&self, session_id: SessionId, event: TerminalInputEvent) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let modes = session.state.lock().await.engine.input_modes();
        if let Some(bytes) = encode_input(&event, modes) {
            self.write(session_id, bytes).await?;
        }
        Ok(())
    }

    /// Writes events precisely bound to the visible UI/Agent owner into the shared writer; Agent input always invalidates the suggestion projection.
    ///
    /// @author kongweiguang
    async fn write_ui_input(
        &self,
        request: UiTerminalInputRequest,
    ) -> AppResult<TerminalCommandContext> {
        let session = self.session(&request.binding.session_id).await?;
        write_ui_input_inner(
            session,
            UiInputWriteRequest {
                binding: request.binding,
                expected_context: request.expected_context,
                projection: request.projection,
                payload: UiInputPayload::Event(request.event),
                command_submission: None,
                require_valid_context: true,
                allow_unbracketed_multiline: false,
            },
        )
        .await
    }

    /// Review the current UI bindings within the unique “Writer Gate” mechanism. Submit both the command text and the Enter key simultaneously.
    ///
    /// Does not check prompt readiness, so the command palette is not limited to shell integration scenarios; failure may mean partial delivery, so the caller must not replay.
    ///
    /// @author kongweiguang
    async fn submit_ui_command_line(
        &self,
        request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        let session = self.session(&request.binding.session_id).await?;
        write_ui_input_inner(
            session,
            UiInputWriteRequest {
                binding: request.binding,
                expected_context: None,
                projection: UiInputProjection::Invalidates,
                payload: UiInputPayload::CommandLine(request.command),
                command_submission: None,
                require_valid_context: false,
                allow_unbracketed_multiline: false,
            },
        )
        .await
    }

    /// For user-clicked snippets, reuse the same writer gate and Paste+Enter encoding, only relaxing the bracketed-paste restriction for multi-line snippets.
    ///
    /// The target must still be the current Running UI owner and generation; it does not read the prompt, OSC markers or shell dialect.
    ///
    /// @author kongweiguang
    async fn submit_ui_snippet_command_line(
        &self,
        request: UiSnippetCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        let session = self.session(&request.binding.session_id).await?;
        write_ui_input_inner(
            session,
            UiInputWriteRequest {
                binding: request.binding,
                expected_context: None,
                projection: UiInputProjection::Invalidates,
                payload: UiInputPayload::CommandLine(request.command),
                command_submission: None,
                require_valid_context: false,
                allow_unbracketed_multiline: true,
            },
        )
        .await
    }

    /// Bind the UI-defined command text to a single Enter key input. It’s impossible to verify whether Enter is still sent during the projection process, but the exact content of the text remains unknown.
    ///
    /// @author kongweiguang
    async fn write_ui_command_submission(
        &self,
        request: UiTerminalCommandSubmissionRequest,
    ) -> AppResult<TerminalCommandContext> {
        let session = self.session(&request.input.binding.session_id).await?;
        let command = classify_command_block_text(&request.command);
        write_ui_input_inner(
            session,
            UiInputWriteRequest {
                binding: request.input.binding,
                expected_context: request.input.expected_context,
                projection: request.input.projection,
                payload: UiInputPayload::Event(request.input.event),
                command_submission: Some(command),
                require_valid_context: false,
                allow_unbracketed_multiline: false,
            },
        )
        .await
    }

    /// Shares the same writer gate with the compat API and returns the gate's proof of exact binding/context body association.
    ///
    /// @author kongweiguang
    async fn write_ui_command_submission_with_receipt(
        &self,
        request: UiTerminalCommandSubmissionRequest,
    ) -> AppResult<UiTerminalCommandSubmissionReceipt> {
        let session = self.session(&request.input.binding.session_id).await?;
        let command = classify_command_block_text(&request.command);
        write_ui_input_inner_with_receipt(
            session,
            UiInputWriteRequest {
                binding: request.input.binding,
                expected_context: request.input.expected_context,
                projection: request.input.projection,
                payload: UiInputPayload::Event(request.input.event),
                command_submission: Some(command),
                require_valid_context: false,
                allow_unbracketed_multiline: false,
            },
        )
        .await
    }

    /// Re-verifies the Agent owner/generation at the single writer admission point and combines the confirmed multi-line body with Enter into one write.
    ///
    /// @author kongweiguang
    async fn write_agent_submission(
        &self,
        request: AgentTerminalSubmissionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalWriteReceipt> {
        request.validate()?;
        let session = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("Agent 终端提交已取消")),
            result = self.session(&request.session_id) => result?,
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("Agent 终端提交已取消"));
        }
        zmodem_runtime::ensure_input(&session).await?;
        let _input = session
            .input_gate
            .try_lock()
            .map_err(|_| AppError::conflict("终端正在处理另一条输入"))?;
        let state = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("Agent 终端提交已取消")),
            guard = session.state.lock() => guard,
        };
        let mut shell = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("Agent 终端提交已取消")),
            guard = session.shell_integration.lock() => guard,
        };
        let owner_matches = matches!(
            &state.info.owner,
            SessionOwner::Agent { agent_session_id }
                if agent_session_id == &request.agent_session_id
        );
        if !owner_matches
            || state.info.lifecycle != SessionLifecycle::Running
            || shell.session_generation != request.expected_session_generation
        {
            return Err(AppError::conflict("Agent 终端目标或运行代次已变化"));
        }
        if shell.pending_input_write.is_some() {
            return Err(AppError::conflict("上一条终端输入仍在 writer 中"));
        }

        let modes = state.engine.input_modes();
        if request.text.contains('\n') && !modes.bracketed_paste {
            return Err(AppError::unsupported("目标终端未启用多行安全粘贴模式"));
        }
        let mut bytes = encode_input(&TerminalInputEvent::Paste(request.text), modes)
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

        let shell_dialect = *session.shell_dialect.read().await;
        let shell_integration_enabled = *session.shell_integration_enabled.read().await;
        let input_generation_before = shell.input_generation;
        let admission = TerminalWriteAdmission {
            session_id: request.session_id,
            owner: state.info.owner.clone(),
            lifecycle: state.info.lifecycle,
            session_generation: shell.session_generation,
            prompt_epoch: shell.prompt_epoch,
            input_generation_before,
            accepted_input_generation: input_generation_before.wrapping_add(1),
            shell_dialect,
            shell_integration_enabled,
            shell_integration_observed: shell.observed,
            prompt_ready: shell.prompt_ready,
            prompt_line_empty: shell.prompt_ready && !shell.prompt_line_dirty,
            alternate_screen: modes.alternate_screen,
        };
        let write_cancellation = cancellation.child_token();
        let bytes_written = Arc::new(AtomicUsize::new(0));
        let generation = mark_shell_input(&mut shell, ShellInputOrigin::External);
        shell.pending_input_write = Some(PendingTerminalInputWrite {
            generation,
            cancellation: write_cancellation.clone(),
            bytes_written: Arc::clone(&bytes_written),
            expected_bytes: bytes.len(),
            session_generation: shell.session_generation,
            prompt_epoch: shell.prompt_epoch,
            block_id: None,
            command_finished: false,
            prompt_started_after_command: false,
            prompt_ended_after_command: false,
        });
        drop(shell);
        drop(state);
        drop(_input);

        let result = write_input_bytes(&session, &bytes, &write_cancellation, &bytes_written).await;
        finish_terminal_input_write(&session, generation, result.is_err()).await;
        if result.is_err()
            && cancellation.is_cancelled()
            && bytes_written.load(Ordering::Acquire) == 0
        {
            return Err(AppError::cancelled("Agent 终端提交已取消，未发送正文"));
        }
        result?;
        Ok(TerminalWriteReceipt {
            acknowledged_bytes: bytes.len(),
            admission: Some(admission),
        })
    }

    /// Provide authoritative and bounded snapshot of the command block; subscription notifications may be merged, and consumers must read this interface again based on the session ID.
    ///
    /// @author kongweiguang
    async fn command_block_snapshot(
        &self,
        session_id: SessionId,
        cancellation: &CancellationToken,
    ) -> AppResult<CommandBlockSnapshot> {
        let session = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("命令块快照查询已取消")),
            result = self.session(&session_id) => result?,
        };
        let shell = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("命令块快照查询已取消")),
            guard = session.shell_integration.lock() => guard,
        };
        Ok(CommandBlockSnapshot {
            session_id,
            session_generation: shell.session_generation,
            revision: shell.command_block_revision,
            blocks: shell.command_blocks.iter().cloned().collect(),
        })
    }

    /// First, verify that the block is still stored in a bounded authoritative snapshot. Then, use the same engine to read the corresponding capture, rather than guessing the output from the screen grid.
    ///
    /// @author kongweiguang
    async fn command_block_output(
        &self,
        session_id: SessionId,
        block_id: CommandBlockId,
        max_bytes: usize,
        cancellation: &CancellationToken,
    ) -> AppResult<CommandBlockOutputSnapshot> {
        if max_bytes > MAX_COMMAND_BLOCK_OUTPUT_BYTES {
            return Err(AppError::invalid("命令块输出查询超过字节上限"));
        }
        let session = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("命令块输出查询已取消")),
            result = self.session(&session_id) => result?,
        };
        let state = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("命令块输出查询已取消")),
            guard = session.state.lock() => guard,
        };
        let shell = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("命令块输出查询已取消")),
            guard = session.shell_integration.lock() => guard,
        };
        let mut snapshot = CommandBlockOutputSnapshot {
            session_id,
            block_id,
            state: CommandBlockOutputState::NotCaptured,
            capture_revision: None,
            text: None,
            captured_bytes: 0,
            returned_bytes: 0,
            truncated: false,
        };
        if !shell
            .command_blocks
            .iter()
            .any(|block| block.id == block_id)
        {
            if shell.evicted_command_blocks.contains(&block_id) {
                snapshot.state = CommandBlockOutputState::Evicted;
                return Ok(snapshot);
            }
            return Err(AppError::not_found("命令块已超出会话保留范围"));
        }
        match shell.command_block_captures.get(&block_id).copied() {
            Some(CommandBlockCapture::Evicted) => {
                snapshot.state = CommandBlockOutputState::Evicted;
            }
            Some(CommandBlockCapture::Captured(capture_id)) => {
                if cancellation.is_cancelled() {
                    return Err(AppError::cancelled("命令块输出查询已取消"));
                }
                let captured = match state.engine.transcript_snapshot(capture_id, max_bytes) {
                    Ok(captured) => captured,
                    Err(TranscriptUnavailableReason::Evicted) => {
                        snapshot.state = CommandBlockOutputState::Evicted;
                        return Ok(snapshot);
                    }
                    Err(TranscriptUnavailableReason::UnknownCapture) => {
                        return Err(AppError::infrastructure("命令块转录关联不属于当前终端引擎"));
                    }
                };
                snapshot.state = match captured.state {
                    TerminalTranscriptState::Capturing => CommandBlockOutputState::Capturing,
                    TerminalTranscriptState::Complete { exit_code } => {
                        CommandBlockOutputState::Complete { exit_code }
                    }
                    TerminalTranscriptState::Incomplete(reason) => {
                        CommandBlockOutputState::Incomplete(match reason {
                            TranscriptIncompleteReason::Superseded => {
                                CommandBlockOutputIncompleteReason::Superseded
                            }
                            TranscriptIncompleteReason::Closed => {
                                CommandBlockOutputIncompleteReason::Closed
                            }
                            TranscriptIncompleteReason::Disconnected => {
                                CommandBlockOutputIncompleteReason::Disconnected
                            }
                            TranscriptIncompleteReason::Reconnected => {
                                CommandBlockOutputIncompleteReason::Reconnected
                            }
                        })
                    }
                };
                snapshot.capture_revision = Some(captured.revision);
                snapshot.text = Some(CommandBlockOutputText::from_capture(captured.text));
                snapshot.captured_bytes = captured.captured_bytes;
                snapshot.returned_bytes = captured.returned_bytes;
                snapshot.truncated = captured.truncated;
            }
            None => {}
        }
        Ok(snapshot)
    }

    /// First, switch the VT grid so that the bytes arriving during the resizing wait process are
    /// parsed at the new size. The public size is only committed after the transport ACK is
    /// received. Both the primary resizing and failure compensation processes fully wait for the
    /// transport to complete before proceeding. They must not time out or cause delays, as this
    /// could lead to stale sizes taking effect after subsequent retries. During normal exit, only
    /// the historical grid is rolled back, and no more operations involving completed transports
    /// are performed. Opt-in diagnostics only record dimensions, cursor coordinates, and processing
    /// time.
    ///
    /// @author kongweiguang
    async fn resize(&self, session_id: SessionId, size: TerminalSize) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let _operation =
            tokio::time::timeout(self.config.close_wait, session.operation_gate.lock())
                .await
                .map_err(|_| AppError::infrastructure("等待终端 resize 操作锁超时"))?;
        resize_session_locked(&session, size, self.config.terminal_limits).await
    }

    /// Perform serial scaling based on visible terminals; only rearrange the history engine, without affecting those transports that have already completed their operations.
    ///
    /// The operation/input gate is acquired before the state/shell locks, so reconnect cannot swap the generation after binding validation;
    /// Running reuses the engine-first + transport ACK/compensation path; terminal states and proven Closed history only adjust the engine grid.
    ///
    /// @author kongweiguang
    async fn resize_ui_view(&self, binding: UiSessionBinding, size: TerminalSize) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        let _operation =
            tokio::time::timeout(self.config.close_wait, session.operation_gate.lock())
                .await
                .map_err(|_| AppError::infrastructure("等待终端 resize 操作锁超时"))?;
        let _input = tokio::time::timeout(self.config.close_wait, session.input_gate.lock())
            .await
            .map_err(|_| AppError::infrastructure("等待终端输入锁超时"))?;
        TerminalEngine::validate_size(size, self.config.terminal_limits).map_err(engine_error)?;

        {
            let mut state = session.state.lock().await;
            let shell = session.shell_integration.lock().await;
            if !ui_history_access_is_current(&session, &state, &shell, &binding) {
                return Err(AppError::conflict(
                    "可见终端 resize 目标或 generation 已失效",
                ));
            }

            match state.info.lifecycle {
                SessionLifecycle::Running => {}
                SessionLifecycle::Exited | SessionLifecycle::Failed | SessionLifecycle::Closed => {
                    state.engine.resize(size).map_err(engine_error)?;
                    state.info.size = size;
                    publish_frame_now(&session, &mut state, SessionChangeKind::Resized);
                    return Ok(());
                }
                _ => return Err(AppError::conflict("终端会话当前不能调整尺寸")),
            }
        }

        resize_session_locked(&session, size, self.config.terminal_limits).await
    }

    /// Returns the typed view snapshot generated by the engine. When there are no pending updates
    /// to refresh, direct reading is possible without any locks `FrameSlot`. Otherwise, the latest
    /// frame is republished first to ensure consistency between reads and writes
    /// `plaintext_snapshot`.
    ///
    /// @author kongweiguang
    async fn render_snapshot(
        &self,
        session_id: SessionId,
        request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        let session = self.session(&session_id).await?;
        if session.frame_slot.pending_deadline().is_none()
            && let Some(frame) = session.frame_slot.load()
        {
            return Ok(project_snapshot(&frame, request));
        }
        let mut state = session.state.lock().await;
        let snapshot = state.engine.render_snapshot(request);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(snapshot)
    }

    /// During the reconnection period, the original visible owner is allowed to retain the data from the previous frame until the lifecycle events are processed. However, any truly invalid bindings will still be rejected based on historical access records.
    ///
    /// @author kongweiguang
    async fn render_snapshot_ui(
        &self,
        binding: UiSessionBinding,
        request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        let session = self.session(&binding.session_id).await?;
        if let Some(frame) = session.frame_slot.load() {
            if frame.lifecycle == SessionLifecycle::Starting
                && matches!(
                    frame.owner,
                    SessionOwner::Ui { .. } | SessionOwner::Agent { .. }
                )
                && frame.owner == binding.owner
            {
                return Err(AppError::cancelled("等待终端重连完成后刷新快照"));
            }
            if !ui_history_access_is_current_meta(
                &frame.owner,
                frame.lifecycle,
                frame.shell_session_generation,
                frame.transport_generation,
                frame.close_history_proof.as_ref(),
                &binding,
            ) {
                return Err(AppError::conflict("可见终端快照目标或 generation 已失效"));
            }
            return Ok(project_snapshot(&frame, request));
        }
        let mut state = session.state.lock().await;
        if state.info.lifecycle == SessionLifecycle::Starting
            && matches!(
                state.info.owner,
                SessionOwner::Ui { .. } | SessionOwner::Agent { .. }
            )
            && state.info.owner == binding.owner
        {
            return Err(AppError::cancelled("等待终端重连完成后刷新快照"));
        }
        let shell = session.shell_integration.lock().await;
        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端快照目标或 generation 已失效"));
        }
        drop(shell);
        let snapshot = state.engine.render_snapshot(request);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(snapshot)
    }

    /// Lets theme switching and OSC queries share one engine color resolution table, and sends a new revision to trigger repaints of all views.
    ///
    /// @author kongweiguang
    async fn set_palette(&self, session_id: SessionId, palette: TerminalPalette) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        state.engine.set_palette(palette);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// Synchronize the changed scrollback settings from the configuration page to existing engines. The engines will clip based on their own grid budgets, without re-creating PTY.
    ///
    /// @author kongweiguang
    async fn set_scrollback_limit(&self, session_id: SessionId, lines: usize) -> AppResult<usize> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        let applied = state.engine.set_scrollback_limit(lines);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(applied)
    }

    /// Return to the independent bounded plaintext view. Ensure that the MCP cannot infer the content from the rendered runs.
    ///
    /// @author kongweiguang
    async fn plaintext_snapshot(
        &self,
        session_id: SessionId,
        request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        let session = self.session(&session_id).await?;
        Ok(session
            .state
            .lock()
            .await
            .engine
            .plaintext_snapshot(request))
    }

    /// Adjusting the display offset of the shared engine does not affect the PTY status or require reconfiguration of the window.
    ///
    /// @author kongweiguang
    async fn scroll(&self, session_id: SessionId, request: ScrollRequest) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        state.engine.scroll(request.lines);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// During the period when the session state and shell generation lock are held, verify the
    /// binding and submit the scrolling operation. Close the reconnecting TOCTOU window. Scrolling
    /// only accesses the engine's history, so Exited/Failed can be viewed; Starting/Closing/Closed
    /// operations do not allow for new view operations.
    ///
    /// @author kongweiguang
    async fn scroll_ui(&self, binding: UiSessionBinding, request: ScrollRequest) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        let mut state = session.state.lock().await;
        let shell = session.shell_integration.lock().await;
        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端滚动目标或 generation 已失效"));
        }

        state.engine.scroll(request.lines);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// Jumps to an absolute history position within the same session and shell generation locks, preventing a stale UI binding from rewriting the new viewport.
    ///
    /// The offset is clipped by the engine based on the current upper limit of the history.
    /// Keyboard input will be requested to reach the bottom before writing to PTY; Subscribers are
    /// notified only when there is a real change in position, to avoid conflicts between old images
    /// and actual displays using the same snapshot channel.
    ///
    /// @author kongweiguang
    async fn scroll_ui_to_offset(&self, binding: UiSessionBinding, offset: usize) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        let mut state = session.state.lock().await;
        let shell = session.shell_integration.lock().await;
        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端跳转目标或 generation 已失效"));
        }

        let previous_revision = state.engine.revision();
        state.engine.scroll_to_offset(offset);
        let revision = state.engine.revision();
        if revision != previous_revision {
            publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        }
        Ok(())
    }

    /// Set up the shared grid selection to be determined by the Alacritty selection model.
    ///
    /// @author kongweiguang
    async fn set_selection(
        &self,
        session_id: SessionId,
        selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        state.engine.set_selection(selection);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// Validates the visible owner/generation and selects the active grid within the same session lock, forbidding boundary races from writes after snapshotting.
    ///
    /// @author kongweiguang
    async fn select_all_ui(&self, binding: UiSessionBinding) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        let mut state = session.state.lock().await;
        let shell = session.shell_integration.lock().await;
        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端全选目标或 generation 已失效"));
        }

        state.engine.select_all();
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// Update the visible selection within the session and shell generation lock to prevent late selection events from being written to the newly connected view.
    ///
    /// Only those continuous drag operations that involve a gesture token will retain the Alacritty
    /// anchor. Clear operations simply remove the currently selected items from the screen. Invalid
    /// tokens are rejected without any notification, thereby preventing completed gestures from
    /// being revived or overriding new selections.
    ///
    /// @author kongweiguang
    async fn set_ui_selection(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
    ) -> AppResult<()> {
        self.set_ui_selection_cancellable(binding, selection, gesture_id, CancellationToken::new())
            .await
    }

    /// After confirming that the visible owner, generation, and session locks are stable, cancel the token and then submit the terminal selection.
    ///
    /// The UI may cancel a pending old pointer movement. If the token is canceled while waiting for
    /// the lock, it must exit the system before attempting to mutate the engine’s state. Otherwise,
    /// delayed movements might overwrite the previous gestures. Continuous valid gestures will
    /// still be retained by the engine, with their original anchors preserved.
    ///
    /// @author kongweiguang
    async fn set_ui_selection_cancellable(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        self.set_ui_selection_cancellable_with_revision(
            binding,
            selection,
            gesture_id,
            None,
            cancellation,
        )
        .await
    }

    /// Commits the revision CAS for the drag-selection start point within the same engine lock; subsequent Move events reuse the confirmed Alacritty anchor.
    ///
    /// Expired new gestures must still be fed into the engine in order to register the
    /// corresponding tokens. This prevents any late “Move” events from being able to rebuild
    /// anchors. Any conflicts related to version mismatches will only result in warnings, without
    /// any drawing notifications or changes to the original selections.
    ///
    /// @author kongweiguang
    async fn set_ui_selection_cancellable_with_revision(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
        expected_revision: Option<OutputRevision>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        apply_ui_selection(
            &session,
            &binding,
            selection,
            gesture_id,
            UiSelectionCoordinates::Revision(expected_revision),
            cancellation,
        )
        .await
    }

    /// Maps the drag selection inside the session generation lock using the snapshot origin and endpoint-line witness, ensuring the original content is still hit after continuous output.
    ///
    /// The engine validates size, grid epoch, history bounds and line text/width/wrap together; stale coordinates return conflict and the confirmed selection is retained.
    ///
    /// @author kongweiguang
    async fn set_ui_selection_cancellable_in_viewport(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
        viewport: SelectionViewport,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let session = self.session(&binding.session_id).await?;
        apply_ui_selection(
            &session,
            &binding,
            selection,
            gesture_id,
            UiSelectionCoordinates::Viewport(viewport),
            cancellation,
        )
        .await
    }

    /// Use the `wrap`, `select`, and `wide_char` functions of the engine to extract text from the input data.
    ///
    /// @author kongweiguang
    async fn selected_text(&self, session_id: SessionId) -> AppResult<Option<String>> {
        let session = self.session(&session_id).await?;
        Ok(session.state.lock().await.engine.selected_text())
    }

    /// Reads a visible selection under the same ended-history owner/generation proof used by other UI view operations.
    ///
    /// @author kongweiguang
    async fn selected_text_ui(&self, binding: UiSessionBinding) -> AppResult<Option<String>> {
        let session = self.session(&binding.session_id).await?;
        let state = session.state.lock().await;
        let shell = session.shell_integration.lock().await;
        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端复制目标或 generation 已失效"));
        }
        Ok(state.engine.selected_text())
    }

    /// Bind the current screen and historical outputs to the visible terminals. This function is compatible with disconnected read-only history panels, and does not affect the user’s selection of terminals.
    ///
    /// @author kongweiguang
    async fn export_terminal_text_ui(
        &self,
        binding: UiSessionBinding,
        max_bytes: usize,
    ) -> AppResult<String> {
        let session = self.session(&binding.session_id).await?;
        let state = session.state.lock().await;
        let shell = session.shell_integration.lock().await;
        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端导出目标或 generation 已失效"));
        }
        Ok(state.engine.export_text(max_bytes))
    }

    /// Perform literal or regular expression queries on requests within a bounded grid context, including scenarios with scrollbacks.
    ///
    /// @author kongweiguang
    async fn search(
        &self,
        session_id: SessionId,
        request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        self.search_cancellable(session_id, request, CancellationToken::new())
            .await
    }

    /// When waiting for the session lock, the monitoring is canceled, and the full history query is terminated at the bounded scan checkpoint of the engine.
    ///
    /// The “hit” status is only returned when the full search is successful. The “cancel” and “invalid regular expression” statuses are respectively mapped to “cancel” and “input error”. No partial results will be returned at all.
    ///
    /// @author kongweiguang
    async fn search_cancellable(
        &self,
        session_id: SessionId,
        request: TerminalSearchRequest,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalSearchResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端搜索已取消"));
        }
        let session = self.session(&session_id).await?;
        let state = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("终端搜索已取消"));
            }
            state = session.state.lock() => state,
        };
        state
            .engine
            .search_cancellable(&request, || cancellation.is_cancelled())
            .map_err(|error| match error {
                TerminalEngineError::SearchCancelled => AppError::cancelled("终端搜索已取消"),
                error => AppError::invalid("终端搜索表达式无效").with_source(error),
            })
    }

    /// Under fixed UI bindings, atomic rechecks are performed. The preview retains the viewport, and explicit positioning is handled by the one-time door mechanism for scrolling purposes.
    ///
    /// Search, coordinate mapping and viewport updates share the state lock; output, trimming and resize can only happen before or after this operation,
    /// so the returned revision maps one-to-one with result coordinates. Cancellation and explicit scrolls linearize through the CAS gate; previews never touch the viewport.
    ///
    /// @author kongweiguang
    async fn search_ui_cancellable(
        &self,
        binding: UiSessionBinding,
        request: UiTerminalSearchRequest,
        cancellation: CancellationToken,
    ) -> AppResult<UiTerminalSearchResult> {
        if cancellation.is_cancelled() || request.commit_gate.is_cancelled() {
            return Err(AppError::cancelled("终端搜索已取消"));
        }
        let session = self.session(&binding.session_id).await?;
        let mut state = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("终端搜索已取消"));
            }
            state = session.state.lock() => state,
        };
        let shell = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("终端搜索已取消"));
            }
            shell = session.shell_integration.lock() => shell,
        };

        if !ui_history_access_is_current(&session, &state, &shell, &binding) {
            return Err(AppError::conflict("可见终端搜索目标或 generation 已失效"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端搜索已取消"));
        }

        // The UI results remain in a consistently positive order. The direction only determines the default selection position for the first reveal, and thus the subsequent indices do not change accordingly.
        let mut engine_request = request.request.clone();
        engine_request.backwards = false;
        let mut result = state
            .engine
            .search_cancellable(&engine_request, || {
                cancellation.is_cancelled() || request.commit_gate.is_cancelled()
            })
            .map_err(|error| match error {
                TerminalEngineError::SearchCancelled => AppError::cancelled("终端搜索已取消"),
                error => AppError::invalid("终端搜索表达式无效").with_source(error),
            })?;
        if cancellation.is_cancelled() || request.commit_gate.is_cancelled() {
            request.commit_gate.cancel();
            return Err(AppError::cancelled("终端搜索已取消"));
        }

        let match_count = result.matches.len();
        let selected_match = match (request.viewport, match_count) {
            (_, 0) => None,
            (UiTerminalSearchViewport::PreserveViewport, _) => request
                .selected_match
                .map(|index| index.min(match_count - 1)),
            (UiTerminalSearchViewport::Reveal { .. }, _) => Some(
                request
                    .selected_match
                    .unwrap_or_else(|| {
                        if request.request.backwards {
                            match_count - 1
                        } else {
                            result.selected_match.unwrap_or(0)
                        }
                    })
                    .min(match_count - 1),
            ),
        };
        result.selected_match = selected_match;

        let revision_before_scroll = state.engine.revision();
        let mut reveal_safe_margin_reached = None;
        if let (UiTerminalSearchViewport::Reveal { safe_top_rows }, Some(selected_match)) =
            (request.viewport, selected_match)
        {
            let match_line = result.matches[selected_match].range.start.line;
            let viewport = state
                .engine
                .render_snapshot(RenderSnapshotRequest::default());
            let current_offset = i128::try_from(viewport.scrollback_offset).unwrap_or(i128::MAX);
            let visible_row = i128::from(match_line) + current_offset;
            let last_row = i128::from(viewport.size.rows().saturating_sub(1));
            let requested_safe_row = i128::from(safe_top_rows);
            let safe_row = requested_safe_row.min(last_row);
            let desired_offset = if visible_row < safe_row {
                current_offset + (safe_row - visible_row)
            } else if visible_row > last_row {
                current_offset - (visible_row - last_row)
            } else {
                current_offset
            };
            let history_limit = i128::try_from(viewport.history_size).unwrap_or(i128::MAX);
            let target_offset = desired_offset.clamp(0, history_limit) as usize;
            if cancellation.is_cancelled() {
                request.commit_gate.cancel();
                return Err(AppError::cancelled("终端搜索已取消"));
            }
            if !request.commit_gate.try_commit() {
                return Err(AppError::cancelled("终端搜索定位已取消"));
            }
            state
                .engine
                .scroll_to_offset_preserving_search_projection(target_offset, &mut result);
            let actual_row =
                i128::from(match_line) + i128::try_from(target_offset).unwrap_or(i128::MAX);
            reveal_safe_margin_reached = Some(
                requested_safe_row < i128::from(viewport.size.rows())
                    && actual_row >= requested_safe_row
                    && actual_row <= last_row,
            );
        }

        let revision = state.engine.revision();
        if revision != revision_before_scroll {
            publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        }
        Ok(UiTerminalSearchResult {
            result,
            revision,
            reveal_safe_margin_reached,
        })
    }

    /// Rebuilds the exited transport with the original explicit target; the pending token and publication gate prevent resurrection after shutdown.
    ///
    /// @author kongweiguang
    async fn reconnect_cancellable(
        &self,
        session_id: SessionId,
        caller_cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        self.recover_session_cancellable_mode(
            session_id,
            caller_cancellation,
            SessionRecoveryMode::ExplicitReconnect,
        )
        .await
    }

    /// Return the automatic reconnection status of the current session and the reason for the recent disconnection, so that the UI can display a stable experience throughout the process of avoiding disconnections and establishing new connections.
    ///
    /// @author kongweiguang
    async fn reconnect_status(&self, session_id: SessionId) -> AppResult<SessionReconnectStatus> {
        let session = self.session(&session_id).await?;
        let runtime = session.auto_reconnect.lock().await;
        Ok(SessionReconnectStatus {
            active: runtime.active,
            attempt: runtime.attempts_started,
            max_attempts: if runtime.max_attempts > 0 {
                runtime.max_attempts
            } else {
                self.auto_reconnect_policy.max_attempts()
            },
            last_error: runtime.last_error.clone(),
        })
    }

    /// Explicitly cancel the background automatic reconnection and broadcast the lifecycle changes. This will cause the UI to immediately exit the reconnection state while retaining the terminal’s historical state.
    ///
    /// @author kongweiguang
    async fn cancel_auto_reconnect(&self, session_id: SessionId) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let deadline = Instant::now() + self.config.close_wait;
        Self::cancel_auto_reconnect_until(&session, deadline).await?;
        {
            let mut runtime = session.auto_reconnect.lock().await;
            runtime.active = false;
            runtime.attempts_started = 0;
        }
        notify_lifecycle_change(&session);
        Ok(())
    }

    /// Perform an in-place restart for the current session. Keep the same identity and only release new generations after the old resources are retired and their acknowledgments are issued.
    ///
    /// @author kongweiguang
    async fn restart_cancellable(
        &self,
        session_id: SessionId,
        caller_cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if caller_cancellation.is_cancelled() {
            return Err(SessionRecoveryMode::ExplicitRestart.cancelled_error());
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SessionRecoveryMode::ExplicitRestart.runtime_closing_error());
        }

        // The caller future is shorter-lived than transport cleanup; the manager-owned task must survive until the lifecycle converges.
        let abandoned = CancellationToken::new();
        let _abandonment = RestartAbandonGuard {
            cancellation: abandoned.clone(),
        };
        let pending = self
            .register_pending_creation(self.shutdown_cancel.child_token())
            .await?;
        let publication = self.lifecycle_gate.read().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SessionRecoveryMode::ExplicitRestart.runtime_closing_error());
        }

        let manager = self.clone();
        let recovery_cancel = CancellationToken::new();
        let worker_caller_cancellation = caller_cancellation.clone();
        let (sender, receiver) = oneshot::channel();
        self.create_tasks.spawn_on(
            async move {
                let cancellation = recovery_cancel.clone();
                let shutdown = manager.shutdown_cancel.clone();
                let watcher = manager.runtime.spawn(async move {
                    tokio::select! {
                        _ = worker_caller_cancellation.cancelled() => cancellation.cancel(),
                        _ = abandoned.cancelled() => cancellation.cancel(),
                        _ = shutdown.cancelled() => cancellation.cancel(),
                    }
                });
                let result = manager
                    .recover_session_cancellable_mode(
                        session_id,
                        recovery_cancel,
                        SessionRecoveryMode::ExplicitRestart,
                    )
                    .await;
                watcher.abort();
                let mut pending = pending;
                if result.is_ok() {
                    pending.disarm();
                }
                let _ = sender.send(result);
                drop(pending);
            },
            &self.runtime,
        );
        drop(publication);

        tokio::select! {
            biased;
            result = receiver => {
                result.map_err(|_| AppError::infrastructure("终端重启任务意外结束"))?
            }
            _ = caller_cancellation.cancelled() => {
                Err(SessionRecoveryMode::ExplicitRestart.cancelled_error())
            }
        }
    }

    /// Closes the specified session, cancels the reader and awaits the close result of the transport child/channel.
    ///
    /// @author kongweiguang
    async fn close(&self, session_id: SessionId) -> AppResult<()> {
        SessionService::close_until(self, session_id, Instant::now() + self.config.close_wait).await
    }

    /// Closes the specified session within the shared absolute deadline; the Arc owner is checked on removal so a late close with the same ID cannot delete the new session.
    ///
    /// @author kongweiguang
    async fn close_until(&self, session_id: SessionId, deadline: Instant) -> AppResult<()> {
        if Instant::now() >= deadline {
            return Err(AppError::infrastructure(
                "关闭终端会话的统一 deadline 已到期",
            ));
        }
        self.retry_pending_cleanup(&session_id, deadline).await?;
        let session = tokio::time::timeout_at(deadline, self.session(&session_id))
            .await
            .map_err(|_| AppError::infrastructure("等待终端会话查找超时"))??;
        close_managed_session(Arc::clone(&session), deadline, None, None).await?;
        if let Some(recorder) = &self.output_recorder
            && let Err(error) =
                finish_output_recording(recorder.as_ref(), &session.session_id, deadline).await
        {
            mark_closed_history_recording_failure(&session).await;
            return Err(error);
        }
        let mut registry = self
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
        Ok(())
    }

    /// First, prohibit the publication of all transports and notify them all. Then, perform cleanup operations one by one to identify and correct errors. This will prevent subsequent cleanup operations from being performed if the first attempt fails.
    ///
    /// @author kongweiguang
    async fn close_all(&self) -> AppResult<()> {
        SessionManager::close_all_until(self, Instant::now() + self.config.close_wait).await
    }

    /// Subscribe to the same merge events for both UI and MCP purposes.
    ///
    /// @author kongweiguang
    async fn subscribe(&self, session_id: SessionId) -> AppResult<SessionSubscription> {
        Ok(SessionSubscription::from_receiver(
            self.session(&session_id).await?.changes.subscribe(),
        ))
    }

    /// Executes the script on a clean prompt; the UI binding is re-verified inside the operation/input gate to prevent injection after a post-check reconnect generation change.
    ///
    /// @author kongweiguang
    async fn execute_shell_command(
        &self,
        request: ShellCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        validate_shell_command_request(&request)?;
        let deadline = Instant::now() + request.timeout;
        if cancellation.is_cancelled() {
            return Ok(shell_command_unknown(
                &request,
                ShellCommandUnknownReason::Cancelled,
            ));
        }
        let session = self.session(&request.session_id).await?;
        zmodem_runtime::ensure_input(&session).await?;
        let _operation =
            match tokio::time::timeout_at(deadline, session.operation_gate.lock()).await {
                Ok(guard) => guard,
                Err(_) => {
                    return Ok(shell_command_unknown(
                        &request,
                        ShellCommandUnknownReason::TimedOut,
                    ));
                }
            };
        let _input = match session.input_gate.try_lock() {
            Ok(guard) => guard,
            Err(_) => return Err(AppError::conflict("终端当前有输入写入，命令未注入")),
        };
        let dialect = *session.shell_dialect.read().await;
        let command_line = encode_managed_shell_command(request.command.trim(), dialect)?;

        let command_cancellation = cancellation.child_token();
        let interruption = Arc::new(AtomicU8::new(COMMAND_INTERRUPT_NONE));
        let (mut events, baseline_sequence) = {
            let state = session.state.lock().await;
            if state.info.lifecycle != SessionLifecycle::Running {
                return Ok(shell_command_unknown(
                    &request,
                    ShellCommandUnknownReason::Disconnected,
                ));
            }
            let mut shell = session.shell_integration.lock().await;
            if let Some(binding) = &request.expected_ui_binding
                && (binding.session_id != request.session_id
                    || binding.owner != state.info.owner
                    || binding.session_generation != shell.session_generation)
            {
                return Err(AppError::conflict("终端 UI 绑定已过期，受管命令未注入"));
            }
            if shell
                .active_command
                .as_ref()
                .is_some_and(|active| active.cancellation.is_cancelled())
            {
                shell.active_command = None;
            }
            if shell.active_command.is_some() {
                return Err(AppError::conflict("当前终端已有受管命令"));
            }
            if !shell.observed || !shell.prompt_started || !shell.prompt_ready {
                return Err(AppError::capability_not_supported(
                    "OSC 133 shell prompt tracking",
                ));
            }
            if shell.prompt_line_dirty {
                return Err(AppError::conflict("终端提示符中已有输入，命令未注入"));
            }
            let receiver = session.shell_events.subscribe();
            let baseline = shell.sequence;
            shell.active_command = Some(ActiveShellCommand {
                command_id: request.command_id.clone(),
                cancellation: command_cancellation.clone(),
                interruption: Arc::clone(&interruption),
                injected: true,
                started: false,
            });
            shell.input_generation = shell.input_generation.wrapping_add(1);
            shell.prompt_ready = false;
            shell.prompt_line_dirty = true;
            (receiver, baseline)
        };
        let mut cancel_on_drop = CancelShellCommandOnDrop {
            cancellation: command_cancellation.clone(),
            armed: true,
        };
        let mut changes = session.changes.subscribe();
        let mut command_bytes = command_line.into_bytes();
        command_bytes.push(b'\r');
        let write_result = tokio::time::timeout_at(deadline, async {
            let mut writer = session.writer.lock().await;
            zmodem_runtime::ensure_input(&session).await?;
            writer
                .write_all(&command_bytes)
                .await
                .map_err(io_transport_error)?;
            writer.flush().await.map_err(io_transport_error)
        })
        .await;
        match write_result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                command_cancellation.cancel();
                tracing::warn!(error = %error, "shell command input transport failed");
                clear_active_shell_command(&session, &request.command_id).await;
                cancel_on_drop.disarm();
                if matches!(error, AppError::Conflict { .. }) {
                    return Err(error);
                }
                return Ok(shell_command_unknown(
                    &request,
                    ShellCommandUnknownReason::Disconnected,
                ));
            }
            Err(_) => {
                command_cancellation.cancel();
                clear_active_shell_command(&session, &request.command_id).await;
                cancel_on_drop.disarm();
                return Ok(shell_command_unknown(
                    &request,
                    ShellCommandUnknownReason::TimedOut,
                ));
            }
        }

        let outcome = loop {
            tokio::select! {
                _ = cancellation.cancelled() => {
                    break shell_command_unknown(&request, ShellCommandUnknownReason::Cancelled);
                }
                _ = command_cancellation.cancelled() => {
                    let reason = if cancellation.is_cancelled() {
                        ShellCommandUnknownReason::Cancelled
                    } else if interruption.load(Ordering::Acquire) == COMMAND_INTERRUPT_USER_INPUT {
                        ShellCommandUnknownReason::InputInterrupted
                    } else {
                        ShellCommandUnknownReason::Disconnected
                    };
                    break shell_command_unknown(&request, reason);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let started = session.shell_integration.lock().await.active_command.as_ref()
                        .is_some_and(|active| active.command_id == request.command_id && active.started);
                    let reason = if started {
                        ShellCommandUnknownReason::MissingCompletion
                    } else {
                        ShellCommandUnknownReason::MissingCommandStart
                    };
                    break shell_command_unknown(&request, reason);
                }
                changed = changes.changed() => {
                    if changed.is_err() || session.state.lock().await.info.lifecycle != SessionLifecycle::Running {
                        break shell_command_unknown(&request, ShellCommandUnknownReason::Disconnected);
                    }
                }
                event = events.recv() => match event {
                    Ok(event) if event.sequence > baseline_sequence && event.command_id.as_deref() == Some(request.command_id.as_str()) => {
                        match event.marker {
                            ShellIntegrationMarker::CommandStart => {}
                            ShellIntegrationMarker::CommandFinished { exit_code: Some(exit_code) } => {
                                break ShellCommandOutcome::Finished {
                                    command_id: request.command_id.clone(),
                                    exit_code,
                                };
                            }
                            ShellIntegrationMarker::CommandFinished { exit_code: None } => {
                                break shell_command_unknown(&request, ShellCommandUnknownReason::MissingCompletion);
                            }
                            ShellIntegrationMarker::PromptStart | ShellIntegrationMarker::PromptEnd => {}
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        break shell_command_unknown(&request, ShellCommandUnknownReason::EventLagged);
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        break shell_command_unknown(&request, ShellCommandUnknownReason::Disconnected);
                    }
                }
            }
        };
        clear_active_shell_command(&session, &request.command_id).await;
        cancel_on_drop.disarm();
        Ok(outcome)
    }
}
