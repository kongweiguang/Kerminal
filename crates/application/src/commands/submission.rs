//! The security history after the terminal input is submitted is captured.
//!
//! History records prove that a complete line was accepted by the terminal writer;
//! they do not claim that the shell finished executing it.
//!
//! @author kongweiguang

use kerminal_domain::{
    commands::{
        CommandHistoryRecordRequest, CommandHistoryRecordResult, CommandHistorySource,
        NormalizedCommandHistory,
    },
    connections::RemoteShellDialect,
    identity::SessionId,
    sessions::{SessionInfo, SessionLifecycle, SessionOwner},
};
use kerminal_terminal::input::{KeyPhase, TerminalInputEvent, TerminalKey};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult, PublicErrorCode,
    sessions::{
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandContextVersion,
        TerminalWriteAdmission, UiInputProjection, UiSessionBinding,
        UiTerminalCommandSubmissionRequest, UiTerminalInputRequest,
    },
};

use super::{CommandsService, execution};

/// The user submits a line using GPUI’s trusted projection mechanism; the command is provided only by the Root when Enter is pressed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiTerminalSubmissionRequest {
    pub input: UiTerminalInputRequest,
    pub command: Option<String>,
    pub record_history: bool,
}

/// The success status of each input is reported separately from the historical persistence data, thereby preventing any historical failures from causing the reexecution of already processed commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalInputSubmissionReceipt {
    pub history_record: Option<CommandHistoryRecordResult>,
    pub history_error_code: Option<PublicErrorCode>,
}

/// The UI’s input data is returned separately from historical state information. The caller uses the same context to manage both the FIFO and projection processes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiTerminalInputSubmissionResult {
    pub context: TerminalCommandContext,
    pub history: TerminalInputSubmissionReceipt,
}

impl CommandsService {
    /// Events are written through the unique SessionService, and a valid acknowledgment context is returned. Only trusted entries will update the user’s history.
    ///
    /// @author kongweiguang
    pub async fn submit_ui_terminal_input(
        &self,
        request: UiTerminalSubmissionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<UiTerminalInputSubmissionResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端输入已取消"));
        }
        submit_ui_terminal_input(self, request, cancellation).await
    }

    /// By submitting a single command via SessionService, the OSC command blocks are retained and associated with the same writer receipt. Only after such association can historical data be added.
    ///
    /// @author kongweiguang
    pub async fn submit_ui_terminal_command(
        &self,
        input: UiTerminalInputRequest,
        command: String,
        before: TerminalCommandContext,
        record_history: bool,
        cancellation: CancellationToken,
    ) -> AppResult<UiTerminalInputSubmissionResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端命令提交已取消"));
        }

        let capture = is_ui_history_candidate(&input, &command, record_history);
        let session = if capture {
            self.session_info(input.binding.session_id.clone())
                .await
                .ok()
        } else {
            None
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端命令提交已取消"));
        }

        // The command text and the Enter key still involve the same admission process, as well as ACK.
        let acknowledgement = self
            .sessions
            .write_ui_command_submission_with_receipt(UiTerminalCommandSubmissionRequest {
                input: input.clone(),
                command: command.clone(),
            })
            .await?;
        let history = match (capture, session, acknowledgement.command_associated) {
            (true, Some(session), true) if !cancellation.is_cancelled() => {
                record_ui_terminal_submission_history_after_ack(
                    self,
                    input,
                    command,
                    before,
                    session,
                    acknowledgement.context.clone(),
                    acknowledgement.command_associated,
                )
                .await
            }
            _ => TerminalInputSubmissionReceipt::default(),
        };
        Ok(UiTerminalInputSubmissionResult {
            context: acknowledgement.context,
            history,
        })
    }

    /// It retains the original byte semantics of MCP write operations. Only those admissions that are confirmed by a single complete writer’s acknowledgment can be recorded as part of the Tool’s history.
    pub async fn write_mcp_terminal_input(
        &self,
        session_id: SessionId,
        data: String,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalInputSubmissionReceipt> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端输入已取消"));
        }
        write_mcp_terminal_input(self, session_id, data).await
    }
}

