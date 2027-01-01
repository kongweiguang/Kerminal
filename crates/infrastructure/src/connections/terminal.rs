//! Adaptation of the SSH PTY channel to the unique SessionService transport.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        ConnectionIntent, ExecRequest, RemoteConnectionLease, RemoteConnectionService,
        RemoteShellDialect, RemoteShellKind, TerminalOpenRequest,
    },
    sessions::{
        SessionOpenCleanupOwner, SessionTransport, SessionTransportControl,
        SessionTransportFactory, SessionTransportOpenError,
    },
};
use kerminal_domain::sessions::{
    SessionExitStatus, SessionTarget, SshInitialCommand, SshSessionTarget, TerminalSize,
};
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf, client::Msg};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex, mpsc, watch},
};
use tokio_util::sync::CancellationToken;

use super::{
    exec::{encode_exec_command, encode_terminal_shell_command},
    ssh::{AgentGrant, RusshPeer, russh_error},
};

const MAX_SETUP_OUTPUT_BYTES: usize = 1024 * 1024;

/// Provides a PTY transport for SessionService to use in sharing SSH connections.
pub struct SshSessionTransportFactory {
    connections: Arc<dyn RemoteConnectionService>,
    hosts: Option<kerminal_application::connections::management::HostManagementService>,
}

impl SshSessionTransportFactory {
    /// Connect to the unified connection port to avoid having to create a separate SSH stack or session registry for the terminal factory.
    ///
    /// @author kongweiguang
    pub fn new(connections: Arc<dyn RemoteConnectionService>) -> Self {
        Self {
            connections,
            hosts: None,
        }
    }

    /// During the initial startup, the system will read the default settings of the host. Explicitly restoring the directory configuration is still preferred. The UI settings are not copied to the target terminal.
    ///
    /// @author kongweiguang
    pub fn with_host_management(
        mut self,
        hosts: kerminal_application::connections::management::HostManagementService,
    ) -> Self {
        self.hosts = Some(hosts);
        self
    }
}

#[async_trait]
impl SessionTransportFactory for SshSessionTransportFactory {
    /// Only handles SSH session targets. Connections to services are rejected as “SFTP-only” hosts before credentials are read from the database, or before networking occurs.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        size: TerminalSize,
        cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let SessionTarget::Ssh(target) = target else {
            return Err(AppError::unsupported("SSH transport 不支持此会话目标").into());
        };
        let options = if let Some(hosts) = &self.hosts {
            // External temporary targets do not have a default host for persistence; the actual target is still verified by Connect as is, and will never be rerouted to another host.
            hosts
                .load_host(&target.host_id)
                .await?
                .map(|host| host.terminal_options)
                .unwrap_or_default()
        } else {
            Default::default()
        };
        open_ssh_target(&self.connections, target, size, cancel, options).await
    }
}

/// Create this exclusive SSH lease, and bind it to the cleanup process for the PTY channel.
///
/// @author kongweiguang
async fn open_ssh_target(
    connections: &Arc<dyn RemoteConnectionService>,
    target: &SshSessionTarget,
    size: TerminalSize,
    cancel: CancellationToken,
    options: kerminal_application::connections::management::HostTerminalOptions,
) -> Result<SessionTransport, SessionTransportOpenError> {
    let lease = connections
        .connect(
            target.host_id.clone(),
            ConnectionIntent::Terminal,
            cancel.clone(),
        )
        .await?;
    let transport_result = lease
        .open_terminal(ssh_terminal_open_request(target, size, options), cancel)
        .await;
    let transport = match transport_result {
        Ok(transport) => transport,
        Err(error) => return Err(close_failed_ssh_lease(lease, error).await),
    };
    Ok(attach_owned_ssh_lease(
        transport,
        lease,
        "SSH terminal session closed",
    ))
}

/// The regular SSH and remote containers share the exclusive lease controller. When it is closed, both the channel and the connection wait for the same absolute duration.
pub(crate) fn attach_owned_ssh_lease(
    mut transport: SessionTransport,
    lease: RemoteConnectionLease,
    close_reason: &'static str,
) -> SessionTransport {
    let channel_control = Arc::clone(&transport.control);
    transport.control = Arc::new(OwnedSshTerminalControl {
        channel: channel_control,
        lease,
        close_reason,
    });
    transport
}

