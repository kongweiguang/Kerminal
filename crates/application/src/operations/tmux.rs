//! tmux commands are used to manage the attach operation for a unique terminal session.
//!
//! Programs and parameters are always transmitted separately. SSH attach uses a trusted connection lease to establish a PTY transport mechanism.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_domain::{
    operations::{
        TmuxAttachPlan, TmuxMutationReceipt, TmuxPane, TmuxPaneCapture, TmuxSession, TmuxTarget,
        TmuxWindow,
    },
    sessions::{
        LocalSessionTarget, SessionInfo, SessionOwner, SessionTarget, SshSessionTarget,
        TerminalSize,
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult,
    connections::{
        ConnectionIntent, LeasedSessionTransportControl, RemoteConnectionLease,
        RemoteConnectionService, TerminalOpenRequest, management::HostManagementService,
    },
    preferences::ProfileRepository,
    sessions::{
        CreateSessionRequest, SessionOpenCleanupOwner, SessionService, SessionTransport,
        SessionTransportFactory, SessionTransportOpenError,
    },
};

use super::{
    CommandExecutionLimits, CommandExecutionTarget, CommandInvocation, OperationsCommandExecutor,
    execute_with_deadline,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(12);
const OUTPUT_LIMIT: usize = 512 * 1024;
const CAPTURE_OUTPUT_LIMIT: usize = 1024 * 1024;
const FIELD_SEPARATOR: char = '\u{1f}';

/// The availability detection distinguishes between connection errors and the fact that the target does not have tmux installed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TmuxCapability {
    pub target_ref: String,
    pub available: bool,
    pub version: Option<String>,
    pub reason: Option<String>,
}

/// The creation request does not accept shell-based text. The name and directory are passed as separate argv elements.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TmuxCreateRequest {
    pub target: TmuxTarget,
    pub name: String,
    pub working_directory: Option<String>,
}

/// The tmux management use case; the same SessionService is responsible for the lifecycle of all attached terminals.
#[derive(Clone)]
pub struct TmuxService {
    commands: Arc<dyn OperationsCommandExecutor>,
    sessions: Arc<dyn SessionService>,
    connections: Arc<dyn RemoteConnectionService>,
    profiles: Arc<dyn ProfileRepository>,
    local_hosts: Option<HostManagementService>,
}

/// It represents the transport factory used during a single SSH attach process. The SessionService instance first acquires ownership of the resources involved, and then uses this factory for further processing.
struct TmuxSshSessionFactory {
    connections: Arc<dyn RemoteConnectionService>,
    host_id: kerminal_domain::identity::HostId,
    program: String,
    arguments: Vec<String>,
}

/// Even after the SSH terminal attempt to create the lease failed, SessionManager will still try to close this independent lease once more.
struct TmuxLeaseCleanupOwner {
    lease: RemoteConnectionLease,
}

#[async_trait]
impl SessionOpenCleanupOwner for TmuxLeaseCleanupOwner {
    /// Only the peer held by this attach operation will be closed. After the timeout, the lease will be retained for the SessionManager to clean up again.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.lease
            .close_until(deadline, "tmux session transport open failed")
            .await
    }
}

#[async_trait]
impl SessionTransportFactory for TmuxSshSessionFactory {
    /// Only establishes an SSH lease for this attachment; if it fails, the owner is reserved for retry by SessionManager during the timeout period.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        size: TerminalSize,
        cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let SessionTarget::Ssh(target) = target else {
            return Err(AppError::invalid("tmux SSH transport 收到非 SSH 会话目标").into());
        };
        if target.host_id != self.host_id || target.command.is_some() {
            return Err(AppError::invalid("tmux SSH transport 目标与创建请求不一致").into());
        }
        let lease = self
            .connections
            .connect(
                self.host_id.clone(),
                ConnectionIntent::Terminal,
                cancel.clone(),
            )
            .await?;
        if cancel.is_cancelled() {
            return Err(
                close_failed_tmux_lease(lease, AppError::cancelled("tmux 终端创建已取消")).await,
            );
        }
        let mut transport = match lease
            .open_terminal(
                TerminalOpenRequest {
                    term: "xterm-256color".to_owned(),
                    size,
                    environment: BTreeMap::new(),
                    command: None,
                    program: Some(self.program.clone()),
                    args: self.arguments.clone(),
                    working_directory: target
                        .working_directory
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                },
                cancel,
            )
            .await
        {
            Ok(transport) => transport,
            Err(error) => return Err(close_failed_tmux_lease(lease, error).await),
        };
        let channel = Arc::clone(&transport.control);
        transport.control = Arc::new(LeasedSessionTransportControl::new(
            channel,
            lease,
            "tmux session transport closed",
        ));
        Ok(transport)
    }
}

