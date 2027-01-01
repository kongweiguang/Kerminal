//! `SessionService` 契约实现；热路径快照读取零锁直取 `FrameSlot`。
//!
//! @author kongweiguang

use super::*;

#[async_trait]
impl SessionService for SessionManager {
    /// 订阅同一 manager 的固定容量广播；慢消费者可观察 Lagged 后继续接收。
    ///
    /// @author kongweiguang
    fn subscribe_host_signals(&self) -> broadcast::Receiver<TerminalHostSignal> {
        self.host_signals.subscribe()
    }

    /// 清除引擎历史和未完成命令计时，并立即唤醒快照消费者。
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

    /// 在相同 session 与 shell 锁内原子核验可见 owner/generation 后清理屏幕与历史，消除检查与清理间的重连竞态。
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

    /// 查找和滚动在同一引擎锁内完成，避免输出改变历史后跳到错误位置。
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

    /// 复用引擎已完成转录及 UTF-8 字节边界，不暴露活动命令的不完整输出。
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

    /// 通过已注入的多协议 factory 建立唯一终端会话。
    ///
    /// @author kongweiguang
    async fn create(&self, request: CreateSessionRequest) -> AppResult<SessionInfo> {
        SessionManager::create(self, request).await
    }

    /// 将 UI 或 MCP 的取消 token 直接传至 provider，以关闭未发布的 PTY 或远端 channel。
    ///
    /// @author kongweiguang
    async fn create_cancellable(
        &self,
        request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        SessionManager::create_cancellable(self, request, cancellation).await
    }

    /// 将内部恢复用的预分配 ID 交给 registry gate 与 manager-owned 创建任务。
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

    /// 使用调用方的一次性 factory，但复用 manager 的容量、取消、publication 与 cleanup 所有权。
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

    /// 先复制 live handle 快照并释放 registry 锁，再逐个读取异步状态以避免锁跨 await。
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

    /// 返回 transport 与 OSC tracker 实际确认的运行态信息，不猜 shell 类型或启动脚本路径。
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

    /// 非视图调用只消费实际 shell markers、owner 与输入 generation。
    ///
    /// @author kongweiguang
    async fn terminal_command_context(
        &self,
        session_id: SessionId,
    ) -> AppResult<TerminalCommandContext> {
        let session = self.session(&session_id).await?;
        Ok(terminal_command_context_for(&session).await.1)
    }

    /// 工作台在同一把状态锁下核对 owner、生命周期与代次，防止跨重连拼出错误的只读绑定。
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

    /// 能力握手与命令生命周期分开校验，允许失效的 UI 投影通过真实 Shell 快照恢复。
    ///
    /// @author kongweiguang
    async fn shell_editing_availability(
        &self,
        binding: UiSessionBinding,
    ) -> AppResult<kerminal_application::sessions::ShellEditingAvailability> {
        let session = self.session(&binding.session_id).await?;
        Ok(editing_runtime::availability(&session, &binding).await)
    }

    /// 只向目标连接发送协商的只读探测，版本变化或取消时不返回旧输入。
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

    /// 对原始快照执行一次有界追加并回读，不自动执行或重放命令。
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

    /// 原样向单一 writer 队列写协议字节，锁保证同一 session 内调用顺序。
    ///
    /// @author kongweiguang
    /// 只对持有原分屏绑定的调用方投影对应传输。
    async fn zmodem_status(&self, binding: UiSessionBinding) -> AppResult<Option<ZmodemStatus>> {
        let session = self.session(&binding.session_id).await?;
        Ok(zmodem_runtime::status(&session, &binding).await)
    }

    /// 以完整代次和操作 ID 提交确认或取消，禁止过期面板操作。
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

    /// 原子回报 Manager 准入的 shell 前态，并复用 raw write 的唯一有序管道。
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

    /// 消费组合根提供的唯一 settings snapshot；关闭时取消每个会话的等待重连 token。
    ///
    /// @author kongweiguang
    async fn set_auto_reconnect_enabled(&self, enabled: bool) -> AppResult<()> {
        self.update_auto_reconnect_setting(enabled).await
    }

    /// 根据当前引擎协商模式编码按键、IME、粘贴、鼠标或焦点事件。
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

    /// 将精确绑定到可见 UI/Agent owner 的事件写入共享 writer；Agent 输入始终使建议投影失效。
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