/// The current terminal is already occupied by the SSH connection. It’s recommended to terminate both the channel and the parent connection simultaneously, afinishing to prevent delays due to remote parties waiting for both sides to exit the connection.
struct OwnedSshTerminalControl {
    channel: Arc<dyn SessionTransportControl>,
    lease: RemoteConnectionLease,
    close_reason: &'static str,
}

#[async_trait]
impl SessionTransportControl for OwnedSshTerminalControl {
    /// The size only applies to the current terminal channel and does not affect other aspects of the exclusive connection.
    ///
    /// @author kongweiguang
    async fn resize(&self, size: TerminalSize) -> AppResult<()> {
        self.channel.resize(size).await
    }

    /// If both owners reclaim the same resources within the same deadline, only after both parties confirm it will a new connection be allowed to be established.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        let (channel, lease) = tokio::join!(
            biased;
            self.channel.close_until(deadline),
            self.lease.close_until(deadline, self.close_reason)
        );
        match (channel, lease) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(error), Err(lease_error)) => Err(error.with_source(lease_error)),
        }
    }

    /// The exit result is still provided by the channel. The reclaiming of leases does not falsify the remote process’ exit code.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        self.channel.wait_exit().await
    }
}

/// The explicit start/recovery of the directory takes precedence over the host’s default settings. A centralized pure projection mechanism is used to prevent reconnections, and two sets of interpretation rules are applied during initial operations.
///
/// @author kongweiguang
fn ssh_terminal_open_request(
    target: &SshSessionTarget,
    size: TerminalSize,
    options: kerminal_application::connections::management::HostTerminalOptions,
) -> TerminalOpenRequest {
    let (command, program, args) = match target.command.as_ref() {
        None => (None, None, Vec::new()),
        Some(SshInitialCommand::Shell(command)) => (Some(command.clone()), None, Vec::new()),
        Some(SshInitialCommand::Process { program, args }) => {
            (None, Some(program.clone()), args.clone())
        }
    };
    TerminalOpenRequest {
        term: options.term.unwrap_or_else(|| "xterm-256color".to_owned()),
        size,
        environment: Default::default(),
        command,
        program,
        args,
        working_directory: target
            .working_directory
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .or(options.initial_working_directory),
    }
}

/// When the PTY channel creation fails or is canceled, the exclusive lease will be released before returning an error message, and the original error category will remain intact.
///
/// @author kongweiguang
async fn close_failed_ssh_lease(
    lease: RemoteConnectionLease,
    error: AppError,
) -> SessionTransportOpenError {
    match lease
        .close_until(
            tokio::time::Instant::now() + Duration::from_secs(5),
            "SSH terminal setup failed",
        )
        .await
    {
        Ok(()) => SessionTransportOpenError::new(error),
        Err(cleanup_error) => SessionTransportOpenError::with_cleanup(
            error.with_source(cleanup_error),
            Arc::new(SshLeaseCleanupOwner { lease }),
        ),
    }
}

/// Retain any exclusive SSH leases that have not been successfully closed. This allows SessionManager to proceed with the cleanup process after original attempts fail.
///
/// @author kongweiguang
struct SshLeaseCleanupOwner {
    lease: RemoteConnectionLease,
}

#[async_trait]
impl SessionOpenCleanupOwner for SshLeaseCleanupOwner {
    /// Only the attempt to release this SSH lease will be repeated. There will be no combined PTY exit status, and it will not affect any other panels.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.lease
            .close_until(deadline, "SSH terminal setup cleanup")
            .await
    }
}

/// The PTY is handed over along with the permissions related to the parent connection and its forwarding capabilities. This ensures that the responsibility for handling any potential losses or issues associated with independent channels is clearly defined.
pub(super) struct SshTerminalOwner {
    pub peer: Arc<RusshPeer>,
    pub agent_grant: Option<Arc<AgentGrant>>,
}

