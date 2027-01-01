//! Shell integration 协议状态机、命令块追踪与受管命令编码。
//!
//! @author kongweiguang

use super::*;

/// @author kongweiguang
#[derive(Default)]
pub(super) struct ShellIntegrationState {
    pub(super) observed: bool,
    pub(super) prompt_started: bool,
    // 与可被写入主动关闭的 prompt_ready 分开，标记本 epoch 的首次 B 已被消费。
    pub(super) prompt_end_observed: bool,
    pub(super) prompt_ready: bool,
    pub(super) prompt_line_dirty: bool,
    pub(super) external_input_since_prompt: bool,
    pub(super) ui_input_projection_valid: bool,
    pub(super) prompt_submission_sent: bool,
    pub(super) sequence: u64,
    pub(super) session_generation: u64,
    pub(super) prompt_epoch: u64,
    pub(super) input_generation: u64,
    pub(super) pending_input_write: Option<PendingTerminalInputWrite>,
    pub(super) command_blocks: VecDeque<CommandBlock>,
    pub(super) command_block_captures: HashMap<CommandBlockId, CommandBlockCapture>,
    pub(super) evicted_command_blocks: VecDeque<CommandBlockId>,
    pub(super) command_block_revision: u64,
    pub(super) next_command_block_ordinal: u64,
    pub(super) active_command_block: Option<CommandBlockId>,
    pub(super) pending_command_submission: Option<PendingCommandBlockSubmission>,
    pub(super) active_command: Option<ActiveShellCommand>,
    pub(super) host_command_started: Option<Instant>,
}

/// 将应用块映射到当前 TerminalEngine 的不透明转录 ID；不向业务 DTO 暴露 engine 句柄。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
pub(super) enum CommandBlockCapture {
    Captured(TranscriptCaptureId),
    Evicted,
}

/// 一次已校验但尚未完成 transport 写入的输入意图；仅完整送入的一字节 Enter 可跨 OSC 边界等待原 flush。
///
/// @author kongweiguang
pub(super) struct PendingTerminalInputWrite {
    pub(super) generation: u64,
    pub(super) cancellation: CancellationToken,
    pub(super) bytes_written: Arc<AtomicUsize>,
    pub(super) expected_bytes: usize,
    pub(super) session_generation: u64,
    pub(super) prompt_epoch: u64,
    pub(super) block_id: Option<CommandBlockId>,
    pub(super) command_finished: bool,
    pub(super) prompt_started_after_command: bool,
    pub(super) prompt_ended_after_command: bool,
}

/// 仅供建议追加的零字节取消使用；不得据此回退输入代数或恢复旧候选。
///
/// @author kongweiguang
pub(super) struct UnwrittenSuggestionRecovery {
    pub(super) binding: UiSessionBinding,
    pub(super) transport_generation: u64,
    pub(super) prompt_epoch: u64,
    pub(super) prompt_line_dirty: bool,
}

/// 只暂存一条与 UI generation 对齐的正文，等 writer flush 和真实 OSC C 两项证据都到齐。
///
/// @author kongweiguang
pub(super) struct PendingCommandBlockSubmission {
    pub(super) session_generation: u64,
    pub(super) prompt_epoch: u64,
    pub(super) input_generation: u64,
    pub(super) command: CommandBlockText,
    pub(super) acknowledged: bool,
    pub(super) block_id: Option<CommandBlockId>,
}

impl ShellIntegrationState {
    /// 单调推进命令块版本，使合并订阅丢事件后仍可通过快照发现变化。
    ///
    /// @author kongweiguang
    pub(super) fn bump_command_block_revision(&mut self) {
        self.command_block_revision = self.command_block_revision.wrapping_add(1);
    }

    /// 只终结当前真实 OSC C 对应的 Running 块；查找与状态校验均成功后才推进 revision，不推测退出码。
    ///
    /// @author kongweiguang
    pub(super) fn mark_active_command_unknown(
        &mut self,
        reason: CommandBlockUnknownReason,
    ) -> bool {
        let Some(id) = self.active_command_block.take() else {
            return false;
        };
        if let Some(block) = self.command_blocks.iter_mut().find(|block| block.id == id)
            && block.state == CommandBlockState::Running
        {
            block.state = CommandBlockState::Unknown(reason);
            self.bump_command_block_revision();
            return true;
        }
        false
    }

