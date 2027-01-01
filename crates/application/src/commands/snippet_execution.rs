//! Fragment submission and managed execution: Directly send data using fixed UI bindings. Original directory information and completion tracking are kept separately.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, fmt, sync::Arc, time::Duration};

use kerminal_domain::{
    commands::{
        CommandHistoryRecordRequest, CommandHistoryRecordResult, CommandHistorySource,
        SnippetApplicabilityStatus, SnippetDefinition, SnippetPreferenceKey, SnippetRisk,
        SnippetUsageAction, SnippetUsageReceipt, SnippetUsageRecordRequest,
        assess_snippet_applicability,
    },
    preferences::ConfigRevision,
    sessions::{SessionInfo, SessionLifecycle, SessionOwner, SessionTarget},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    AppError, AppResult, PublicErrorCode,
    commands::execution::{
        history_target, local_shell, owner_pane, owner_tab, target_cwd, target_host,
    },
    commands::{
        CommandsService, SnippetCatalogRevision, SnippetExecutionCatalogSnapshot,
        SnippetRenderDialect, SnippetRenderResult,
    },
    sessions::{
        SessionFilter, SessionService, ShellCommandOutcome, ShellCommandRequest,
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandContextVersion,
        TerminalCommandUnavailableReason, TerminalInputEvent, UiInputProjection, UiSessionBinding,
        UiSnippetCommandLineRequest, UiTerminalInputRequest,
    },
};

/// The fragment operation follows the long command budget of the workflow, avoiding the loss of commands still tracked by the terminal due to UI timeout.
const SNIPPET_RUN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Summary of the security type for the target instance; confirmation does not include CWD, environment variables, remote commands, or credentials.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnippetRunTargetSummary {
    Local,
    Ssh,
    Container,
    Telnet,
    Serial,
}

/// Used to display information that needs confirmation before execution; sensitive variables are only shown in their original format, without any expanded values.
#[derive(Clone)]
pub struct SnippetRunConfirmationInfo {
    pub key: SnippetPreferenceKey,
    pub title: String,
    /// The terminal identity used during preview creation; it should not be changed to the currently selected target based on the tab information at the time of display.
    pub session_id: kerminal_domain::identity::SessionId,
    /// The UI owner is used during the preview creation process, enabling the UI to align the confirmation messages with the corresponding Panels/Tabs.
    pub owner: SessionOwner,
    pub risk: SnippetRisk,
    pub sensitive: bool,
    pub requires_confirmation: bool,
    pub target: SnippetRunTargetSummary,
    pub command_preview: String,
}

impl fmt::Debug for SnippetRunConfirmationInfo {
    /// The debugging output does not display command preview, to prevent templates or user inputs from accidentally being logged in the logs.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SnippetRunConfirmationInfo")
            .field("key", &self.key)
            .field("title", &self.title)
            .field("session_id", &self.session_id)
            .field("owner", &self.owner)
            .field("risk", &self.risk)
            .field("sensitive", &self.sensitive)
            .field("requires_confirmation", &self.requires_confirmation)
            .field("target", &self.target)
            .field("command_preview_bytes", &self.command_preview.len())
            .finish()
    }
}

/// The UI sends a request to execute a task. The values of the variables are only stored in memory, and do not appear in any debugging outputs or usage records.
pub struct SnippetRunPreparation {
    pub key: SnippetPreferenceKey,
    pub binding: UiSessionBinding,
    pub variables: BTreeMap<String, String>,
    /// The application's existing command history preferences; sensitive segments will still be forced to be skipped within the use cases.
    pub record_history: bool,
}

impl fmt::Debug for SnippetRunPreparation {
    /// Do not display the values of variables, especially those related to Secret type inputs.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SnippetRunPreparation")
            .field("key", &self.key)
            .field("binding", &self.binding)
            .field("variable_names", &self.variables.keys().collect::<Vec<_>>())
            .field("record_history", &self.record_history)
            .finish()
    }
}