/// Send the bytes of a SSH PTY session and exit messages to the terminal session via a bounded queue.
///
/// The default interactive shell is launched via the exec channel. This ensures that the startup
/// script and current working directory do not interact with the PTY stdin, which may still be in
/// canonical mode. The status of the integration process is only made available after the server
/// confirms the exec request. Both the channel reader and writer adapters share the same
/// termination proof, thereby avoiding the need for special handling related to SSH protocols
/// within the session manager.
///
/// @author kongweiguang
pub(super) async fn make_ssh_terminal_transport(
    mut channel: russh::Channel<Msg>,
    request: TerminalOpenRequest,
    dialect: RemoteShellDialect,
    shell_kind: RemoteShellKind,
    request_timeout: Duration,
    owner: SshTerminalOwner,
    cancel: CancellationToken,
) -> AppResult<SessionTransport> {
    let mut initial_messages = VecDeque::new();
    let mut shell_integration_enabled = false;
    let mut shell_editing_nonce = None;
    let setup = async {
        validate_terminal_command(&request)?;
        send_channel_request(
            channel.request_pty(
                true,
                &request.term,
                u32::from(request.size.columns()),
                u32::from(request.size.rows()),
                u32::from(request.size.pixel_width()),
                u32::from(request.size.pixel_height()),
                &[],
            ),
            request_timeout,
            "SSH PTY 请求发送失败",
        )
        .await?;
        await_channel_request_reply(
            &mut channel,
            &mut initial_messages,
            "远端拒绝 SSH PTY 请求",
            &cancel,
            request_timeout,
        )
        .await?;

        if let Some(program) = &request.program {
            let encoded = encode_exec_command(
                &ExecRequest {
                    program: program.clone(),
                    args: request.args.clone(),
                    environment: request.environment.clone(),
                    working_directory: request.working_directory.clone(),
                },
                dialect,
            )
            .map_err(exec_encoding_error)?;
            send_channel_request(
                channel.exec(true, encoded.into_bytes()),
                request_timeout,
                "SSH 终端程序请求发送失败",
            )
            .await?;
            await_channel_request_reply(
                &mut channel,
                &mut initial_messages,
                "远端拒绝 SSH exec 请求",
                &cancel,
                request_timeout,
            )
            .await?;
        } else if request.command.is_some() {
            let command = encode_terminal_shell_command(
                request.command.as_deref(),
                request.working_directory.as_deref(),
                dialect,
            )
            .map_err(exec_encoding_error)?
            .ok_or_else(|| AppError::invalid("SSH terminal command was not encoded"))?;
            for (name, value) in &request.environment {
                send_channel_request(
                    channel.set_env(false, name, value),
                    request_timeout,
                    "SSH 终端环境变量请求发送失败",
                )
                .await?;
            }
            send_channel_request(
                channel.exec(true, command.into_bytes()),
                request_timeout,
                "SSH 终端命令请求发送失败",
            )
            .await?;
            await_channel_request_reply(
                &mut channel,
                &mut initial_messages,
                "远端拒绝 SSH exec 请求",
                &cancel,
                request_timeout,
            )
            .await?;
        } else {
            let startup = crate::shell_integration::remote_interactive_startup(
                shell_kind,
                dialect,
                request.working_directory.as_deref(),
            )?;
            for (name, value) in &request.environment {
                send_channel_request(
                    channel.set_env(false, name, value),
                    request_timeout,
                    "SSH 终端环境变量请求发送失败",
                )
                .await?;
            }
            if let Some(startup) = startup {
                let startup_integration_enabled = startup.shell_integration_enabled;
                let startup_editing_nonce = startup.editing_nonce;
                send_channel_request(
                    channel.exec(true, startup.exec_command.into_bytes()),
                    request_timeout,
                    "SSH interactive shell exec request send failed",
                )
                .await?;
                await_channel_request_reply(
                    &mut channel,
                    &mut initial_messages,
                    "远端拒绝 SSH interactive shell exec request",
                    &cancel,
                    request_timeout,
                )
                .await?;
                shell_integration_enabled = startup_integration_enabled;
                shell_editing_nonce = startup_editing_nonce;
            } else {
                send_channel_request(
                    channel.request_shell(true),
                    request_timeout,
                    "SSH shell 请求发送失败",
                )
                .await?;
                await_channel_request_reply(
                    &mut channel,
                    &mut initial_messages,
                    "远端拒绝 SSH shell 请求",
                    &cancel,
                    request_timeout,
                )
                .await?;
            }
        }
        Ok::<_, AppError>(())
    };
    let setup_result = tokio::select! {
        _ = cancel.cancelled() => Err(AppError::cancelled("SSH 终端通道已取消")),
        result = setup => result,
    };
    if let Err(error) = setup_result {
        if let Some(grant) = &owner.agent_grant {
            grant.revoke();
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), channel.close()).await;
        return Err(error);
    }
    let (reader, writer) = channel.split();
    let write_half = Arc::new(writer);
    let remote_channel_end_confirmed = Arc::new(AtomicBool::new(false));
    let channel_writer = SshChannelWriter {
        inner: write_half.make_writer(),
        remote_channel_end_confirmed: Arc::clone(&remote_channel_end_confirmed),
    };
    let (output_tx, output_rx) = mpsc::channel(32);
    let (exit_tx, exit_rx) = watch::channel(None);
    let pump_cancel = CancellationToken::new();
    let local_close_requested = Arc::new(AtomicBool::new(false));
    let close_sent = Arc::new(Mutex::new(false));
    let reader_task = spawn_ssh_terminal_reader(
        reader,
        SshTerminalReaderContext {
            output: output_tx,
            exit: exit_tx,
            writer: Arc::clone(&write_half),
            close_sent: Arc::clone(&close_sent),
            cancel: pump_cancel,
            local_close_requested: Arc::clone(&local_close_requested),
            remote_channel_end_confirmed: Arc::clone(&remote_channel_end_confirmed),
            agent_grant: AgentReaderGrantGuard(owner.agent_grant.clone()),
            initial_messages,
        },
    );

    let reader = SshChannelReader {
        receiver: output_rx,
        current: Vec::new(),
        offset: 0,
    };
    let control = SshSessionTransportControl {
        write_half,
        exit_receiver: Mutex::new(exit_rx),
        reader_task: Mutex::new(Some(reader_task)),
        close_lock: Mutex::new(()),
        close_sent,
        local_close_requested,
        remote_channel_end_confirmed,
        agent_grant: owner.agent_grant,
        _peer: owner.peer,
    };
    Ok(SessionTransport::new(reader, channel_writer, control)
        .with_shell_dialect(dialect)
        .with_shell_integration_enabled(shell_integration_enabled)
        .with_shell_editing_nonce(shell_editing_nonce))
}