/// The UI path fixes the trusted context and session metadata before writing. After ACK, it reuses a unified record for the gate. If the write fails, it does not affect the historical storage.
///
/// @author kongweiguang
async fn submit_ui_terminal_input(
    commands: &CommandsService,
    request: UiTerminalSubmissionRequest,
    cancellation: CancellationToken,
) -> AppResult<UiTerminalInputSubmissionResult> {
    let capture = request.command.as_deref().and_then(|command| {
        is_ui_history_candidate(&request.input, command, request.record_history)
            .then_some(command.to_owned())
    });

    let before = if capture.is_some() {
        commands
            .sessions
            .terminal_command_context(request.input.binding.session_id.clone())
            .await
            .ok()
    } else {
        None
    };
    let session = if before.is_some() {
        commands
            .session_info(request.input.binding.session_id.clone())
            .await
            .ok()
    } else {
        None
    };
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("终端输入已取消"));
    }

    let (acknowledgement, command_associated) = if let Some(command) = capture.as_ref() {
        let receipt = commands
            .sessions
            .write_ui_command_submission_with_receipt(UiTerminalCommandSubmissionRequest {
                input: request.input.clone(),
                command: command.clone(),
            })
            .await?;
        (receipt.context, receipt.command_associated)
    } else {
        (
            commands
                .sessions
                .write_ui_input(request.input.clone())
                .await?,
            false,
        )
    };
    if cancellation.is_cancelled() {
        return Ok(UiTerminalInputSubmissionResult {
            context: acknowledgement,
            history: TerminalInputSubmissionReceipt::default(),
        });
    }
    let Some(command) = capture else {
        return Ok(UiTerminalInputSubmissionResult {
            context: acknowledgement,
            history: TerminalInputSubmissionReceipt::default(),
        });
    };
    let (Some(before), Some(session)) = (before, session) else {
        return Ok(UiTerminalInputSubmissionResult {
            context: acknowledgement,
            history: TerminalInputSubmissionReceipt::default(),
        });
    };
    let history = record_ui_terminal_submission_history_after_ack(
        commands,
        request.input,
        command,
        before,
        session,
        acknowledgement.clone(),
        command_associated,
    )
    .await;
    Ok(UiTerminalInputSubmissionResult {
        context: acknowledgement,
        history,
    })
}

/// The caller has confirmed that the history is enabled. Only when the writer gate is associated with the same binding/context and a write ACK is received, will the storage be touched. Historical failures will not be rolled back.
///
/// @author kongweiguang
async fn record_ui_terminal_submission_history_after_ack(
    commands: &CommandsService,
    input: UiTerminalInputRequest,
    command: String,
    before: TerminalCommandContext,
    session: SessionInfo,
    acknowledgement: TerminalCommandContext,
    command_associated: bool,
) -> TerminalInputSubmissionReceipt {
    let Some(expected) = input.expected_context else {
        return TerminalInputSubmissionReceipt::default();
    };
    if !command_associated
        || !is_ui_history_candidate(&input, &command, true)
        || !is_ui_history_context(&before, &input.binding)
        || expected != before.version()
        || !ui_submission_is_proven(&input, &before, &acknowledgement, &session, expected)
    {
        return TerminalInputSubmissionReceipt::default();
    }

    receipt_after_record(
        commands
            .record_history(history_request(
                command,
                CommandHistorySource::User,
                &session,
            ))
            .await,
    )
}

/// Only candidates with clear tracking information for “Enter” and “Security” actions will be accepted. The validity of shell/context/ACK values still requires independent verification in the future.
///
/// @author kongweiguang
fn is_ui_history_candidate(
    input: &UiTerminalInputRequest,
    command: &str,
    record_history: bool,
) -> bool {
    record_history
        && input.expected_context.is_some()
        && input.projection == UiInputProjection::Tracked
        && is_prompt_submit_event(&input.event)
        && is_history_text(command)
}