    /// 生命周期退出时丢弃尚未关联的正文候选，并将无 D 证明的 Running 块转成 Unknown。
    ///
    /// @author kongweiguang
    pub(super) fn end_command_tracking(&mut self, reason: CommandBlockUnknownReason) -> bool {
        self.pending_command_submission = None;
        self.host_command_started = None;
        self.mark_active_command_unknown(reason)
    }

    /// 重连时清除旧 prompt projection，保留递增计数并推进 generation，拒绝旧 UI 结果。
    ///
    /// @author kongweiguang
    pub(super) fn reset_for_reconnect(&mut self) {
        if let Some(pending) = self.pending_input_write.take() {
            pending.cancellation.cancel();
        }
        self.mark_active_command_unknown(CommandBlockUnknownReason::Reconnected);
        self.pending_command_submission = None;
        let sequence = self.sequence;
        let session_generation = self.session_generation.wrapping_add(1);
        let prompt_epoch = self.prompt_epoch;
        let input_generation = self.input_generation;
        let command_blocks = std::mem::take(&mut self.command_blocks);
        let command_block_captures = std::mem::take(&mut self.command_block_captures);
        let evicted_command_blocks = std::mem::take(&mut self.evicted_command_blocks);
        let command_block_revision = self.command_block_revision.wrapping_add(1);
        let next_command_block_ordinal = self.next_command_block_ordinal;
        *self = Self::default();
        self.sequence = sequence;
        self.session_generation = session_generation;
        self.prompt_epoch = prompt_epoch;
        self.input_generation = input_generation;
        self.command_blocks = command_blocks;
        self.command_block_captures = command_block_captures;
        self.evicted_command_blocks = evicted_command_blocks;
        self.command_block_revision = command_block_revision;
        self.next_command_block_ordinal = next_command_block_ordinal;
    }

    /// OSC C 是唯一命令块起点；只关联同一 prompt/input generation 的 UI 候选正文。
    ///
    /// @author kongweiguang
    pub(super) fn begin_command_block(&mut self) -> Option<CommandBlockId> {
        self.mark_active_command_unknown(CommandBlockUnknownReason::Superseded);
        self.next_command_block_ordinal = self.next_command_block_ordinal.wrapping_add(1);
        let id = CommandBlockId {
            session_generation: self.session_generation,
            prompt_epoch: self.prompt_epoch,
            ordinal: self.next_command_block_ordinal,
        };
        let candidate_matches = self
            .pending_command_submission
            .as_ref()
            .is_some_and(|pending| {
                pending.session_generation == self.session_generation
                    && pending.prompt_epoch == self.prompt_epoch
                    && pending.input_generation == self.input_generation
                    && pending.block_id.is_none()
            });
        let command = match self.pending_command_submission.as_mut() {
            Some(pending) if candidate_matches => {
                pending.block_id = Some(id);
                if pending.acknowledged {
                    pending.command.clone()
                } else {
                    CommandBlockText::Unknown(CommandBlockTextUnknownReason::WriteNotAcknowledged)
                }
            }
            _ => {
                self.pending_command_submission = None;
                CommandBlockText::Unknown(CommandBlockTextUnknownReason::NotCaptured)
            }
        };
        self.command_blocks.push_back(CommandBlock {
            id,
            command,
            state: CommandBlockState::Running,
        });
        while self.command_blocks.len() > COMMAND_BLOCK_RETENTION_LIMIT {
            if let Some(evicted) = self.command_blocks.pop_front() {
                self.command_block_captures.remove(&evicted.id);
                self.remember_evicted_command_block(evicted.id);
            }
        }
        self.active_command_block = Some(id);
        self.bump_command_block_revision();
        let associated_id = candidate_matches.then_some(id);
        if self
            .pending_command_submission
            .as_ref()
            .is_some_and(|pending| pending.acknowledged)
        {
            self.pending_command_submission = None;
        }
        associated_id
    }