/// Attempt to terminate the failed lease within the initial budget limit. In case of failure, the unique owner will be returned to the SessionManager.
///
/// @author kongweiguang
async fn close_failed_tmux_lease(
    lease: RemoteConnectionLease,
    error: AppError,
) -> SessionTransportOpenError {
    match lease
        .close_until(
            tokio::time::Instant::now() + Duration::from_secs(5),
            "tmux session transport open failed",
        )
        .await
    {
        Ok(()) => SessionTransportOpenError::new(error),
        Err(cleanup) => SessionTransportOpenError::with_cleanup(
            error.with_source(cleanup),
            Arc::new(TmuxLeaseCleanupOwner { lease }),
        ),
    }
}

impl TmuxService {
    /// Inject the common use case port, allowing the test environment to independently assemble local host services.
    ///
    /// @author kongweiguang
    pub fn new(
        commands: Arc<dyn OperationsCommandExecutor>,
        sessions: Arc<dyn SessionService>,
        connections: Arc<dyn RemoteConnectionService>,
        profiles: Arc<dyn ProfileRepository>,
    ) -> Self {
        Self {
            commands,
            sessions,
            connections,
            profiles,
            local_hosts: None,
        }
    }

    /// The explicit local host must be within the same host directory and must not fall back to a template with the same name.
    ///
    /// @author kongweiguang
    pub fn with_local_host_service(mut self, local_hosts: HostManagementService) -> Self {
        self.local_hosts = Some(local_hosts);
        self
    }