/// For MCP writes, historical qualifications are not considered during the approval process. For writer_ack cases where there is no admission or the content violates the contract requirements, only the historical records are skipped.
async fn write_mcp_terminal_input(
    commands: &CommandsService,
    session_id: SessionId,
    data: String,
) -> AppResult<TerminalInputSubmissionReceipt> {
    let command = single_printable_mcp_command(&data).map(str::to_owned);
    let payload_bytes = data.len();
    let session = if command.is_some() {
        // Reading the target metadata before writing is used to assemble historical records. The eligibility of the user is still determined by the writer admission information returned later.
        commands.session_info(session_id.clone()).await.ok()
    } else {
        None
    };

    // The pre-admission state, input generation, and complete writer acknowledgment come from a single atomic acknowledgment, to avoid race conditions caused by fast prompts.
    let write_receipt = commands
        .sessions
        .write_with_receipt(session_id.clone(), data.into_bytes())
        .await?;
    let Some(command) = command else {
        return Ok(TerminalInputSubmissionReceipt::default());
    };
    if !mcp_history_admission_is_proven(
        write_receipt.admission.as_ref(),
        &session_id,
        write_receipt.acknowledged_bytes,
        payload_bytes,
    ) {
        return Ok(TerminalInputSubmissionReceipt::default());
    }
    let Some(admission) = write_receipt.admission.as_ref() else {
        return Ok(TerminalInputSubmissionReceipt::default());
    };
    let Some(session) = session.as_ref() else {
        return Ok(TerminalInputSubmissionReceipt::default());
    };
    if !history_session_matches_admission(session, admission) {
        return Ok(TerminalInputSubmissionReceipt::default());
    }

    Ok(receipt_after_record(
        commands
            .record_history(history_request(
                command,
                CommandHistorySource::Tool,
                session,
            ))
            .await,
    ))
}

/// The prompt epoch for UI acknowledgment allows for immediate commands to be issued before the write acknowledgment is retrieved.
fn ui_submission_is_proven(
    input: &UiTerminalInputRequest,
    before: &TerminalCommandContext,
    acknowledgement: &TerminalCommandContext,
    session: &SessionInfo,
    expected: TerminalCommandContextVersion,
) -> bool {
    let next_input_generation = expected.input_generation.checked_add(1);
    input.expected_context == Some(expected)
        && input.projection == UiInputProjection::Tracked
        && is_prompt_submit_event(&input.event)
        && is_ui_history_context(before, &input.binding)
        && expected == before.version()
        && session.lifecycle == SessionLifecycle::Running
        && session.session_id == input.binding.session_id
        && session.owner == input.binding.owner
        && acknowledgement.session_id == before.session_id
        && acknowledgement.owner == before.owner
        && acknowledgement.session_generation == expected.session_generation
        && acknowledgement.prompt_epoch >= expected.prompt_epoch
        && next_input_generation == Some(acknowledgement.input_generation)
}

/// Only those User sources that are associated with the UI, are valid, and correspond to the currently entered prompt will be captured.
fn is_ui_history_context(context: &TerminalCommandContext, binding: &UiSessionBinding) -> bool {
    matches!(&binding.owner, SessionOwner::Ui { .. })
        && context.session_id == binding.session_id
        && context.owner == binding.owner
        && context.session_generation == binding.session_generation
        && context.availability == TerminalCommandAvailability::Available
        && context.prompt_ready
        && !context.alternate_screen
        && context.shell_dialect != RemoteShellDialect::Unknown
        && !context.prompt_line_empty
}

/// The historical qualifications for MCP only read the previous states and generations of the same complete writer ACK, without needing to guess the ownership through subsequent snapshots.
fn mcp_history_admission_is_proven(
    admission: Option<&TerminalWriteAdmission>,
    expected_session_id: &SessionId,
    acknowledged_bytes: usize,
    payload_bytes: usize,
) -> bool {
    let Some(admission) = admission else {
        return false;
    };
    let next_generation = admission.input_generation_before.checked_add(1);
    acknowledged_bytes == payload_bytes
        && payload_bytes > 0
        && &admission.session_id == expected_session_id
        && admission.lifecycle == SessionLifecycle::Running
        && admission.shell_dialect != RemoteShellDialect::Unknown
        && admission.shell_integration_enabled
        && admission.shell_integration_observed
        && admission.prompt_ready
        && admission.prompt_line_empty
        && !admission.alternate_screen
        && next_generation == Some(admission.accepted_input_generation)
}