    /// OSC D 只更新当前未结束的 C 块，退出码缺失时保留 Finished(None) 而非伪造成功。
    ///
    /// @author kongweiguang
    pub(super) fn finish_command_block(&mut self, exit_code: Option<i32>) {
        let Some(id) = self.active_command_block.take() else {
            if self
                .pending_command_submission
                .as_ref()
                .is_some_and(|pending| pending.block_id.is_none())
            {
                self.pending_command_submission = None;
            }
            return;
        };
        if let Some(block) = self.command_blocks.iter_mut().find(|block| block.id == id) {
            block.state = CommandBlockState::Finished { exit_code };
            self.bump_command_block_revision();
        }
    }

    /// 仅保留最近固定数量的失效 block ID，使迟到 UI 查询明确看到 Evicted 而非空成功。
    ///
    /// @author kongweiguang
    pub(super) fn remember_evicted_command_block(&mut self, id: CommandBlockId) {
        if !self.evicted_command_blocks.contains(&id) {
            self.evicted_command_blocks.push_back(id);
        }
        while self.evicted_command_blocks.len() > COMMAND_BLOCK_RETENTION_LIMIT {
            self.evicted_command_blocks.pop_front();
        }
    }
}

/// 当前租期的 ID 与取消原因只在 manager 内部绑定，不从用户命令字符串推断相关性。
pub(super) struct ActiveShellCommand {
    pub(super) command_id: String,
    pub(super) cancellation: CancellationToken,
    pub(super) interruption: Arc<AtomicU8>,
    pub(super) injected: bool,
    pub(super) started: bool,
}

/// 广播事件携带 monotonic per-session 序列和仅由活跃租期产生的 request ID 关联。
#[derive(Clone, Debug)]
pub(super) struct ShellRuntimeEvent {
    pub(super) sequence: u64,
    pub(super) marker: ShellIntegrationMarker,
    pub(super) command_id: Option<String>,
}

/// 异步任务被取消或 future 被 drop 时中断当前 lease，防止遗留的成功关联状态。
pub(super) struct CancelShellCommandOnDrop {
    pub(super) cancellation: CancellationToken,
    pub(super) armed: bool,
}

impl CancelShellCommandOnDrop {
    /// 正常完成且已清理 active marker 后解除 drop 取消。
    ///
    /// @author kongweiguang
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelShellCommandOnDrop {
    /// future 被 runtime 丢弃时通知等待逻辑，不把仍运行的命令伪装为完成。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
    }
}