    /// The C locale detection version is set as fixed. If the command fails, it will be returned as “unavailable”. Other connection errors will still be reported.
    pub async fn probe(
        &self,
        target: TmuxTarget,
        cancel: CancellationToken,
    ) -> AppResult<TmuxCapability> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        let output = self.execute(&target, vec!["-V".to_owned()], cancel).await?;
        Ok(capability_from_output(&output, &target))
    }

    /// List the sessions under the specified host/socket. For hosts without a server, an empty collection is returned, as per tmux semantics.
    pub async fn list_sessions(
        &self,
        target: TmuxTarget,
        cancel: CancellationToken,
    ) -> AppResult<Vec<TmuxSession>> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        let format = session_format();
        let output = self
            .execute(
                &target,
                vec!["list-sessions".to_owned(), "-F".to_owned(), format],
                cancel,
            )
            .await?;
        if output.exit_code != Some(0) {
            if no_server_running(&output.stderr) {
                return Ok(Vec::new());
            }
            return Err(AppError::remote_exit(output.exit_code));
        }
        if output.truncated {
            return Err(AppError::infrastructure("tmux session 列表超过读取上限"));
        }
        output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .map(|line| parse_session(line, &target))
            .collect()
    }

    /// After creation, read-back the list of sessions with the same target to confirm that the session is still alive. If the read-back fails, a retry receipt will be retained, and no reattempts will be made.
    ///
    /// @author kongweiguang
    pub async fn create_session(
        &self,
        request: TmuxCreateRequest,
        cancel: CancellationToken,
    ) -> AppResult<TmuxMutationReceipt> {
        request
            .target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_name(&request.name)?;
        if request
            .working_directory
            .as_deref()
            .is_some_and(|path| path.is_empty() || path.chars().any(char::is_control))
        {
            return Err(AppError::invalid("tmux 工作目录无效"));
        }
        let mut arguments = vec![
            "new-session".to_owned(),
            "-d".to_owned(),
            "-P".to_owned(),
            "-F".to_owned(),
            session_format(),
            "-s".to_owned(),
            request.name.clone(),
        ];
        if let Some(path) = request.working_directory {
            arguments.extend(["-c".to_owned(), path]);
        }
        let output = self
            .execute(&request.target, arguments, cancel.clone())
            .await?;
        ensure_success(&output)?;
        if output.truncated {
            return Err(AppError::infrastructure("tmux 创建输出超过读取上限"));
        }
        let created = output
            .stdout
            .split(|byte| *byte == b'\n')
            .find(|line| !line.iter().all(u8::is_ascii_whitespace))
            .ok_or_else(|| AppError::infrastructure("tmux 未返回新 session 摘要"))?;
        let created = parse_session(created, &request.target)?;
        let refreshed = self.list_sessions(request.target, cancel).await;
        receipt_after_create_refresh(created, refreshed)
    }

    /// After the renaming is successful, the target summary will be refreshed. If there are any failures, the confirmed mutations will remain unchanged, and users will need to refresh the summary manually.
    pub async fn rename_session(
        &self,
        target: TmuxTarget,
        session_id: String,
        new_name: String,
        cancel: CancellationToken,
    ) -> AppResult<TmuxMutationReceipt> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&session_id)?;
        validate_session_name(&new_name)?;
        let output = self
            .execute(
                &target,
                vec![
                    "rename-session".to_owned(),
                    "-t".to_owned(),
                    session_id.clone(),
                    new_name.clone(),
                ],
                cancel.clone(),
            )
            .await?;
        ensure_success(&output)?;
        let fallback = TmuxSession {
            id: session_id.clone(),
            name: new_name,
            attached: false,
            clients: 0,
            windows: 0,
            current_path: None,
            created_at: None,
            activity_at: None,
            target_ref: target_reference(&target),
        };
        let refreshed = self.list_sessions(target, cancel).await;
        match refreshed {
            Ok(sessions) => Ok(TmuxMutationReceipt {
                session: sessions
                    .into_iter()
                    .find(|session| session.id == session_id)
                    .unwrap_or(fallback),
                refresh_required: false,
            }),
            Err(_) => Ok(TmuxMutationReceipt {
                session: fallback,
                refresh_required: true,
            }),
        }
    }

    /// Only true values indicate successful mappings, while false values indicate missing mappings. Other remote failures are still reflected as visible errors.
    pub async fn kill_session(
        &self,
        target: TmuxTarget,
        session_id: String,
        cancel: CancellationToken,
    ) -> AppResult<bool> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&session_id)?;
        let output = self
            .execute(
                &target,
                vec!["kill-session".to_owned(), "-t".to_owned(), session_id],
                cancel,
            )
            .await?;
        classify_kill_result(&output)
    }

    /// Detaching the client from the specified tmux session will not kill the server or other clients.
    pub async fn detach_session(
        &self,
        target: TmuxTarget,
        session_id: String,
        cancel: CancellationToken,
    ) -> AppResult<()> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&session_id)?;
        let output = self
            .execute(
                &target,
                vec!["detach-client".to_owned(), "-s".to_owned(), session_id],
                cancel,
            )
            .await?;
        ensure_success(&output)
    }

    /// Return the snapshot of the specified session; the window field is parsed in a fixed format, and no tmux format input is exposed.
    pub async fn list_windows(
        &self,
        target: TmuxTarget,
        session_id: String,
        cancel: CancellationToken,
    ) -> AppResult<Vec<TmuxWindow>> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&session_id)?;
        let output = self
            .execute(
                &target,
                vec![
                    "list-windows".to_owned(),
                    "-t".to_owned(),
                    session_id,
                    "-F".to_owned(),
                    window_format(),
                ],
                cancel,
            )
            .await?;
        if output.exit_code != Some(0) {
            return Err(AppError::remote_exit(output.exit_code));
        }
        if output.truncated {
            return Err(AppError::infrastructure("tmux window 列表超过读取上限"));
        }
        output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .map(|line| parse_window(line, &target))
            .collect()
    }

    /// Return the pane snapshot within the specified session/window/pane range. The target string is still treated as a single argv.
    pub async fn list_panes(
        &self,
        target: TmuxTarget,
        target_id: String,
        cancel: CancellationToken,
    ) -> AppResult<Vec<TmuxPane>> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&target_id)?;
        let output = self
            .execute(
                &target,
                vec![
                    "list-panes".to_owned(),
                    "-t".to_owned(),
                    target_id,
                    "-F".to_owned(),
                    pane_format(),
                ],
                cancel,
            )
            .await?;
        if output.exit_code != Some(0) {
            return Err(AppError::remote_exit(output.exit_code));
        }
        if output.truncated {
            return Err(AppError::infrastructure("tmux pane 列表超过读取上限"));
        }
        output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .map(|line| parse_pane(line, &target))
            .collect()
    }

    /// The capture pane has a limited history; escape output is not enabled. The result is a plain-text snapshot that can be processed according to the contract requirements.
    pub async fn capture_pane(
        &self,
        target: TmuxTarget,
        pane_id: String,
        lines: u32,
        cancel: CancellationToken,
    ) -> AppResult<TmuxPaneCapture> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&pane_id)?;
        if !(1..=1000).contains(&lines) {
            return Err(AppError::invalid("tmux pane 行数必须在 1 到 1000 之间"));
        }
        let output = self
            .execute_with_limit(
                &target,
                vec![
                    "capture-pane".to_owned(),
                    "-p".to_owned(),
                    "-J".to_owned(),
                    "-S".to_owned(),
                    format!("-{lines}"),
                    "-t".to_owned(),
                    pane_id.clone(),
                ],
                CAPTURE_OUTPUT_LIMIT,
                cancel,
            )
            .await?;
        ensure_success(&output)?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let captured_lines = text.lines().count().min(u32::MAX as usize) as u32;
        Ok(TmuxPaneCapture {
            pane_id,
            text,
            captured_lines,
            truncated: output.truncated,
        })
    }

    /// When generating attachments, the directory of the target local host is used instead of creating a UI panel or session.
    ///
    /// @author kongweiguang
    pub async fn attach_plan(
        &self,
        target: TmuxTarget,
        session_id: String,
        session_name: Option<String>,
        working_directory: Option<String>,
        cancel: CancellationToken,
    ) -> AppResult<TmuxAttachPlan> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&session_id)?;
        let name = session_name
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| session_id.clone());
        validate_session_name(&name)?;
        if working_directory
            .as_deref()
            .is_some_and(|path| path.is_empty() || path.chars().any(char::is_control))
        {
            return Err(AppError::invalid("tmux 工作目录无效"));
        }
        let context = self.resolve_local_context(&target, &cancel).await?;
        let resolved_directory = context
            .and_then(|context| context.working_directory)
            .map(|path| {
                path.into_os_string()
                    .into_string()
                    .map_err(|_| AppError::invalid("tmux 工作目录无法转换为文本"))
            })
            .transpose()?;
        let working_directory = working_directory.or(resolved_directory);
        let (program, mut arguments) = target_program_and_scope(&target);
        arguments.extend([
            "attach-session".to_owned(),
            "-t".to_owned(),
            session_id.clone(),
        ]);
        Ok(TmuxAttachPlan {
            target,
            session_id,
            session_name: name,
            program,
            arguments,
            working_directory,
        })
    }

    /// For local attach, it uses the directory and environment of the host explicitly. The SSH target does not borrow from the local configuration.
    ///
    /// @author kongweiguang
    pub async fn attach_session(
        &self,
        target: TmuxTarget,
        session_id: String,
        owner: SessionOwner,
        size: TerminalSize,
        cancel: CancellationToken,
    ) -> AppResult<SessionInfo> {
        target
            .validate()
            .map_err(|_| AppError::invalid("tmux 目标无效"))?;
        validate_session_reference(&session_id)?;
        let context = self.resolve_local_context(&target, &cancel).await?;
        let (program, mut arguments) = target_program_and_scope(&target);
        arguments.extend(["attach-session".to_owned(), "-t".to_owned(), session_id]);
        if let Some(host_id) = target.host_id.as_ref() {
            let factory: Arc<dyn SessionTransportFactory> = Arc::new(TmuxSshSessionFactory {
                connections: self.connections.clone(),
                host_id: host_id.clone(),
                program,
                arguments,
            });
            self.sessions
                .create_with_transport_factory(
                    CreateSessionRequest {
                        target: SessionTarget::Ssh(SshSessionTarget {
                            host_id: host_id.clone(),
                            command: None,
                            working_directory: None,
                        }),
                        owner,
                        size,
                        initial_palette: None,
                    },
                    factory,
                    cancel,
                )
                .await
        } else {
            self.sessions
                .create_cancellable(
                    CreateSessionRequest {
                        target: SessionTarget::Local(LocalSessionTarget {
                            program: program.into(),
                            args: arguments.into_iter().map(Into::into).collect(),
                            working_directory: context
                                .as_ref()
                                .and_then(|context| context.working_directory.clone()),
                            environment: context
                                .map(|context| context.environment)
                                .unwrap_or_default(),
                        }),
                        owner,
                        size,
                        initial_palette: None,
                    },
                    cancel,
                )
                .await
        }
    }

    /// Explicit local hosts are resolved by host ID. If not specified, only the unique default template is used. Both cancel and missing cases will retain errors.
    ///
    /// @author kongweiguang
    async fn resolve_local_context(
        &self,
        target: &TmuxTarget,
        cancel: &CancellationToken,
    ) -> AppResult<Option<LocalSessionTarget>> {
        if target.host_id.is_some() {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("tmux 本地目标读取已取消"));
        }
        if let Some(local_host_id) = target.profile_id.as_deref() {
            let host_id = kerminal_domain::identity::HostId::parse(local_host_id)
                .map_err(|_| AppError::invalid("tmux 本地主机标识无效"))?;
            let hosts = self
                .local_hosts
                .as_ref()
                .ok_or_else(|| AppError::unsupported("tmux 本地主机服务不可用"))?;
            return hosts
                .local_session_target(&host_id, cancel)
                .await?
                .map(Some)
                .ok_or_else(|| AppError::not_found("tmux 指定的本地主机不存在"));
        }
        let profiles = tokio::select! {
            _ = cancel.cancelled() => return Err(AppError::cancelled("tmux 本地目标读取已取消")),
            result = self.profiles.list_profiles() => result?,
        };
        let mut defaults = profiles.into_iter().filter(|profile| profile.is_default);
        match (defaults.next(), defaults.next()) {
            (Some(_), Some(_)) => Err(AppError::conflict("多个本地 Profile 被标记为默认")),
            (Some(profile), None) => Ok(Some(LocalSessionTarget {
                program: profile.shell.into(),
                args: profile.args.into_iter().map(Into::into).collect(),
                working_directory: profile.cwd.map(PathBuf::from),
                environment: profile
                    .env
                    .into_iter()
                    .map(|(key, value)| (key.into(), value.into()))
                    .collect(),
            })),
            (None, _) => Ok(None),
        }
    }

    /// This function allows for the execution of queries, while injecting a fixed locale setting to ensure that output parsing is not affected by the user’s system language preferences.
    async fn execute(
        &self,
        target: &TmuxTarget,
        arguments: Vec<String>,
        cancel: CancellationToken,
    ) -> AppResult<super::CommandExecutionResult> {
        self.execute_with_limit(target, arguments, OUTPUT_LIMIT, cancel)
            .await
    }

    /// Local queries and attachments use the shared target environment. SSH queries remain on the remote side, with fixed output languages used throughout.
    ///
    /// @author kongweiguang
    async fn execute_with_limit(
        &self,
        target: &TmuxTarget,
        arguments: Vec<String>,
        max_output_bytes: usize,
        cancel: CancellationToken,
    ) -> AppResult<super::CommandExecutionResult> {
        let (program, mut scoped) = target_program_and_scope(target);
        scoped.extend(arguments);
        let mut invocation = CommandInvocation::new(program, scoped);
        if let Some(context) = self.resolve_local_context(target, &cancel).await? {
            invocation.working_directory = context
                .working_directory
                .map(|path| {
                    path.into_os_string()
                        .into_string()
                        .map_err(|_| AppError::invalid("tmux 工作目录无法转换为文本"))
                })
                .transpose()?;
            for (key, value) in context.environment {
                let key = key
                    .into_string()
                    .map_err(|_| AppError::invalid("tmux 环境变量名无法转换为文本"))?;
                let value = value
                    .into_string()
                    .map_err(|_| AppError::invalid("tmux 环境变量值无法转换为文本"))?;
                invocation.environment.insert(key, value);
            }
        }
        invocation
            .environment
            .insert("LC_ALL".to_owned(), "C".to_owned());
        execute_with_deadline(
            self.commands.as_ref(),
            target
                .host_id
                .clone()
                .map_or(CommandExecutionTarget::Local, CommandExecutionTarget::Host),
            invocation,
            CommandExecutionLimits {
                timeout: COMMAND_TIMEOUT,
                max_output_bytes,
            },
            cancel,
        )
        .await
    }
}