/// The admission decision determines whether to record the snapshot. Before this input, only the target and cwd are provided, and they must belong to the same running session.
fn history_session_matches_admission(
    session: &SessionInfo,
    admission: &TerminalWriteAdmission,
) -> bool {
    session.session_id == admission.session_id
        && session.owner == admission.owner
        && session.lifecycle == SessionLifecycle::Running
        && admission.lifecycle == SessionLifecycle::Running
}

/// Only the final CR/LF character is removed. All other line breaks, ANSI characters, NULs, and other control characters in the text are ignored.
fn single_printable_mcp_command(data: &str) -> Option<&str> {
    let command = data
        .strip_suffix("\r\n")
        .or_else(|| data.strip_suffix('\r'))
        .or_else(|| data.strip_suffix('\n'))?;
    if command.trim().is_empty()
        || command.chars().any(|character| character.is_control())
        || command.len() > 32_000
        || command.chars().count() > 4_000
    {
        return None;
    }
    Some(command)
}

/// Unnormalized shell control sequences are not recorded; they are only allowed to appear in multi-line drafts within the UI projection.
fn is_history_text(command: &str) -> bool {
    !command.trim().is_empty()
        && !command
            .chars()
            .any(|character| character.is_control() && character != '\n')
        && NormalizedCommandHistory::new(command).is_ok()
}

/// Just treat the unmodified “Enter” key input as a single line of input. The Kitty mode can distinguish between different combination keys; additionally, the Alt key is also used to prefix with “ESC”.
fn is_prompt_submit_event(event: &TerminalInputEvent) -> bool {
    let is_enter = |key: &kerminal_terminal::input::TerminalKeyEvent| {
        key.key == TerminalKey::Enter
            && key.phase == KeyPhase::Press
            && key.modifiers == Default::default()
    };
    match event {
        TerminalInputEvent::Key(key) | TerminalInputEvent::KeyWithText { event: key, .. } => {
            is_enter(key)
        }
        TerminalInputEvent::Text(_)
        | TerminalInputEvent::Paste(_)
        | TerminalInputEvent::Mouse(_)
        | TerminalInputEvent::Wheel { .. }
        | TerminalInputEvent::Focus(_) => false,
    }
}

/// Construct a single historical request from the bound sessions. The source and target are determined by the application, not external parameters.
fn history_request(
    command: String,
    source: CommandHistorySource,
    session: &SessionInfo,
) -> CommandHistoryRecordRequest {
    CommandHistoryRecordRequest {
        command,
        source,
        target: execution::history_target(&session.target),
        record: Some(true),
        session_id: Some(session.session_id.clone()),
        pane_id: execution::owner_pane(&session.owner),
        tab_id: execution::owner_tab(&session.owner),
        profile_id: None,
        remote_host_id: execution::target_host(&session.target),
        cwd: execution::target_cwd(&session.target),
        shell: execution::local_shell(&session.target),
    }
}

/// The failure of the historical storage operation is a secondary result of the process that has already been performed on the terminal. It is not possible for the caller to consider the entire operation as having failed to send data.
fn receipt_after_record(
    result: AppResult<CommandHistoryRecordResult>,
) -> TerminalInputSubmissionReceipt {
    match result {
        Ok(history_record) => TerminalInputSubmissionReceipt {
            history_record: Some(history_record),
            history_error_code: None,
        },
        Err(error) => TerminalInputSubmissionReceipt {
            history_record: None,
            history_error_code: Some(error.public_code()),
        },
    }
}

impl Default for TerminalInputSubmissionReceipt {
    /// When the recorded limit is not reached, it simply means that the history data has not been attempted to be stored. The success of the input operation has been confirmed independently by the outer layers.
    fn default() -> Self {
        Self {
            history_record: None,
            history_error_code: None,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/command_submission.rs"]
mod tests;