/// 按引擎提供的有序事件推进 OSC 状态与转录关联；flush ticket 与 capture 仍只归属原命令和 generation。
/// 同一 A 后重复 B 只是 Readline 重绘，须在取消输入和发布事件前忽略；真实新 A 仍推进 epoch。
///
/// @author kongweiguang
pub(super) async fn apply_terminal_output_events(
    session: &ManagedSession,
    events: &[TerminalOutputEvent],
    running: bool,
) {
    let mut shell = session.shell_integration.lock().await;
    for event in events {
        let (marker, capture_id) = match event {
            TerminalOutputEvent::ShellMarker { marker, capture_id } => (*marker, *capture_id),
            TerminalOutputEvent::TranscriptChanged { .. } => continue,
            TerminalOutputEvent::TranscriptEvicted { capture_id } => {
                for capture in shell.command_block_captures.values_mut() {
                    if matches!(capture, CommandBlockCapture::Captured(id) if id == capture_id) {
                        *capture = CommandBlockCapture::Evicted;
                    }
                }
                continue;
            }
        };
        if marker == ShellIntegrationMarker::PromptEnd
            && shell.prompt_started
            && shell.prompt_end_observed
        {
            continue;
        }
        // 只让完整写入的一字节 Enter 对应的同一命令块 C→D→A→B 保留原 flush ticket。
        let keep_command_write = pending_command_write_accepts_marker(&shell, marker);
        let cancelled_input = shell.pending_input_write.as_ref().is_some_and(|pending| {
            if keep_command_write {
                false
            } else {
                pending.cancellation.cancel();
                true
            }
        });
        if cancelled_input
            && shell
                .pending_command_submission
                .as_ref()
                .is_some_and(|pending| pending.block_id.is_none())
        {
            shell.pending_command_submission = None;
        }
        if shell
            .active_command
            .as_ref()
            .is_some_and(|active| active.cancellation.is_cancelled())
        {
            shell.active_command = None;
        }
        let command_id = match marker {
            ShellIntegrationMarker::PromptStart => {
                shell.host_command_started = None;
                shell.mark_active_command_unknown(CommandBlockUnknownReason::Superseded);
                if shell
                    .pending_command_submission
                    .as_ref()
                    .is_some_and(|pending| pending.block_id.is_none())
                {
                    shell.pending_command_submission = None;
                }
                shell.observed = true;
                shell.prompt_started = true;
                shell.prompt_end_observed = false;
                shell.prompt_ready = false;
                shell.prompt_line_dirty = false;
                shell.external_input_since_prompt = false;
                shell.ui_input_projection_valid = true;
                shell.prompt_submission_sent = false;
                shell.prompt_epoch = shell.prompt_epoch.wrapping_add(1);
                if keep_command_write && let Some(input) = shell.pending_input_write.as_mut() {
                    input.prompt_started_after_command = true;
                }
                None
            }
            ShellIntegrationMarker::PromptEnd => {
                if shell.prompt_started {
                    shell.prompt_end_observed = true;
                    shell.prompt_ready = true;
                }
                if keep_command_write && let Some(input) = shell.pending_input_write.as_mut() {
                    input.prompt_ended_after_command = true;
                }
                None
            }
            ShellIntegrationMarker::CommandStart => {
                shell.host_command_started = running.then(Instant::now);
                let submission_block_id = shell.begin_command_block();
                if let (Some(block_id), Some(capture_id)) = (shell.active_command_block, capture_id)
                    && block_id.session_generation == shell.session_generation
                {
                    shell
                        .command_block_captures
                        .insert(block_id, CommandBlockCapture::Captured(capture_id));
                }
                if keep_command_write
                    && let (Some(block_id), Some(input)) =
                        (submission_block_id, shell.pending_input_write.as_mut())
                {
                    input.block_id = Some(block_id);
                }
                shell.prompt_started = false;
                shell.prompt_ready = false;
                shell.prompt_submission_sent = false;
                shell.active_command.as_mut().and_then(|active| {
                    if active.injected && !active.started {
                        active.started = true;
                        Some(active.command_id.clone())
                    } else {
                        None
                    }
                })
            }
            ShellIntegrationMarker::CommandFinished { exit_code } => {
                if let Some(started) = shell.host_command_started.take().filter(|_| running) {
                    let duration_ms = u64::try_from(
                        Instant::now()
                            .saturating_duration_since(started)
                            .as_millis(),
                    )
                    .unwrap_or(u64::MAX);
                    session
                        .host_signals
                        .send(TerminalHostSignal::CommandCompleted {
                            session_id: session.session_id.clone(),
                            session_generation: shell.session_generation,
                            exit_code,
                            duration_ms,
                        });
                }
                shell.finish_command_block(exit_code);
                if keep_command_write && let Some(input) = shell.pending_input_write.as_mut() {
                    input.command_finished = true;
                }
                shell.prompt_started = false;
                shell.prompt_ready = false;
                shell
                    .active_command
                    .as_ref()
                    .and_then(|active| active.started.then(|| active.command_id.clone()))
            }
        };
        if cancelled_input {
            // 前缀可能已到达 PTY，因此保守地让新 prompt 重新确认输入状态。
            shell.external_input_since_prompt = true;
            shell.ui_input_projection_valid = false;
            shell.prompt_line_dirty = true;
        }
        shell.sequence = shell.sequence.wrapping_add(1);
        let _ = session.shell_events.send(ShellRuntimeEvent {
            sequence: shell.sequence,
            marker,
            command_id,
        });
    }
}

