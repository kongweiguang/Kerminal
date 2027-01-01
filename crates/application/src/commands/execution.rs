//! Single command sending and historical use cases.
//!
//! @author kongweiguang

use kerminal_domain::{
    commands::{CommandHistoryRecordRequest, CommandHistorySource, CommandHistoryTarget},
    sessions::{SessionLifecycle, SessionOwner, SessionTarget},
};
use tokio_util::sync::CancellationToken;

use crate::sessions::{UiCommandLineRequest, UiSessionBinding};

use super::{AppError, AppResult, CommandsService};

/// The sent facts are returned separately from the historical persist to disk results, to avoid misreporting executed commands as not sent due to database failures.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandExecutionReceipt {
    pub sent: bool,
    /// Regular commands maintain the interactive PTY input semantics; the "write ack" command does not indicate that the shell has completed the command.
    pub completion_tracked: bool,
    pub history_recorded: Option<bool>,
    pub history_skip_reason: Option<String>,
    pub history_error_code: Option<super::PublicErrorCode>,
}

impl CommandsService {
    /// All regular commands must also include the “generation” of the visible pane; historical data is only submitted after being confirmed by the atomic writer.
    ///
    /// @author kongweiguang
    pub async fn send_ui_command(
        &self,
        binding: UiSessionBinding,
        command: String,
        record: bool,
        cancellation: CancellationToken,
    ) -> AppResult<CommandExecutionReceipt> {
        validate_command_text(&command)?;
        if !matches!(&binding.owner, SessionOwner::Ui { .. }) {
            return Err(AppError::conflict("命令输入必须绑定可见 UI 分屏"));
        }
        let session_id = binding.session_id.clone();
        let _command_guard = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("命令发送已取消")),
            guard = self.command_coordinator.acquire(&session_id) => guard,
        };
        let session = self.session_info(session_id.clone()).await?;
        if session.lifecycle != SessionLifecycle::Running || session.owner != binding.owner {
            return Err(AppError::conflict("指定终端会话当前不可执行命令"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令发送已取消；终端尚未接纳本次写入"));
        }

        // The “writer” entry requires re-validation as both “owner” and “generation” within the same session gate. The caller cannot separate the text content from the “Enter” command.
        self.sessions
            .submit_ui_command_line(UiCommandLineRequest {
                binding,
                command: command.clone(),
            })
            .await?;

        let history = self
            .record_history(CommandHistoryRecordRequest {
                command,
                source: CommandHistorySource::User,
                target: history_target(&session.target),
                record: Some(record),
                session_id: Some(session.session_id),
                pane_id: owner_pane(&session.owner),
                tab_id: owner_tab(&session.owner),
                profile_id: None,
                remote_host_id: target_host(&session.target),
                cwd: target_cwd(&session.target),
                shell: local_shell(&session.target),
            })
            .await;
        Ok(match history {
            Ok(result) => CommandExecutionReceipt {
                sent: true,
                completion_tracked: false,
                history_recorded: Some(result.recorded),
                history_skip_reason: result.skip_reason,
                history_error_code: None,
            },
            Err(error) => CommandExecutionReceipt {
                sent: true,
                completion_tracked: false,
                history_recorded: None,
                history_skip_reason: None,
                history_error_code: Some(error.public_code()),
            },
        })
    }
}

/// Reject empty commands, overly long text bodies, and NUL characters. This helps prevent uncontrolled input from entering the terminal interface.
fn validate_command_text(command: &str) -> AppResult<()> {
    if command.trim().is_empty() || command.chars().count() > 16_000 || command.contains('\0') {
        return Err(AppError::invalid("命令内容为空或超过长度限制"));
    }
    Ok(())
}

/// Only uses the historical type mapped from the actual session target, without relying on UI text or default target inference protocols.
pub(super) fn history_target(target: &SessionTarget) -> CommandHistoryTarget {
    match target {
        SessionTarget::Local(_) => CommandHistoryTarget::Local,
        SessionTarget::Ssh(_) => CommandHistoryTarget::Ssh,
        SessionTarget::Telnet(_) => CommandHistoryTarget::Telnet,
        SessionTarget::Serial(_) => CommandHistoryTarget::Serial,
        SessionTarget::Container(_) => CommandHistoryTarget::Container,
    }
}

/// Only the split pane created by the UI is recorded. The backend Agent/MCP session is not simulated as a visible split pane.
pub(super) fn owner_pane(owner: &SessionOwner) -> Option<kerminal_domain::identity::PaneId> {
    match owner {
        SessionOwner::Ui { pane_id, .. } => Some(pane_id.clone()),
        SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => None,
    }
}

/// Only the tabs displayed in the UI are recorded. Backend commands are still accurately associated through the session ID.
pub(super) fn owner_tab(owner: &SessionOwner) -> Option<kerminal_domain::identity::TabId> {
    match owner {
        SessionOwner::Ui { tab_id, .. } => Some(tab_id.clone()),
        SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => None,
    }
}

/// Read the host reference from the actual target connection, to avoid writing incorrect host context to containers or local commands.
pub(super) fn target_host(target: &SessionTarget) -> Option<kerminal_domain::identity::HostId> {
    match target {
        SessionTarget::Ssh(target) => Some(target.host_id.clone()),
        SessionTarget::Container(target) => target.host_id.clone(),
        SessionTarget::Local(_) | SessionTarget::Telnet(_) | SessionTarget::Serial(_) => None,
    }
}

/// Extract the working directory configured by the user from the target definition. Unknown directories on the remote side will remain as default values, without any attempts at guessing them.
pub(super) fn target_cwd(target: &SessionTarget) -> Option<String> {
    match target {
        SessionTarget::Local(target) => target.working_directory.as_ref(),
        SessionTarget::Ssh(target) => target.working_directory.as_ref(),
        SessionTarget::Telnet(_) | SessionTarget::Serial(_) | SessionTarget::Container(_) => None,
    }
    .map(|path| path.to_string_lossy().into_owned())
}

/// The local shell markers only store the name of the executable file, without including any configuration files or detailed startup parameters in the search metadata.
pub(super) fn local_shell(target: &SessionTarget) -> Option<String> {
    let SessionTarget::Local(target) = target else {
        return None;
    };
    Some(
        std::path::Path::new(target.program.as_os_str())
            .file_name()
            .unwrap_or(target.program.as_os_str())
            .to_string_lossy()
            .into_owned(),
    )
}