/// Successfully shut down the ended exact SSH channel as an idempotent operation, while retaining the actual errors from normal writes.
///
/// @author kongweiguang
struct SshChannelWriter<W> {
    inner: W,
    remote_channel_end_confirmed: Arc<AtomicBool>,
}

impl<W> AsyncWrite for SshChannelWriter<W>
where
    W: AsyncWrite + Unpin,
{
    /// The written data is still fully transferred to russh. Channel end protection only affects the shutdown process; it does not attempt to disguise the fact that the data can be written to or replayed.
    ///
    /// @author kongweiguang
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buffer)
    }

    /// “Flush” preserves the semantics of the underlying channels. Only during write operations can the exact channel end be proven to be valid through short-circuiting.
    ///
    /// @author kongweiguang
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    /// It has been confirmed that no more EOF signals will be sent to the dead channel after the other party has completed their operations. In the absence of any proof, failure to send the EOF signal will still be reported to russh.
    ///
    /// @author kongweiguang
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.remote_channel_end_confirmed.load(Ordering::Acquire) {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// A upper limit has also been set for the writes related to the Russh channel requests, afin to prevent the shared SSH sending queue from becoming overwhelmed during the creation process.
async fn send_channel_request(
    request: impl std::future::Future<Output = Result<(), russh::Error>>,
    timeout: Duration,
    context: &'static str,
) -> AppResult<()> {
    match tokio::time::timeout(timeout, request).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(russh_error(context, error)),
        Err(_) => Err(AppError::timeout("SSH channel request send")),
    }
}