/// 只保留匹配同一单字节 Enter 与命令块的 flush ticket，拒绝跨 prompt 或无正文候选的输入。
///
/// @author kongweiguang
pub(super) fn pending_command_write_accepts_marker(
    shell: &ShellIntegrationState,
    marker: ShellIntegrationMarker,
) -> bool {
    let Some(input) = shell.pending_input_write.as_ref() else {
        return false;
    };
    if input.cancellation.is_cancelled()
        || input.expected_bytes != 1
        || input.bytes_written.load(Ordering::Acquire) != input.expected_bytes
    {
        return false;
    }
    let Some(submission) = shell.pending_command_submission.as_ref() else {
        return false;
    };
    if input.generation != submission.input_generation
        || input.session_generation != submission.session_generation
        || input.prompt_epoch != submission.prompt_epoch
    {
        return false;
    }
    match marker {
        ShellIntegrationMarker::CommandStart => {
            input.block_id.is_none()
                && submission.block_id.is_none()
                && input.session_generation == shell.session_generation
                && input.prompt_epoch == shell.prompt_epoch
                && submission.session_generation == shell.session_generation
                && submission.prompt_epoch == shell.prompt_epoch
                && submission.input_generation == shell.input_generation
        }
        ShellIntegrationMarker::CommandFinished { .. } => {
            input.block_id.is_some()
                && input.block_id == shell.active_command_block
                && submission.block_id == input.block_id
                && input.session_generation == shell.session_generation
                && input.prompt_epoch == shell.prompt_epoch
                && !input.command_finished
        }
        ShellIntegrationMarker::PromptStart => {
            input.block_id.is_some()
                && submission.block_id == input.block_id
                && input.command_finished
                && input.session_generation == shell.session_generation
                && input.prompt_epoch == shell.prompt_epoch
                && !input.prompt_started_after_command
        }
        ShellIntegrationMarker::PromptEnd => {
            input.block_id.is_some()
                && submission.block_id == input.block_id
                && input.command_finished
                && input.prompt_started_after_command
                && input.session_generation == shell.session_generation
                && input.prompt_epoch.wrapping_add(1) == shell.prompt_epoch
                && !input.prompt_ended_after_command
                && shell.prompt_started
        }
    }
}

/// 同锁读取生命周期与输入上下文，保留重连代次和会话状态之间的一致性。
///
/// @author kongweiguang
pub(super) async fn terminal_command_context_for(
    session: &ManagedSession,
) -> (SessionLifecycle, TerminalCommandContext) {
    let shell_dialect = *session.shell_dialect.read().await;
    let shell_integration_enabled = *session.shell_integration_enabled.read().await;
    let state = session.state.lock().await;
    let shell = session.shell_integration.lock().await;
    (
        state.info.lifecycle,
        terminal_command_context_from_state(
            session,
            &state,
            &shell,
            shell_dialect,
            shell_integration_enabled,
        ),
    )
}