/// Only report persistent creation after the read-back of the session identity is completed for the same target. This prevents short-lived shells from being considered as still active resources.
///
/// Even if the list operation fails, the original receipt is still returned, and a separate refresh is required. This is because the write command has been confirmed to be successful, and it cannot be replayed automatically. If the read-back result is empty, an error message indicating that the result was not found will be displayed.
///
/// @author kongweiguang
fn receipt_after_create_refresh(
    created: TmuxSession,
    refreshed: AppResult<Vec<TmuxSession>>,
) -> AppResult<TmuxMutationReceipt> {
    match refreshed {
        Ok(sessions) => {
            let session = sessions
                .into_iter()
                .find(|session| {
                    session.id == created.id && session.target_ref == created.target_ref
                })
                .ok_or_else(|| {
                    AppError::not_found("tmux 创建后的 session 已退出或无法在原目标中确认")
                })?;
            Ok(TmuxMutationReceipt {
                session,
                refresh_required: false,
            })
        }
        Err(_) => Ok(TmuxMutationReceipt {
            session: created,
            refresh_required: true,
        }),
    }
}

/// Construct a stable TMUX format string that does not contain commands specific to the target machine.
fn session_format() -> String {
    [
        "#{session_id}",
        "#{session_name}",
        "#{session_attached}",
        "#{session_windows}",
        "#{session_path}",
        "#{session_created}",
        "#{session_activity}",
    ]
    .join(&FIELD_SEPARATOR.to_string())
}