/// Wait for the actual confirmation of the SSH channel request. Save any outputs that arrive before the confirmation is received, to maintain the byte order.
async fn await_channel_request_reply(
    channel: &mut russh::Channel<Msg>,
    buffered: &mut VecDeque<ChannelMsg>,
    rejection_context: &'static str,
    cancel: &CancellationToken,
    timeout: Duration,
) -> AppResult<()> {
    let mut buffered_bytes = 0usize;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(AppError::timeout("SSH PTY request confirmation"));
        }
        let message = tokio::select! {
            _ = cancel.cancelled() => return Err(AppError::cancelled("SSH 终端请求已取消")),
            result = tokio::time::timeout(remaining, channel.wait()) => match result {
                Ok(message) => message,
                Err(_) => return Err(AppError::timeout("SSH PTY request confirmation")),
            },
        };
        match message {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => return Err(AppError::unsupported(rejection_context)),
            Some(
                message @ (ChannelMsg::Data { .. }
                | ChannelMsg::ExtendedData { .. }
                | ChannelMsg::ExitStatus { .. }
                | ChannelMsg::ExitSignal { .. }
                | ChannelMsg::Eof
                | ChannelMsg::Close),
            ) => {
                let message_size = match &message {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => data.len(),
                    _ => 0,
                };
                buffered_bytes = buffered_bytes.saturating_add(message_size);
                if buffered_bytes > MAX_SETUP_OUTPUT_BYTES {
                    return Err(AppError::infrastructure(
                        "SSH PTY output exceeded the setup buffer limit",
                    ));
                }
                buffered.push_back(message);
            }
            Some(_) => {}
            None => return Err(AppError::infrastructure("SSH channel 在请求确认前关闭")),
        }
    }
}

/// Check whether the raw command and the structured program startup fields are mutually exclusive, to avoid ambiguity in the interpreter’s semantics.
fn validate_terminal_command(request: &TerminalOpenRequest) -> AppResult<()> {
    if request.command.is_some() && (request.program.is_some() || !request.args.is_empty()) {
        return Err(AppError::invalid(
            "终端 shell 命令不能与结构化程序参数同时提供",
        ));
    }
    if request.program.is_none() && !request.args.is_empty() {
        return Err(AppError::invalid("结构化终端参数缺少程序"));
    }
    if request
        .command
        .as_ref()
        .is_some_and(|command| command.contains('\0'))
    {
        return Err(AppError::invalid("终端命令包含无效字符"));
    }
    Ok(())
}

/// Map encoding errors to stable application errors that do not involve user commands or paths.
fn exec_encoding_error(error: super::exec::ExecEncodingError) -> AppError {
    match error {
        super::exec::ExecEncodingError::UnknownShellDialect => {
            AppError::unsupported("目标 shell 方言未知，无法安全执行")
        }
        super::exec::ExecEncodingError::InvalidEnvironmentName
        | super::exec::ExecEncodingError::NulByte
        | super::exec::ExecEncodingError::EmptyProgram
        | super::exec::ExecEncodingError::OptionLikeProgram => {
            AppError::invalid("结构化终端命令参数无效")
        }
    }
}

/// Describe the sources of cleanup completion, ensuring that local cleanup is classified differently from remote connection failures.
#[derive(Clone, Copy, Debug)]
enum SshPtyReaderEnd {
    Cancelled,
    OutputConsumerClosed,
    RemoteChannelClosed,
    RemoteTransportEnded,
}

/// Preserves the remote PTY close reason as an internal typed source for diagnostics without polluting stable error messages.
#[derive(Debug)]
struct SshPtyDisconnectSource {
    kind: SshPtyReaderEnd,
}

impl std::fmt::Display for SshPtyDisconnectSource {
    /// The error chain only describes the end category of the channel, and does not include any information about the host, commands, or authentication data.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self.kind {
            SshPtyReaderEnd::RemoteChannelClosed => "SSH peer closed PTY without exit status",
            SshPtyReaderEnd::RemoteTransportEnded => "SSH transport ended before PTY exit status",
            SshPtyReaderEnd::Cancelled | SshPtyReaderEnd::OutputConsumerClosed => {
                "SSH PTY did not end through a remote disconnect"
            }
        })
    }
}