/// One-time execution plan; Fields are private. The caller cannot replace the template, target, generation, or dialect settings.
pub struct SnippetRunPlan {
    plan_id: Uuid,
    snapshot: SnippetExecutionCatalogSnapshot,
    binding: UiSessionBinding,
    target: SessionTarget,
    dialect: SnippetRenderDialect,
    variables: BTreeMap<String, String>,
    command: String,
    record_history: bool,
    confirmation: SnippetRunConfirmationInfo,
}

impl fmt::Debug for SnippetRunPlan {
    /// The Debug version of `plan` only exposes stable identities and security metadata, without displaying the actual definitions of variables or rendering commands.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SnippetRunPlan")
            .field("key", &self.snapshot.key)
            .field("revision", &self.snapshot.revision)
            .field("binding", &self.binding)
            .field("risk", &self.confirmation.risk)
            .field("sensitive", &self.confirmation.sensitive)
            .field("command_bytes", &self.command.len())
            .field("record_history", &self.record_history)
            .finish_non_exhaustive()
    }
}

impl Drop for SnippetRunPlan {
    /// When the plan is completed, try to clear any remaining variables, expand all commands, and preview the results. This will help prevent sensitive values from staying in memory for too long.
    fn drop(&mut self) {
        for value in self.variables.values_mut() {
            value.zeroize();
        }
        self.command.zeroize();
        self.snapshot.definition.command.zeroize();
        self.confirmation.command_preview.zeroize();
    }
}

impl SnippetRunPlan {
    /// Return the snapshot generated during the creation of the plan. The content will not change due to subsequent changes in directories or tabs.
    pub fn confirmation(&self) -> &SnippetRunConfirmationInfo {
        &self.confirmation
    }

    /// This method is called only after the UI clearly confirms that the displayed information is correct. The token is bound to this plan, and cannot be used in any other execution plans.
    pub fn confirm(&self) -> SnippetRunConfirmation {
        SnippetRunConfirmation {
            plan_id: self.plan_id,
        }
    }
}

/// The input fields only save precise directory and prompt versions. There is no way to confirm the execution or implicitly send any output back.
#[derive(Debug)]
pub struct SnippetFillPlan {
    plan: SnippetRunPlan,
    context: TerminalCommandContextVersion,
}

/// An explicit confirmation token that is bound to a specific plan. It prevents the use of generic boolean values to confirm other directory items or targets.
pub struct SnippetRunConfirmation {
    plan_id: Uuid,
}

impl fmt::Debug for SnippetRunConfirmation {
    /// The plan’s nonce values are not publicly available. The debug logs only indicate that type-based authentication credentials are present.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SnippetRunConfirmation([redacted])")
    }
}

/// Only those real OSC 133 instances that have completed the process will have usage statistics recorded. Failed attempts are reported separately, and no false positives for successful commands are reported.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnippetRunUsage {
    Recorded(SnippetUsageReceipt),
    NotRecorded { error_code: PublicErrorCode },
}

/// The results of command history are independent of the completion status of the shell. If a policy decides to skip a command or if storage fails, the executed commands will still be reported as successful.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnippetRunHistory {
    NotRequested,
    SkippedSensitive,
    Evaluated(Arc<CommandHistoryRecordResult>),
    Failed { error_code: PublicErrorCode },
}

/// Commands that are successfully completed can have non-zero exit codes. The “Unknown” status does not trigger any usage metrics, and no implicit retry mechanism is provided.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnippetRunResult {
    Finished {
        command_id: String,
        exit_code: i32,
        usage: SnippetRunUsage,
        history: SnippetRunHistory,
    },
    Unknown {
        command_id: String,
        reason: crate::sessions::ShellCommandUnknownReason,
    },
}

/// The fragments run use cases, reuse commands, and define the execution boundaries of the same SessionService.
pub struct SnippetExecutionService {
    commands: Arc<CommandsService>,
    sessions: Arc<dyn SessionService>,
}

impl SnippetExecutionService {
    /// The combined root data is transmitted to the shared application service, thereby avoiding the need for separate directories, terminals, or storage instances for processing the data.
    pub fn new(commands: Arc<CommandsService>, sessions: Arc<dyn SessionService>) -> Self {
        Self { commands, sessions }
    }