/// The detector only considers versions that are explicitly identified as valid. Any errors related to SSH/command execution ports will continue to be reported as errors at the point of invocation.
fn capability_from_output(
    output: &super::CommandExecutionResult,
    target: &TmuxTarget,
) -> TmuxCapability {
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.exit_code == Some(0) && version.starts_with("tmux ") {
        TmuxCapability {
            target_ref: target_reference(target),
            available: true,
            version: Some(version),
            reason: None,
        }
    } else {
        TmuxCapability {
            target_ref: target_reference(target),
            available: false,
            version: None,
            reason: Some("目标未安装或无法启动 tmux".to_owned()),
        }
    }
}

/// The tmux window metadata only includes the fields necessary for product presentation. Additionally, a fixed format is used for the unit separators, to avoid any potential misunderstandings due to line wrapping.
fn window_format() -> String {
    [
        "#{window_id}",
        "#{window_index}",
        "#{window_name}",
        "#{window_active}",
        "#{window_panes}",
        "#{window_width}",
        "#{window_height}",
        "#{window_layout}",
        "#{window_flags}",
        "#{pane_current_path}",
    ]
    .join(&FIELD_SEPARATOR.to_string())
}

/// The tmux pane snapshot retains the identification and size of the target/session/window/pane, preventing unnecessary searches for the target in the future.
fn pane_format() -> String {
    [
        "#{pane_id}",
        "#{session_id}",
        "#{window_id}",
        "#{pane_index}",
        "#{pane_title}",
        "#{pane_current_command}",
        "#{pane_current_path}",
        "#{pane_width}",
        "#{pane_height}",
        "#{pane_active}",
        "#{pane_dead}",
    ]
    .join(&FIELD_SEPARATOR.to_string())
}