impl std::error::Error for SshPtyDisconnectSource {}

/// Only after the local cancellation confirms that the channel has ended will an unknown exit status be returned. Canceling and unexpected disconnections still retain the error semantics.
///
/// @author kongweiguang
fn ssh_terminal_reader_end_result(
    end: SshPtyReaderEnd,
    local_close_requested: bool,
    cancelled: bool,
) -> AppResult<SessionExitStatus> {
    if local_close_requested
        && !cancelled
        && matches!(
            end,
            SshPtyReaderEnd::RemoteChannelClosed | SshPtyReaderEnd::RemoteTransportEnded
        )
    {
        return Ok(SessionExitStatus {
            code: None,
            signal: None,
            success: false,
        });
    }
    if local_close_requested || cancelled || matches!(end, SshPtyReaderEnd::Cancelled) {
        return Err(AppError::cancelled("SSH PTY 会话已关闭或取消"));
    }
    Err(match end {
        SshPtyReaderEnd::RemoteChannelClosed | SshPtyReaderEnd::RemoteTransportEnded => {
            AppError::retryable_remote_disconnect(SshPtyDisconnectSource { kind: end })
        }
        SshPtyReaderEnd::OutputConsumerClosed => AppError::cancelled("SSH PTY 输出消费者已关闭"),
        SshPtyReaderEnd::Cancelled => AppError::cancelled("SSH PTY 会话已关闭或取消"),
    })
}

/// If the read pump is canceled, panics, or ends naturally, its PTY authorization must be revoked. It cannot rely on normal exit branches.
struct AgentReaderGrantGuard(Option<Arc<AgentGrant>>);

impl AgentReaderGrantGuard {
    /// Synchronous cancellation of admission; asynchronous reclaiming is still awaited by the terminal controller and connected owners.
    fn revoke(&self) {
        if let Some(grant) = &self.0 {
            grant.revoke();
        }
    }
}

impl Drop for AgentReaderGrantGuard {
    /// When Future is discarded before the first poll or during execution, the same cancellation process still applies.
    fn drop(&mut self) {
        self.revoke();
    }
}

/// The bounded channel of a single PTY reader pump, including its exit, cancel, and close states, is transferred as part of the task context.
///
/// @author kongweiguang
struct SshTerminalReaderContext {
    output: mpsc::Sender<Vec<u8>>,
    exit: watch::Sender<Option<AppResult<SessionExitStatus>>>,
    writer: Arc<ChannelWriteHalf<Msg>>,
    close_sent: Arc<Mutex<bool>>,
    cancel: CancellationToken,
    local_close_requested: Arc<AtomicBool>,
    remote_channel_end_confirmed: Arc<AtomicBool>,
    agent_grant: AgentReaderGrantGuard,
    initial_messages: VecDeque<ChannelMsg>,
}