    /// 在唯一 writer gate 内复核当前 UI binding，并将命令正文与 Enter 一次提交。
    ///
    /// 不检查 prompt readiness，以免把命令面板限制为 shell integration 场景；失败可能表示部分投递，调用方不得重放。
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

    /// 对用户点击的片段复用同一 writer gate 与 Paste+Enter 编码，只放宽片段多行的 bracketed-paste 限制。
    ///
    /// 目标仍必须是当前 Running UI owner 和 generation；不会读取 prompt、OSC marker 或 shell 方言。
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

    /// 将 UI 自己维护的命令文本与一次 Enter 绑定；无法证明投影时仍发送 Enter，但正文留未知。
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

    /// 与兼容 API 共用同一个 writer gate，并返回 gate 对精确 binding/context 正文关联的证明。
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

    /// 在唯一 writer 准入点复核 Agent owner/generation，并将已确认多行正文与 Enter 合成一次写入。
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

    /// 提供权威有界命令块快照；订阅通知可能合并，消费者必须按会话 ID 重新读此接口。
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

    /// 先验证块仍在有界权威快照中，再由同一 engine 读取对应 capture，不从屏幕网格猜输出。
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

    /// 先切换 VT 网格，使 resize 等待期间到达的字节按新尺寸解析；只有 transport ACK 后才提交公开尺寸。
    /// 主调整与失败补偿都完整等待 transport 自身回执，并在 operation_gate 内串行；不能 timeout-drop
    /// 一个可能仍有 spawn_blocking native 工作的 future，否则迟到的旧尺寸会越过后续重试生效。
    /// 正常退出时只回滚历史网格，不再碰已结束的 transport； opt-in 诊断只记录尺寸、光标坐标和耗时。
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

    /// 按可见终端 binding 串行缩放；退出历史只重排 engine，不触碰已经结束的 transport。
    ///
    /// operation/input gate 先于 state/shell 锁获取，重连不能在 binding 校验后替换 generation；
    /// Running 复用 engine-first + transport ACK/补偿路径；结束态和已证明的 Closed 历史仅调整 engine 网格。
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

    /// 返回引擎生成的 typed view snapshot；无待刷新突发批次时零锁直读 `FrameSlot`，
    /// 否则先补发最新帧以保证与 `plaintext_snapshot` 之间的 read-your-writes 一致性。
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

    /// 重连期间让原可见 owner 保留上一帧，等生命周期事件补读；真正失效的绑定仍按历史访问门禁拒绝。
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