/// By combining the tmux UTF-8 output mode with the socket scope, it’s possible to avoid issues where the C locale converts control characters into underscores.
///
/// `-u` represents the client-side output options. Keeping `LC_ALL=C` still allows for stable
/// parsing of diagnostic texts. The tmux metadata is continued to be output as UTF-8 bytes. This
/// flag is placed before `-L`/`-S`. All target values remain independent within the argv structure.
///
/// @author kongweiguang
fn target_program_and_scope(target: &TmuxTarget) -> (String, Vec<String>) {
    let mut arguments = vec!["-u".to_owned()];
    if let Some(socket_name) = &target.socket_name {
        arguments.extend(["-L".to_owned(), socket_name.clone()]);
    } else if let Some(socket_path) = &target.socket_path {
        arguments.extend(["-S".to_owned(), socket_path.clone()]);
    }
    (
        target
            .tmux_path
            .clone()
            .unwrap_or_else(|| "tmux".to_owned()),
        arguments,
    )
}

/// After verifying the data contained in the line of unit-separators, it is converted into a TMUX session for projection.
fn parse_session(line: &[u8], target: &TmuxTarget) -> AppResult<TmuxSession> {
    let text = std::str::from_utf8(line)
        .map_err(|_| AppError::infrastructure("tmux session 行不是有效 UTF-8"))?;
    let fields: Vec<_> = text.split(FIELD_SEPARATOR).collect();
    if fields.len() != 7 || fields[0].is_empty() || fields[1].is_empty() {
        return Err(AppError::infrastructure("tmux session 行字段不完整"));
    }
    let clients = fields[2]
        .parse::<u32>()
        .map_err(|_| AppError::infrastructure("tmux session 客户端数无效"))?;
    let windows = fields[3]
        .parse::<u32>()
        .map_err(|_| AppError::infrastructure("tmux session 窗口数无效"))?;
    let created_at = parse_optional_u64(fields[5])?;
    let activity_at = parse_optional_u64(fields[6])?;
    Ok(TmuxSession {
        id: fields[0].to_owned(),
        name: fields[1].to_owned(),
        attached: clients > 0,
        clients,
        windows,
        current_path: (!fields[4].is_empty()).then(|| fields[4].to_owned()),
        created_at,
        activity_at,
        target_ref: target_reference(target),
    })
}