/// Use channel messages to construct a PTY read pump; pause consumption in the SSH window when the
/// queue is full to achieve end-to-end backpressure. Move the entire task context to the background
/// for processing; only when a real Channel Close/transport end occurs will an accurate cleanup be
/// issued. ExitStatus/ExitSignal are still retained as exit results.
///
/// @author kongweiguang
fn spawn_ssh_terminal_reader(
    mut channel: ChannelReadHalf,
    context: SshTerminalReaderContext,
) -> tokio::task::JoinHandle<()> {
    let SshTerminalReaderContext {
        output,
        exit,
        writer,
        close_sent,
        cancel,
        local_close_requested,
        remote_channel_end_confirmed,
        agent_grant,
        initial_messages,
    } = context;
    tokio::spawn(async move {
        let mut initial_messages = initial_messages;
        let mut observed_exit = None;
        let end = loop {
            let message = if let Some(message) = initial_messages.pop_front() {
                Some(message)
            } else {
                tokio::select! {
                    _ = cancel.cancelled() => break SshPtyReaderEnd::Cancelled,
                    message = channel.wait() => message,
                }
            };
            match message {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    match tokio::select! {
                        _ = cancel.cancelled() => break SshPtyReaderEnd::Cancelled,
                        result = output.send(data.to_vec()) => result,
                    } {
                        Ok(()) => {}
                        Err(_) => {
                            agent_grant.revoke();
                            let _ = close_ssh_channel_writer_until(
                                &writer,
                                &close_sent,
                                tokio::time::Instant::now() + Duration::from_secs(5),
                            )
                            .await;
                            break SshPtyReaderEnd::OutputConsumerClosed;
                        }
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    let code = i32::try_from(exit_status).ok();
                    let status = SessionExitStatus {
                        code,
                        signal: None,
                        success: code == Some(0),
                    };
                    observed_exit = Some(status.clone());
                    let _ = exit.send(Some(Ok(status)));
                }
                Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                    let status = SessionExitStatus {
                        code: None,
                        signal: Some(format!("{signal_name:?}")),
                        success: false,
                    };
                    observed_exit = Some(status.clone());
                    let _ = exit.send(Some(Ok(status)));
                }
                Some(ChannelMsg::Eof) => continue,
                Some(ChannelMsg::Close) => break SshPtyReaderEnd::RemoteChannelClosed,
                None => break SshPtyReaderEnd::RemoteTransportEnded,
                _ => {}
            }
        };
        agent_grant.revoke();
        if matches!(
            end,
            SshPtyReaderEnd::RemoteChannelClosed | SshPtyReaderEnd::RemoteTransportEnded
        ) {
            // This is the actual end of this reader's channel, independent of whether it sent an exit status.
            remote_channel_end_confirmed.store(true, Ordering::Release);
        }
        if observed_exit.is_none() {
            let result = ssh_terminal_reader_end_result(
                end,
                local_close_requested.load(Ordering::Acquire),
                cancel.is_cancelled(),
            );
            let _ = exit.send(Some(result));
        }
        drop(output);
    })
}

/// Consume bounded PTY messages through asynchronous reading interfaces, without caching terminal outputs in an unbounded collection.
struct SshChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
}

impl AsyncRead for SshChannelReader {
    /// Copy the maximum number of bytes that can fit into the current ReadBuf to the destination engine. Any unconsumed bytes will be reserved for future use during subsequent polls.
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if self.offset < self.current.len() {
                let count = output.remaining().min(self.current.len() - self.offset);
                output.put_slice(&self.current[self.offset..self.offset + count]);
                self.offset += count;
                return Poll::Ready(Ok(()));
            }
            match self.receiver.poll_recv(cx) {
                Poll::Ready(Some(bytes)) => {
                    self.current = bytes;
                    self.offset = 0;
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// The PTY control plane only operates on the current channel. Disabling it does not disconnect the shared SSH connection.
struct SshSessionTransportControl {
    write_half: Arc<ChannelWriteHalf<Msg>>,
    exit_receiver: Mutex<watch::Receiver<Option<AppResult<SessionExitStatus>>>>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    close_lock: Mutex<()>,
    close_sent: Arc<Mutex<bool>>,
    local_close_requested: Arc<AtomicBool>,
    remote_channel_end_confirmed: Arc<AtomicBool>,
    agent_grant: Option<Arc<AgentGrant>>,
    _peer: Arc<RusshPeer>,
}

impl SshSessionTransportControl {
    /// ThePTY channel still independently confirms the end of the remote process and rejoins the original reader pump. If a timeout occurs, the handle is retained for retrying.
    async fn close_channel_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.local_close_requested.store(true, Ordering::Release);
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::timeout("SSH PTY channel close deadline"));
        }
        let _close_guard = match tokio::time::timeout_at(deadline, self.close_lock.lock()).await {
            Ok(guard) => guard,
            Err(_) => {
                return Err(AppError::timeout("SSH PTY channel close lock"));
            }
        };
        let mut reader_task = match tokio::time::timeout_at(deadline, self.reader_task.lock()).await
        {
            Ok(task) => task,
            Err(_) => {
                return Err(AppError::timeout("SSH PTY reader task lock"));
            }
        };
        if reader_task.is_none() {
            return if self.remote_channel_end_confirmed.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(AppError::cancelled("SSH PTY 读泵未确认通道结束"))
            };
        }
        let close_error = if !self.remote_channel_end_confirmed.load(Ordering::Acquire) {
            close_ssh_channel_writer_until(&self.write_half, &self.close_sent, deadline)
                .await
                .err()
        } else {
            None
        };
        let join_result = match reader_task.as_mut() {
            Some(task) => tokio::time::timeout_at(deadline, task).await,
            None => return Ok(()),
        };
        match join_result {
            Ok(Ok(())) => {
                reader_task.take();
                if !self.remote_channel_end_confirmed.load(Ordering::Acquire) {
                    return Err(close_error
                        .unwrap_or_else(|| AppError::cancelled("SSH PTY 读泵未确认通道结束")));
                }
                Ok(())
            }
            Ok(Err(error)) => {
                reader_task.take();
                Err(AppError::infrastructure_with_source(
                    "SSH PTY reader task failed",
                    error,
                ))
            }
            Err(_) => Err(AppError::timeout("SSH PTY reader shutdown")),
        }
    }
}