/// 从 reader 与 UI 写入共用的短锁快照构造可验证上下文，不读取终端文本。
///
/// @author kongweiguang
pub(super) fn terminal_command_context_from_state(
    session: &ManagedSession,
    state: &SessionState,
    shell: &ShellIntegrationState,
    shell_dialect: RemoteShellDialect,
    shell_integration_enabled: bool,
) -> TerminalCommandContext {
    let owner = state.info.owner.clone();
    let lifecycle = state.info.lifecycle;
    let modes = state.engine.input_modes();
    let alternate_screen = modes.alternate_screen;
    let screen_epoch = modes.screen_epoch;
    let active_command = shell
        .active_command
        .as_ref()
        .is_some_and(|active| !active.cancellation.is_cancelled());
    let prompt_ready = shell.prompt_ready;
    let prompt_line_empty = prompt_ready && !shell.prompt_line_dirty;
    let unavailable_reason =
        if !matches!(&owner, kerminal_domain::sessions::SessionOwner::Ui { .. }) {
            Some(TerminalCommandUnavailableReason::NonUiOwner)
        } else if lifecycle != SessionLifecycle::Running {
            Some(TerminalCommandUnavailableReason::SessionNotRunning)
        } else if !shell_integration_enabled {
            Some(TerminalCommandUnavailableReason::ShellIntegrationDisabled)
        } else if !shell.observed {
            Some(TerminalCommandUnavailableReason::ShellIntegrationNotObserved)
        } else if alternate_screen {
            Some(TerminalCommandUnavailableReason::AlternateScreen)
        } else if shell_dialect == RemoteShellDialect::Unknown {
            Some(TerminalCommandUnavailableReason::UnsupportedShellDialect)
        } else if !prompt_ready {
            Some(TerminalCommandUnavailableReason::PromptNotReady)
        } else if shell.pending_input_write.is_some() {
            Some(TerminalCommandUnavailableReason::InputWritePending)
        } else if shell.external_input_since_prompt {
            Some(TerminalCommandUnavailableReason::ExternalInputObserved)
        } else if shell.prompt_submission_sent {
            Some(TerminalCommandUnavailableReason::PromptNotReady)
        } else if active_command {
            Some(TerminalCommandUnavailableReason::ManagedCommandActive)
        } else if !shell.ui_input_projection_valid {
            Some(TerminalCommandUnavailableReason::UiInputProjectionInvalidated)
        } else {
            None
        };

    TerminalCommandContext {
        session_id: session.session_id.clone(),
        owner,
        session_generation: shell.session_generation,
        prompt_epoch: shell.prompt_epoch,
        input_generation: shell.input_generation,
        shell_dialect,
        prompt_ready,
        prompt_line_empty,
        alternate_screen,
        screen_epoch,
        availability: unavailable_reason.map_or(
            TerminalCommandAvailability::Available,
            TerminalCommandAvailability::Unavailable,
        ),
    }
}

#[derive(Clone, Copy)]
pub(super) enum ShellInputOrigin {
    Ui {
        projection: UiInputProjection,
        submitted: bool,
    },
    External,
}

/// 递增共享输入代数并保留 workflow 空行约束；raw MCP/Agent 输入使 UI 建议上下文失效。
///
/// @author kongweiguang
pub(super) fn mark_shell_input(shell: &mut ShellIntegrationState, origin: ShellInputOrigin) -> u64 {
    // 任意后续输入会改变候选正文与 PTY wire 顺序的对应关系；专用 UI submit 会在此后重新登记。
    shell.pending_command_submission = None;
    shell.input_generation = shell.input_generation.wrapping_add(1);
    if shell.prompt_started || shell.prompt_ready {
        shell.prompt_line_dirty = true;
    }
    match origin {
        ShellInputOrigin::External => shell.external_input_since_prompt = true,
        ShellInputOrigin::Ui {
            projection,
            submitted,
        } => {
            if projection == UiInputProjection::Invalidates {
                shell.ui_input_projection_valid = false;
            }
            if submitted {
                shell.prompt_submission_sent = true;
            }
        }
    }
    shell.input_generation
}

/// 只识别终端输入事件本身携带的提交字符，不从回显或屏幕内容推断用户是否执行命令。
///
/// @author kongweiguang
pub(super) fn input_submits_prompt(event: &TerminalInputEvent) -> bool {
    let contains_submit = |text: &str| text.contains('\r') || text.contains('\n');
    match event {
        TerminalInputEvent::Text(text) | TerminalInputEvent::Paste(text) => contains_submit(text),
        TerminalInputEvent::Key(event) | TerminalInputEvent::KeyWithText { event, .. } => {
            matches!(
                event.key,
                TerminalKey::Enter | TerminalKey::Character('\r') | TerminalKey::Character('\n')
            )
        }
        TerminalInputEvent::Mouse(_)
        | TerminalInputEvent::Wheel { .. }
        | TerminalInputEvent::Focus(_) => false,
    }
}

/// 在关闭、重连或用户抢占输入时取消活跃命令租期，并记录导致结果未知的原因。
///
/// @author kongweiguang
pub(super) async fn interrupt_active_shell_command(session: &ManagedSession, reason: u8) {
    let shell = session.shell_integration.lock().await;
    if let Some(active) = &shell.active_command {
        active.interruption.store(reason, Ordering::Release);
        active.cancellation.cancel();
    }
}