    /// 让主题切换与 OSC 查询共享 engine 的一份颜色解析表，并发送新 revision 触发所有 view 重绘。
    ///
    /// @author kongweiguang
    async fn set_palette(&self, session_id: SessionId, palette: TerminalPalette) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        state.engine.set_palette(palette);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// 把设置页 scrollback 变更同步到既有引擎；引擎按自身网格预算裁剪而不重新创建 PTY。
    ///
    /// @author kongweiguang
    async fn set_scrollback_limit(&self, session_id: SessionId, lines: usize) -> AppResult<usize> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        let applied = state.engine.set_scrollback_limit(lines);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(applied)
    }

    /// 返回独立的 bounded plaintext view，不让 MCP 从绘制 runs 反推内容。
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

    /// 调整共享引擎的显示 offset，不改变 PTY 状态或重建窗口。
    ///
    /// @author kongweiguang
    async fn scroll(&self, session_id: SessionId, request: ScrollRequest) -> AppResult<()> {
        let session = self.session(&session_id).await?;
        let mut state = session.state.lock().await;
        state.engine.scroll(request.lines);
        publish_frame_now(&session, &mut state, SessionChangeKind::Output);
        Ok(())
    }

    /// 在持有会话状态与 shell generation 锁期间校验绑定并提交滚动，关闭重连的 TOCTOU 窗口。
    /// 滚动仅访问引擎历史，因此 Exited/Failed 可查看；Starting/Closing/Closed 不接受新 view 操作。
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

    /// 在相同 session 与 shell generation 锁内跳到绝对历史位置，防止失效 UI 绑定改写新视口。
    ///
    /// offset 由 engine 按当前 history 上限裁剪。键盘输入在写 PTY 前会请求回到底部；
    /// 仅在位置真正变化时通知订阅者，避免旧画面和真实回显争用同一个快照通道。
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

    /// 设置由 Alacritty selection 模型解释的共享网格选择。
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

    /// 在相同 session 锁内校验可见 owner/generation 并选择活动 grid，禁止快照后再写造成的边界竞态。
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

    /// 在 session 与 shell generation 锁内更新可见选择，防止迟到拖选事件写入重连后的新视图。
    ///
    /// 只有带 gesture token 的连续拖动保留 Alacritty anchor；清除操作始终直接清理有效选择，
    /// 而失效 token 被拒绝且不发绘制通知，避免已结束手势复活或覆盖新选择。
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

    /// 在可见 owner、generation 与会话锁都稳定后复查取消 token，再提交终端选区。
    ///
    /// UI 可取消等待中的旧 pointer move；token 在等待锁期间取消时必须在修改 engine 前退出，
    /// 否则迟到 move 可能覆盖新手势。连续有效手势仍由 engine 保留 Alacritty 原 anchor。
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

    /// 在同一 engine 锁内提交拖选起点的 revision CAS；后续 Move 沿用已确认的 Alacritty anchor。
    ///
    /// 过期的新手势仍需送入 engine 以登记 token tombstone，禁止其迟到 Move 重建 anchor；
    /// revision mismatch 只回冲突，不发绘制通知或改写原选择。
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

    /// 在 session generation 锁内用快照 origin 和端点行 witness 映射拖选，确保持续输出后仍命中原内容。
    ///
    /// Engine 同时校验尺寸、grid epoch、历史边界和行文字/宽度/wrap；失效坐标返回冲突并保留确认选区。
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

    /// 使用 engine 的 wrap、选择和宽字符实现提取文本。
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

    /// 按可见终端绑定只读导出当前屏幕与历史输出，兼容断开后的只读历史窗格且不改动用户选区。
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

    /// 在 bounded grid 与 scrollback 中执行请求的字面或正则查询。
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

    /// 等待 session 锁时监听取消，并在引擎的有界扫描检查点中止全历史查询。
    ///
    /// 命中只在完整搜索成功时返回；取消与无效正则分别映射为取消和输入错误，绝不回传部分结果。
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

    /// 在固定 UI binding 下原子重查；预览保留 viewport，显式定位由一次性门提交滚动。
    ///
    /// 搜索、坐标映射与 viewport 更新共用 state 锁；输出、裁剪和 resize 只能发生在本次操作之前或之后，
    /// 因而返回 revision 能与结果坐标一一对应。取消与显式滚动通过 CAS 门线性化，预览不触碰 viewport。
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

        // UI 结果保持正向稳定顺序；方向只决定首次 Reveal 的默认选中位置，后续索引因此不漂移。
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

    /// 用原有显式 target 重建已退出 transport；pending token 与发布门禁阻止 shutdown 后复活。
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

    /// 返回当前会话的自动重连状态与最近断线原因，供 UI 在退避与建连全程稳定展示。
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

    /// 显式取消后台自动重连并广播生命周期变化，让 UI 立即退出重连态并保留终端历史。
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

    /// 对当前 session 执行原位重启，沿用同一身份并仅在旧资源退役 ACK 后发布新代次。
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

        // caller future 的生命周期短于 transport 清理；manager-owned task 必须活到生命周期收敛。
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

    /// 关闭指定 session，取消 reader 并等待 transport child/channel 的关闭结果。
    ///
    /// @author kongweiguang
    async fn close(&self, session_id: SessionId) -> AppResult<()> {
        SessionService::close_until(self, session_id, Instant::now() + self.config.close_wait).await
    }

    /// 在共享绝对 deadline 内关闭指定 session；移除时核对 Arc owner，防止迟到的同 ID 关闭删掉新会话。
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

    /// 先禁止发布并通知全部 transport，再并发收尾且逐条记录错误，避免首条失败跳过后续清理。
    ///
    /// @author kongweiguang
    async fn close_all(&self) -> AppResult<()> {
        SessionManager::close_all_until(self, Instant::now() + self.config.close_wait).await
    }

    /// 给 UI 或 MCP 订阅同一个 session 的合并变化信号。
    ///
    /// @author kongweiguang
    async fn subscribe(&self, session_id: SessionId) -> AppResult<SessionSubscription> {
        Ok(SessionSubscription::from_receiver(
            self.session(&session_id).await?.changes.subscribe(),
        ))
    }

    /// 在干净 prompt 上执行脚本；UI binding 在 operation/input gate 内复验，防止检查后重连换代再注入。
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