impl Drop for SshSessionTransportControl {
    /// When the controller is discarded, the synchronization of PTY authorization is revoked. The connection owner still retains the unfinished forwarding tasks.
    fn drop(&mut self) {
        if let Some(grant) = &self.agent_grant {
            grant.revoke();
        }
    }
}

#[async_trait]
impl SessionTransportControl for SshSessionTransportControl {
    /// Send changes to the terminal grid to the remote PTY. The pixel size can be zero if desired.
    async fn resize(&self, size: TerminalSize) -> AppResult<()> {
        self.write_half
            .window_change(
                u32::from(size.columns()),
                u32::from(size.rows()),
                u32::from(size.pixel_width()),
                u32::from(size.pixel_height()),
            )
            .await
            .map_err(|error| russh_error("SSH PTY resize 失败", error))
    }

    /// Simultaneously wait for the PTY channel and the forwarding batch of this authorization. Both have the same absolute duration as the caller.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        if let Some(grant) = &self.agent_grant {
            grant.revoke();
        }
        let agent = async {
            match &self.agent_grant {
                Some(grant) => grant.close_until(deadline).await,
                None => Ok(()),
            }
        };
        let (channel, agent) = tokio::join!(self.close_channel_until(deadline), agent);
        match (channel, agent) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(error), Err(cleanup)) => Err(error.with_source(cleanup)),
        }
    }

    /// Return to the actual exit status or the disconnect/cancel error determined by the reader. Do not forge the exit code.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        let mut receiver = self.exit_receiver.lock().await;
        loop {
            if let Some(status) = receiver.borrow().clone() {
                return status;
            }
            if receiver.changed().await.is_err() {
                return Err(AppError::infrastructure(
                    "SSH PTY 读泵结束但没有发布退出结果",
                ));
            }
        }
    }
}

/// It will only be set to the Close state after the SSH channel writer confirms acceptance. If the deadline is exceeded, a safe retry of the same operation is allowed.
async fn close_ssh_channel_writer_until(
    writer: &ChannelWriteHalf<Msg>,
    close_sent: &Mutex<bool>,
    deadline: tokio::time::Instant,
) -> AppResult<()> {
    let mut close_sent = match tokio::time::timeout_at(deadline, close_sent.lock()).await {
        Ok(state) => state,
        Err(_) => return Err(AppError::timeout("SSH PTY close state lock")),
    };
    if *close_sent {
        return Ok(());
    }
    match tokio::time::timeout_at(deadline, writer.close()).await {
        Ok(Ok(())) => {
            *close_sent = true;
            Ok(())
        }
        Ok(Err(error)) => Err(russh_error("SSH PTY channel 关闭失败", error)),
        Err(_) => Err(AppError::timeout("SSH PTY channel close")),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ssh_terminal_options.rs"]
mod host_options_tests;

#[cfg(test)]
#[path = "../../tests/unit/ssh_channel_writer.rs"]
mod ssh_channel_writer_tests;