/// 只移除匹配的请求 ID，避免较晚结束的旧 caller 清掉后续租期。
///
/// @author kongweiguang
pub(super) async fn clear_active_shell_command(session: &ManagedSession, command_id: &str) {
    let mut shell = session.shell_integration.lock().await;
    if shell
        .active_command
        .as_ref()
        .is_some_and(|active| active.command_id == command_id)
    {
        shell.active_command = None;
    }
}

/// 保留既有 8000 字符多行工作流契约，同时拒绝无法安全送入 PTY 的控制字符。
///
/// @author kongweiguang
pub(super) fn validate_shell_command_request(request: &ShellCommandRequest) -> AppResult<()> {
    if request.command_id.trim().is_empty()
        || request.command_id.len() > 128
        || request.command_id.chars().any(char::is_control)
    {
        return Err(AppError::invalid("受管命令标识无效"));
    }
    let command = request.command.trim();
    if command.is_empty()
        || command.chars().count() > 8_000
        || command.len() > 32_000
        || request
            .command
            .bytes()
            .any(|byte| matches!(byte, b'\r' | 0x00 | 0x1b))
    {
        return Err(AppError::invalid("受管命令长度或控制字符无效"));
    }
    if request.timeout.is_zero() || request.timeout > Duration::from_secs(24 * 60 * 60) {
        return Err(AppError::invalid("受管命令等待时限无效"));
    }
    Ok(())
}

/// 用已确认的 shell dialect 将脚本编码为单行并在当前作用域求值；POSIX 可打印文本保留可读性，控制字符不得作为 PTY 输入。
///
/// @author kongweiguang
pub(super) fn encode_managed_shell_command(
    command: &str,
    dialect: RemoteShellDialect,
) -> AppResult<String> {
    match dialect {
        RemoteShellDialect::Posix => {
            if !command.chars().any(char::is_control) {
                return Ok(format!("eval {}", quote_posix_literal(command)));
            }
            use std::fmt::Write as _;
            let mut encoded = String::with_capacity(command.len());
            for character in command.chars() {
                if character == '\\' || character.is_control() {
                    let mut bytes = [0; 4];
                    for byte in character.encode_utf8(&mut bytes).bytes() {
                        let _ = write!(encoded, "\\0{byte:03o}");
                    }
                } else {
                    encoded.push(character);
                }
            }
            Ok(format!(
                "eval \"$(printf '%b' {})\"",
                quote_posix_literal(&encoded)
            ))
        }
        RemoteShellDialect::PowerShell => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(command.as_bytes());
            Ok(format!(
                "Invoke-Expression ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))"
            ))
        }
        RemoteShellDialect::Fish => Ok(encode_fish_managed_command(command)),
        RemoteShellDialect::Unknown => Err(AppError::capability_not_supported(
            "受管命令需要已验证的 POSIX、Fish 或 PowerShell shell dialect",
        )),
    }
}

/// 单引号字面量不提前展开脚本中的变量、命令替换或引号，避免数据在 eval 之前被解释。
///
/// @author kongweiguang
pub(super) fn quote_posix_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 将任意 UTF-8 脚本编码为单行 Fish 表达式，并在当前 shell scope 中只 eval 一次。
///
/// 每个 Unicode scalar 都使用 Fish printf 支持的 \UXXXXXXXX 表示；string collect 保留脚本内 LF 为单个 eval 参数。
/// @author kongweiguang
pub(super) fn encode_fish_managed_command(command: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(command.chars().count().saturating_mul(10));
    for character in command.chars() {
        let _ = write!(encoded, "\\U{:08X}", u32::from(character));
    }
    format!("eval (builtin printf '%b' '{encoded}' | string collect --no-trim-newlines)")
}

/// 所有不能由本租期真实 C/D 证明的结果均保留 request ID 并标为 Unknown。
///
/// @author kongweiguang
pub(super) fn shell_command_unknown(
    request: &ShellCommandRequest,
    reason: ShellCommandUnknownReason,
) -> ShellCommandOutcome {
    ShellCommandOutcome::Unknown {
        command_id: request.command_id.clone(),
        reason,
    }
}