    /// For the "main" component, only the current preview is used for filling in; it does not rely
    /// on any shell integration or idle prompts. The "writer" component ensures that bindings are
    /// properly handled, preventing changes after the target is changed. Similar to "main", leading
    /// and trailing spaces are removed first, and line breaks are also prevented. Indentations
    /// within lines are retained, and unknown responses cannot be replayed automatically.
    ///
    /// @author kongweiguang
    pub async fn fill_direct(
        &self,
        rendered: SnippetRenderResult,
        binding: UiSessionBinding,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalCommandContext> {
        let command = Zeroizing::new(rendered.command);
        let command = command.trim();
        if command.is_empty() || command.contains(['\r', '\n']) {
            return Err(AppError::invalid("填入只支持非空单行命令"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段填入已取消"));
        }
        if !matches!(&binding.owner, SessionOwner::Ui { .. }) {
            return Err(AppError::conflict("命令片段目标不属于可见终端"));
        }
        let session = self
            .sessions
            .list(SessionFilter::default())
            .await?
            .into_iter()
            .find(|session| session.session_id == binding.session_id)
            .ok_or_else(|| AppError::not_found("指定终端会话不存在"))?;
        if session.lifecycle != SessionLifecycle::Running || session.owner != binding.owner {
            return Err(AppError::conflict("命令片段目标会话已变化或已关闭"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段填入已取消"));
        }
        self.sessions
            .write_ui_input(UiTerminalInputRequest {
                binding,
                expected_context: None,
                projection: UiInputProjection::Tracked,
                event: TerminalInputEvent::Paste(command.to_string()),
            })
            .await
    }

    /// Sends the value defined by the user at the current moment, without reading any information from the catalog, platform, scope, shell, or prompt settings.
    ///
    /// The session owner and the state before running are used to reject outdated targets.
    /// Ultimately, the owner/generation is still determined by the session writer during the same
    /// transaction as Paste+Enter. The writer’s errors are not replayed; the cancel operation only
    /// takes effect before writing begins, thereby avoiding interrupting a write operation on a
    /// terminal whose receipt status is unknown.
    ///
    /// @author kongweiguang
    pub async fn send_direct(
        &self,
        rendered: SnippetRenderResult,
        binding: UiSessionBinding,
        record_history: bool,
        cancellation: CancellationToken,
    ) -> AppResult<SnippetRunHistory> {
        let SnippetRenderResult { command, sensitive } = rendered;
        let command = Zeroizing::new(command);
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段发送已取消"));
        }
        if !matches!(&binding.owner, SessionOwner::Ui { .. }) {
            return Err(AppError::conflict("命令片段目标不属于可见终端"));
        }
        let session = self
            .sessions
            .list(SessionFilter::default())
            .await?
            .into_iter()
            .find(|session| session.session_id == binding.session_id)
            .ok_or_else(|| AppError::not_found("指定终端会话不存在"))?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段发送已取消"));
        }
        if session.lifecycle != SessionLifecycle::Running || session.owner != binding.owner {
            return Err(AppError::conflict("命令片段目标会话已变化或已关闭"));
        }

        if command.trim().is_empty() {
            return Err(AppError::invalid("命令片段内容为空"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段发送已取消"));
        }
        self.sessions
            .submit_ui_snippet_command_line(UiSnippetCommandLineRequest {
                binding,
                command: command.to_string(),
            })
            .await?;

        let history = if !record_history {
            SnippetRunHistory::NotRequested
        } else if sensitive {
            SnippetRunHistory::SkippedSensitive
        } else {
            match self
                .commands
                .record_history(CommandHistoryRecordRequest {
                    command: command.to_string(),
                    source: CommandHistorySource::Snippet,
                    target: history_target(&session.target),
                    record: Some(true),
                    session_id: Some(session.session_id.clone()),
                    pane_id: owner_pane(&session.owner),
                    tab_id: owner_tab(&session.owner),
                    profile_id: None,
                    remote_host_id: target_host(&session.target),
                    cwd: target_cwd(&session.target),
                    shell: local_shell(&session.target),
                })
                .await
            {
                Ok(result) => SnippetRunHistory::Evaluated(Arc::new(result)),
                Err(error) => SnippetRunHistory::Failed {
                    error_code: error.public_code(),
                },
            }
        };
        Ok(history)
    }

    /// Freeze the current precise directory item, UI binding, generation settings, and trusted shell dialect into a single execution plan.
    pub async fn prepare_run(&self, request: SnippetRunPreparation) -> AppResult<SnippetRunPlan> {
        if !matches!(&request.binding.owner, SessionOwner::Ui { .. }) {
            return Err(AppError::conflict("命令片段只能运行在明确绑定的可见终端中"));
        }
        let snapshot = self
            .commands
            .get_snippet_execution_snapshot(request.key.clone())
            .await?
            .ok_or_else(|| AppError::not_found("命令片段目录项不存在"))?;
        if snapshot.key != request.key {
            return Err(AppError::conflict("命令片段目录身份与请求不匹配"));
        }

        let (session, context, dialect) = self
            .resolve_ui_binding(&request.binding, None, None)
            .await?;
        ensure_snippet_applicability(&snapshot, Some(context.shell_dialect))?;
        let rendered = self
            .commands
            .render_snippet_for_binding(&snapshot.definition, &request.binding, &request.variables)
            .await?;
        let sensitive = rendered.sensitive;
        let risk = snapshot.definition.risk;
        let requires_confirmation = requires_confirmation(risk, sensitive);
        let preview = if sensitive {
            snapshot.definition.command.clone()
        } else {
            rendered.command.clone()
        };
        let confirmation = SnippetRunConfirmationInfo {
            key: snapshot.key.clone(),
            title: snapshot.definition.title.clone(),
            session_id: session.session_id.clone(),
            owner: session.owner.clone(),
            risk,
            sensitive,
            requires_confirmation,
            target: target_summary(&session.target),
            command_preview: preview,
        };
        let SnippetRunPreparation {
            key: _,
            binding,
            variables,
            record_history,
        } = request;
        let plan = SnippetRunPlan {
            plan_id: Uuid::new_v4(),
            snapshot,
            binding,
            target: session.target,
            dialect,
            variables,
            command: rendered.command,
            record_history,
            confirmation,
        };
        Ok(plan)
    }

    /// Enter the configuration using a trusted template. This configuration must be consistent with the definitions and versions displayed in the UI. Only plain text that does not involve the submission of commands is allowed.
    /// @author kongweiguang
    pub async fn prepare_fill(
        &self,
        request: SnippetRunPreparation,
        expected_definition: SnippetDefinition,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<SnippetFillPlan> {
        let plan = self.prepare_run(request).await?;
        let revision_matches = match (&plan.snapshot.revision, expected_revision) {
            (SnippetCatalogRevision::User(actual), Some(expected)) => *actual == expected,
            (SnippetCatalogRevision::Builtin { .. }, None) => true,
            _ => false,
        };
        if plan.snapshot.definition != expected_definition || !revision_matches {
            return Err(AppError::conflict(
                "命令片段在填入前已变化，请重新选择后核对",
            ));
        }
        if plan.command.is_empty() || plan.command.chars().any(char::is_control) {
            return Err(AppError::invalid(
                "填入只支持单行命令；多行内容请通过运行预览执行",
            ));
        }
        let (_, context, _) = self
            .resolve_ui_binding(&plan.binding, Some(&plan.target), Some(plan.dialect))
            .await?;
        Ok(SnippetFillPlan {
            plan,
            context: context.version(),
        })
    }

    /// Before writing, ensure that the directory, target, dialect, and prompt version are correctly set. The underlying writer component checks the context before performing any operations; only “Paste” actions are performed, and unknown results are not replayed.
    /// @author kongweiguang
    pub async fn fill(
        &self,
        fill: SnippetFillPlan,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalCommandContext> {
        let plan = &fill.plan;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("片段填入已取消"));
        }
        let current = self
            .commands
            .get_snippet_execution_snapshot(plan.snapshot.key.clone())
            .await?
            .ok_or_else(|| AppError::not_found("命令片段已不存在"))?;
        if !same_catalog_snapshot(&plan.snapshot, &current) {
            return Err(AppError::conflict("命令片段在填入期间已变化，请重新核对"));
        }
        let (_, context, _) = self
            .resolve_ui_binding(&plan.binding, Some(&plan.target), Some(plan.dialect))
            .await?;
        if context.version() != fill.context {
            return Err(AppError::conflict(
                "终端输入在填入期间已变化，请核对终端后重新填入",
            ));
        }
        let mut rendered = self
            .commands
            .render_snippet_for_binding(&plan.snapshot.definition, &plan.binding, &plan.variables)
            .await?;
        let matches =
            rendered.command == plan.command && rendered.sensitive == plan.confirmation.sensitive;
        rendered.command.zeroize();
        if !matches {
            return Err(AppError::conflict("命令片段解析结果已变化，请重新核对"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("片段填入已取消"));
        }
        self.sessions
            .write_ui_input(UiTerminalInputRequest {
                binding: plan.binding.clone(),
                expected_context: Some(fill.context),
                projection: UiInputProjection::Tracked,
                event: TerminalInputEvent::Paste(plan.command.clone()),
            })
            .await
    }

    /// Before running, please recheck the values for directory revision, target, generation, dialect, and plan-bound. Then, submit the managed shell command once again.
    pub async fn run(
        &self,
        plan: SnippetRunPlan,
        confirmation: Option<SnippetRunConfirmation>,
        cancellation: CancellationToken,
    ) -> AppResult<SnippetRunResult> {
        validate_confirmation(&plan, confirmation.as_ref())?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段运行已取消"));
        }

        let current = self
            .commands
            .get_snippet_execution_snapshot(plan.snapshot.key.clone())
            .await?
            .ok_or_else(|| AppError::not_found("命令片段已不存在"))?;
        if !same_catalog_snapshot(&plan.snapshot, &current) {
            return Err(AppError::conflict("命令片段在确认后已变化，请重新预览"));
        }

        let (_, before_context, current_dialect) = self
            .resolve_ui_binding(&plan.binding, Some(&plan.target), Some(plan.dialect))
            .await?;
        ensure_snippet_applicability(&plan.snapshot, Some(before_context.shell_dialect))?;
        let mut rendered = self
            .commands
            .render_snippet_for_binding(&plan.snapshot.definition, &plan.binding, &plan.variables)
            .await?;
        let rendered_matches = rendered.sensitive == plan.confirmation.sensitive
            && rendered.command == plan.command
            && current_dialect == plan.dialect;
        rendered.command.zeroize();
        if !rendered_matches {
            return Err(AppError::conflict(
                "命令片段目标或 shell 方言已变化，请重新预览",
            ));
        }
        let (session, after_context, after_dialect) = self
            .resolve_ui_binding(&plan.binding, Some(&plan.target), Some(plan.dialect))
            .await?;
        if before_context != after_context || after_dialect != plan.dialect {
            return Err(AppError::conflict("命令片段目标状态在提交前已变化"));
        }
        ensure_snippet_applicability(&plan.snapshot, Some(after_context.shell_dialect))?;

        let command_id = Uuid::new_v4().to_string();
        let request = ShellCommandRequest {
            session_id: plan.binding.session_id.clone(),
            expected_ui_binding: Some(plan.binding.clone()),
            command_id: command_id.clone(),
            command: plan.command.clone(),
            timeout: SNIPPET_RUN_TIMEOUT,
        };
        // It is not possible to execute the `future` in the outer `select` clause. The `SessionService` is responsible for converting cancellations into provable results.
        let outcome = self
            .sessions
            .execute_shell_command(request, cancellation)
            .await?;
        match outcome {
            ShellCommandOutcome::Finished {
                command_id: reported_command_id,
                exit_code,
            } => {
                if reported_command_id != command_id {
                    return Err(AppError::outcome_unknown(
                        "终端命令回执与本次片段请求不匹配",
                    ));
                }
                let history = self.record_finished_history(&plan, &session).await;
                let usage = match self
                    .commands
                    .record_snippet_usage(SnippetUsageRecordRequest {
                        receipt_id: command_id.clone(),
                        key: plan.snapshot.key.clone(),
                        action: SnippetUsageAction::Run,
                    })
                    .await
                {
                    Ok(receipt) => SnippetRunUsage::Recorded(receipt),
                    Err(error) => SnippetRunUsage::NotRecorded {
                        error_code: error.public_code(),
                    },
                };
                Ok(SnippetRunResult::Finished {
                    command_id,
                    exit_code,
                    usage,
                    history,
                })
            }
            ShellCommandOutcome::Unknown {
                command_id: reported_command_id,
                reason,
            } => {
                if reported_command_id != command_id {
                    return Err(AppError::outcome_unknown(
                        "终端未知结果与本次片段请求不匹配",
                    ));
                }
                Ok(SnippetRunResult::Unknown { command_id, reason })
            }
        }
    }

    /// Only writes to the regular history when the command receipt matches expectations and the process has completed successfully. The content of sensitive commands will never be stored in the repository.
    /// @author kongweiguang
    async fn record_finished_history(
        &self,
        plan: &SnippetRunPlan,
        session: &SessionInfo,
    ) -> SnippetRunHistory {
        if !plan.record_history {
            return SnippetRunHistory::NotRequested;
        }
        if plan.confirmation.sensitive {
            return SnippetRunHistory::SkippedSensitive;
        }
        match self
            .commands
            .record_history(CommandHistoryRecordRequest {
                command: plan.command.clone(),
                source: CommandHistorySource::Snippet,
                target: history_target(&session.target),
                record: Some(true),
                session_id: Some(session.session_id.clone()),
                pane_id: owner_pane(&session.owner),
                tab_id: owner_tab(&session.owner),
                profile_id: None,
                remote_host_id: target_host(&session.target),
                cwd: target_cwd(&session.target),
                shell: local_shell(&session.target),
            })
            .await
        {
            Ok(result) => SnippetRunHistory::Evaluated(Arc::new(result)),
            Err(error) => SnippetRunHistory::Failed {
                error_code: error.public_code(),
            },
        }
    }

    /// It is necessary to verify the UI owner, session generation, and prompt availability
    /// separately, to avoid falsely reporting unknown input states as target drift. Terminals that
    /// cannot be verified should be kept in a fail-closed state, and recovery prompts should be
    /// provided based on the specific reasons for their unavailability.
    ///
    /// @author kongweiguang
    async fn resolve_ui_binding(
        &self,
        binding: &UiSessionBinding,
        expected_target: Option<&SessionTarget>,
        expected_dialect: Option<SnippetRenderDialect>,
    ) -> AppResult<(
        SessionInfo,
        crate::sessions::TerminalCommandContext,
        SnippetRenderDialect,
    )> {
        if !matches!(&binding.owner, SessionOwner::Ui { .. }) {
            return Err(AppError::conflict("命令片段目标不属于可见终端"));
        }
        let session = self
            .sessions
            .list(SessionFilter::default())
            .await?
            .into_iter()
            .find(|session| session.session_id == binding.session_id)
            .ok_or_else(|| AppError::not_found("指定终端会话不存在"))?;
        if session.lifecycle != SessionLifecycle::Running
            || session.owner != binding.owner
            || expected_target.is_some_and(|target| target != &session.target)
        {
            return Err(AppError::conflict("命令片段目标会话已变化或已关闭"));
        }
        let context = self
            .sessions
            .terminal_command_context(binding.session_id.clone())
            .await?;
        if context.session_id != binding.session_id
            || context.owner != binding.owner
            || context.session_generation != binding.session_generation
        {
            return Err(AppError::conflict("命令片段目标绑定或会话代次已变化"));
        }
        if let TerminalCommandAvailability::Unavailable(reason) = context.availability {
            let message = match reason {
                TerminalCommandUnavailableReason::NonUiOwner => "命令片段目标不属于可见终端",
                TerminalCommandUnavailableReason::SessionNotRunning => "命令片段目标会话当前未运行",
                TerminalCommandUnavailableReason::ShellIntegrationDisabled => {
                    "终端 Shell 集成未启用，无法安全确认命令提示符"
                }
                TerminalCommandUnavailableReason::ShellIntegrationNotObserved => {
                    "尚未确认终端 Shell 集成状态，请等待提示符状态可用"
                }
                TerminalCommandUnavailableReason::PromptNotReady => {
                    "终端当前没有可确认的空闲命令提示符，请等待提示符就绪后重试"
                }
                TerminalCommandUnavailableReason::AlternateScreen => {
                    "终端处于备用屏幕，无法确认命令提示符"
                }
                TerminalCommandUnavailableReason::UnsupportedShellDialect => {
                    "当前 Shell 方言无法安全确认命令提示符"
                }
                TerminalCommandUnavailableReason::ExternalInputObserved => {
                    "检测到外部终端输入，命令行状态无法确认"
                }
                TerminalCommandUnavailableReason::InputWritePending => {
                    "终端输入尚未完成回执，无法确认命令行状态"
                }
                TerminalCommandUnavailableReason::UiInputProjectionInvalidated => {
                    "终端输入状态暂不可核对，请回到新的命令提示符后重试"
                }
                TerminalCommandUnavailableReason::ManagedCommandActive => {
                    "终端正在执行其他受管命令，请等待结束后重试"
                }
            };
            return Err(AppError::conflict(message));
        }
        let dialect = SnippetRenderDialect::from_trusted_shell(context.shell_dialect)?;
        if expected_dialect.is_some_and(|expected| expected != dialect) {
            return Err(AppError::conflict("命令片段 shell 方言已变化"));
        }
        Ok((session, context, dialect))
    }
}

/// Only read-only files or non-sensitive segments do not require confirmation. Any modifications or sensitive data input requires explicit approval through a planned approach.
fn requires_confirmation(risk: SnippetRisk, sensitive: bool) -> bool {
    sensitive || risk != SnippetRisk::Inspect
}

/// Compare the sources, revisions, and full definitions of snapshots to avoid relying on the order of the list, titles, or local equality of templates.
fn same_catalog_snapshot(
    expected: &SnippetExecutionCatalogSnapshot,
    actual: &SnippetExecutionCatalogSnapshot,
) -> bool {
    expected.key == actual.key
        && expected.revision == actual.revision
        && expected.definition == actual.definition
        && expected.platforms == actual.platforms
        && expected.shells == actual.shells
}

/// When preparing and submitting rules for boundary reuse, it’s important to only prevent conflicts within the same domain. Only those cases with credible evidence should be considered for intervention.
fn ensure_snippet_applicability(
    snapshot: &SnippetExecutionCatalogSnapshot,
    shell_dialect: Option<kerminal_domain::connections::RemoteShellDialect>,
) -> AppResult<()> {
    let assessment = assess_snippet_applicability(
        snapshot.key.origin,
        &snapshot.platforms,
        &snapshot.shells,
        shell_dialect,
    );
    if assessment.status == SnippetApplicabilityStatus::Incompatible {
        return Err(AppError::capability_not_supported(
            "当前 shell 与此内置片段声明的 shell 范围不兼容",
        ));
    }
    Ok(())
}

/// Map the target to a secure digest that contains no path information, environment details, or remote commands.
fn target_summary(target: &SessionTarget) -> SnippetRunTargetSummary {
    match target {
        SessionTarget::Local(_) => SnippetRunTargetSummary::Local,
        SessionTarget::Ssh(_) => SnippetRunTargetSummary::Ssh,
        SessionTarget::Container(_) => SnippetRunTargetSummary::Container,
        SessionTarget::Telnet(_) => SnippetRunTargetSummary::Telnet,
        SessionTarget::Serial(_) => SnippetRunTargetSummary::Serial,
    }
}

/// It has been verified that the verification token corresponds precisely to the execution plan. Any unauthorized use or reuse across different plans will be rejected at the terminal boundary.
fn validate_confirmation(
    plan: &SnippetRunPlan,
    confirmation: Option<&SnippetRunConfirmation>,
) -> AppResult<()> {
    match (plan.confirmation.requires_confirmation, confirmation) {
        (true, None) => Err(AppError::conflict("运行此命令片段需要明确确认")),
        (true, Some(token)) | (false, Some(token)) if token.plan_id != plan.plan_id => {
            Err(AppError::conflict("命令片段确认不属于当前运行计划"))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/snippet_execution.rs"]
mod tests;