/// After verifying the window rows, they are projected into the application DTO format; any format errors are reported as infrastructure errors.
fn parse_window(line: &[u8], target: &TmuxTarget) -> AppResult<TmuxWindow> {
    let text = std::str::from_utf8(line)
        .map_err(|_| AppError::infrastructure("tmux window 行不是有效 UTF-8"))?;
    let fields: Vec<_> = text.split(FIELD_SEPARATOR).collect();
    if fields.len() != 10 || fields[0].is_empty() || fields[2].is_empty() {
        return Err(AppError::infrastructure("tmux window 行字段不完整"));
    }
    Ok(TmuxWindow {
        id: fields[0].to_owned(),
        index: parse_tmux_u32(fields[1])?,
        name: fields[2].to_owned(),
        active: parse_tmux_bool(fields[3])?,
        pane_count: parse_tmux_u32(fields[4])?,
        width: parse_tmux_u32(fields[5])?,
        height: parse_tmux_u32(fields[6])?,
        layout: optional_tmux_text(fields[7]),
        flags: optional_tmux_text(fields[8]),
        current_path: optional_tmux_text(fields[9]),
        target_ref: target_reference(target),
    })
}

/// Map the pane row to a stable snapshot; if the parsing fails, no partial or speculative pane state will be returned.
fn parse_pane(line: &[u8], target: &TmuxTarget) -> AppResult<TmuxPane> {
    let text = std::str::from_utf8(line)
        .map_err(|_| AppError::infrastructure("tmux pane 行不是有效 UTF-8"))?;
    let fields: Vec<_> = text.split(FIELD_SEPARATOR).collect();
    if fields.len() != 11 || fields[0].is_empty() || fields[1].is_empty() || fields[2].is_empty() {
        return Err(AppError::infrastructure("tmux pane 行字段不完整"));
    }
    Ok(TmuxPane {
        id: fields[0].to_owned(),
        index: parse_tmux_u32(fields[3])?,
        session_id: fields[1].to_owned(),
        window_id: fields[2].to_owned(),
        title: fields[4].to_owned(),
        current_command: fields[5].to_owned(),
        current_path: optional_tmux_text(fields[6]),
        width: parse_tmux_u32(fields[7])?,
        height: parse_tmux_u32(fields[8])?,
        active: parse_tmux_bool(fields[9])?,
        dead: parse_tmux_bool(fields[10])?,
        target_ref: target_reference(target),
    })
}

/// Only the empty text fields in the tmux fixed format are mapped to missing values. All other fields remain unchanged, allowing them to be interpreted by the compatibility layer.
fn optional_tmux_text(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

/// In tmux’s fixed-format boolean items, only values of 0/1 are allowed. Unknown outputs must be explicitly marked as “false”.
fn parse_tmux_bool(value: &str) -> AppResult<bool> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(AppError::infrastructure("tmux 布尔字段无效")),
    }
}

/// The dimensions and counts of items in tmux are all represented as unsigned decimal numbers. Localization strings or negative values are not allowed.
fn parse_tmux_u32(value: &str) -> AppResult<u32> {
    value
        .parse()
        .map_err(|_| AppError::infrastructure("tmux 数字字段无效"))
}

/// Map the null value marker of tmux to None. All other non-numeric fields will be treated as corrupted and resulting in a failure.
fn parse_optional_u64(value: &str) -> AppResult<Option<u64>> {
    if value.is_empty() || value == "0" {
        return Ok(None);
    }
    value
        .parse::<u64>()
        .map(Some)
        .map_err(|_| AppError::infrastructure("tmux 时间字段无效"))
}

/// Use a base identifier that is compatible with older wires, along with an explicit socket scope, to avoid having the same target appear under two different identities.
fn target_reference(target: &TmuxTarget) -> String {
    let base = if let Some(host_id) = target.host_id.as_ref() {
        format!("ssh:{}", host_id.as_str())
    } else {
        target.profile_id.as_deref().map_or_else(
            || "local".to_owned(),
            |profile_id| format!("local:{profile_id}"),
        )
    };
    if let Some(socket_name) = target.socket_name.as_deref() {
        format!("{base}|L:{socket_name}")
    } else if let Some(socket_path) = target.socket_path.as_deref() {
        format!("{base}|S:{socket_path}")
    } else {
        base
    }
}

/// Limit the number of session names and avoid using special characters. This helps reduce confusion between different formats of tmux output and input methods.
fn validate_session_name(value: &str) -> AppResult<()> {
    if value.trim().is_empty() || value.chars().count() > 80 || value.chars().any(char::is_control)
    {
        Err(AppError::invalid("tmux session 名称无效"))
    } else {
        Ok(())
    }
}

/// The session ID/name is passed as a single argument, but characters that indicate control operations and empty values are still rejected.
fn validate_session_reference(value: &str) -> AppResult<()> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        Err(AppError::invalid("tmux session 标识无效"))
    } else {
        Ok(())
    }
}

/// Only after a non-zero exit code, and when the C locale diagnosis indicates that the server/socket does not exist, will an empty list be returned as the mapping. Other errors, such as those related to permissions, will still cause errors to be reported.
///
/// @author kongweiguang
fn no_server_running(stderr: &[u8]) -> bool {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let message = message.trim();
    message.contains("no server running")
        || message.contains("no sessions")
        || (message.starts_with("error connecting to ")
            && message.ends_with("(no such file or directory)"))
        || (message.contains("failed to connect to server")
            && (message.contains("connection refused")
                || message.contains("no such file or directory")
                || message.contains("not found")))
}

/// Identify the stable failure text of sessions that no longer exist, and maintain the idempotence of deletion in the kill use case.
fn missing_session(stderr: &[u8]) -> bool {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    [
        "can't find session",
        "session not found",
        "no current session",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

/// The kill result is considered valid only if the exit code indicates success, or if the stderr output clearly indicates that the target no longer exists.
fn classify_kill_result(output: &super::CommandExecutionResult) -> AppResult<bool> {
    if output.exit_code == Some(0) {
        return Ok(true);
    }
    if !output.truncated && (missing_session(&output.stderr) || no_server_running(&output.stderr)) {
        return Ok(false);
    }
    Err(AppError::remote_exit(output.exit_code))
}

/// A non-zero exit code indicates a failure in the tmux process. It’s not possible to mask such failures as successful changes.
fn ensure_success(output: &super::CommandExecutionResult) -> AppResult<()> {
    if output.exit_code == Some(0) {
        Ok(())
    } else {
        Err(AppError::remote_exit(output.exit_code))
    }
}

#[cfg(test)]
#[path = "../../tests/support/tmux.rs"]
mod tests;
