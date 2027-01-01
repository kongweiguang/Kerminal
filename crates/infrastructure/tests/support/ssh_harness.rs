//! This resource provides isolated Russh servers and application port adapters that can be used for integration testing purposes, including connections, commands, and file interactions.
//!
//! The server private key is used in the russh upstream testing fixtures. It is intended solely for loopback tests and should not be reused as part of product credentials.
//!
//! @author kongweiguang

use std::{
    borrow::Cow,
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, HostKeyIdentity, HostKeyStatus,
        KnownHostsRepository, RemoteShellKind, ResolvedCredential,
    },
};
use kerminal_domain::{
    connections::{HostConnectionProfile, HostEndpoint},
    identity::HostId,
};
use russh::server::{self, Auth, Server as _};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const TEST_SERVER_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAaAAAABNlY2RzYS
1zaGEyLW5pc3RwMjU2AAAACG5pc3RwMjU2AAAAQQQ/i+HCsmZZPy0JhtT64vW7EmeA1DeA
M/VnPq3vAhu+xooJ7IMMK3lUHlBDosyvA2enNbCWyvNQc25dVt4oh9RhAAAAqHG7WMFxu1
jBAAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBD+L4cKyZlk/LQmG
1Pri9bsSZ4DUN4Az9Wc+re8CG77GignsgwwreVQeUEOizK8DZ6c1sJbK81Bzbl1W3iiH1G
EAAAAgLAmXR6IlN0SdiD6o8qr+vUr0mXLbajs/m0UlegElOmoAAAANcm9iZXJ0QGJic2Rl
dgECAw==
-----END OPENSSH PRIVATE KEY-----";

/// The control testing service accepts authenticated requests and processes channel-related operations.
#[derive(Clone)]
pub struct SshServerOptions {
    pub accept_password: bool,
    /// Accept explicit no-authentication login (none method). By default, reject it to override the fallback path.
    pub accept_none: bool,
    /// Accepting an empty password is only used as a fallback when the no-auth method is used to publish the password on the server side.
    pub accept_empty_password: bool,
    /// Make the empty password verification stage return `partial_success`. This ensures that the client no longer attempts retries during the verification process.
    pub empty_password_partial_success: bool,
    /// When the custom authentication method is not used, the remaining authentication methods available for the client will be announced. If “None” is selected, Russh’s default set of authentication methods will be used.
    pub none_rejection_methods: Option<Vec<russh::MethodKind>>,
    /// Let none reject the return of partial_success, and immediately trigger a fallback when the client verifies this.
    pub none_partial_success: bool,
    /// None. Returns a cancel command when a refusal containing the password is received. After the verification is canceled, no empty password will be sent.
    pub cancel_after_none_password_offer: Option<CancellationToken>,
    /// Delay before the authentication response, used to cover the cancellation/cancelation budget of the authentication lock and the request.
    pub auth_delay: Duration,
    pub accept_public_key: bool,
    pub allow_direct_tcpip: bool,
    /// Accepted the server-side remote-forward global request. This request is used for testing the mapping of client ports to corresponding responses.
    pub accept_remote_forward: bool,
    /// When requesting with port=0, the server will return the allocated port number. For fixed ports, the port number is not included in the response according to RFC standards.
    pub remote_forward_assigned_port: u32,
    /// Delay the first remote-forward receipt, ensuring stable coverage for client cancellations and pending route cleanup.
    pub remote_forward_first_request_delay: Duration,
    pub reject_pty: bool,
    pub reject_shell: bool,
    pub reject_exec: bool,
    pub accept_sftp_subsystem: bool,
    pub sftp_setup_stdout: Vec<u8>,
    pub sftp_setup_stderr: Vec<u8>,
    pub exec_burst_chunks: usize,
    /// PTY response delay is used to deterministically cancel the client's open after the server has received the request.
    pub pty_request_delay: Duration,
    /// The channel is closed immediately after the shell accepts the request. No exit-status or exit-signal is sent.
    pub close_shell_without_exit_status: bool,
    /// After the shell request is accepted, the actual ExitSignal is sent and the channel is closed.
    pub send_shell_exit_signal: bool,
    /// Represents the response type used by the simulated read-only nonce shell probe. If the value is “Unknown”, a standard exec fixture will be used for responding.
    pub shell_probe_kind: RemoteShellKind,
    /// Simulate the time taken to start a high-latency link or remote shell, covering the probe timeout gate.
    pub shell_probe_delay: Duration,
    /// The stdout text output by the simulated non-interactive shell startup script before the marker is displayed.
    pub shell_probe_stdout_prefix: Vec<u8>,
    /// Simulate the stderr warning messages output by the non-interactive shell startup script during the probe period.
    pub shell_probe_stderr_prefix: Vec<u8>,
    /// After sending ExitStatus and EOF, do not immediately send Close. This ensures that the client does not misjudge the timeout due to delayed Close notifications.
    pub shell_probe_omit_close: bool,
    /// The algorithm list that covers server-sig-algs and host key advertising; None retains the
    /// default security list of russh. Use cases simulate scenarios where only rsa-sha2-* is used,
    /// only old ssh-rsa is retained, or peer is completely not supported.
    pub preferred_key_algorithms: Option<Vec<russh::keys::Algorithm>>,
}

impl Default for SshServerOptions {
    /// By default, password and public key authentication, as well as basic requests, are allowed. This makes testing easier, as it only requires covering the branches that have failed.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            accept_password: true,
            accept_none: false,
            accept_empty_password: false,
            empty_password_partial_success: false,
            none_rejection_methods: None,
            none_partial_success: false,
            cancel_after_none_password_offer: None,
            auth_delay: Duration::ZERO,
            accept_public_key: true,
            allow_direct_tcpip: false,
            accept_remote_forward: false,
            remote_forward_assigned_port: 41_321,
            remote_forward_first_request_delay: Duration::ZERO,
            reject_pty: false,
            reject_shell: false,
            reject_exec: false,
            accept_sftp_subsystem: true,
            sftp_setup_stdout: Vec::new(),
            sftp_setup_stderr: Vec::new(),
            exec_burst_chunks: 0,
            pty_request_delay: Duration::ZERO,
            close_shell_without_exit_status: false,
            send_shell_exit_signal: false,
            shell_probe_kind: RemoteShellKind::Unknown,
            shell_probe_delay: Duration::ZERO,
            shell_probe_stdout_prefix: Vec::new(),
            shell_probe_stderr_prefix: Vec::new(),
            shell_probe_omit_close: false,
            preferred_key_algorithms: None,
        }
    }
}

/// The russh server is currently listening on the loopback interface. When it is terminated, the accept loop will be canceled, and neither connections nor modifications to the user’s SSH configuration will occur.
pub struct SshServerFixture {
    pub address: SocketAddr,
    pub fingerprint_sha256: String,
    pub exec_commands: Arc<StdMutex<Vec<Vec<u8>>>>,
    pub terminal_input: Arc<StdMutex<Vec<Vec<u8>>>>,
    pub accepted_connections: Arc<AtomicUsize>,
    pub closed_connections: Arc<AtomicUsize>,
    pub pty_requests: Arc<AtomicUsize>,
    pub remote_forward_cancellations: Arc<StdMutex<Vec<(String, u32)>>>,
    pub remote_forward_request_count: Arc<AtomicUsize>,
    pub auth_none_attempts: Arc<AtomicUsize>,
    pub empty_password_attempts: Arc<AtomicUsize>,
    connection_abort_handles: Arc<StdMutex<Vec<tokio::task::AbortHandle>>>,
    shutdown: CancellationToken,
    accept_task: Option<JoinHandle<()>>,
}

impl SshServerFixture {
    /// The dynamic loopback port is bound, and a real SSH handshake is initiated. This prevents
    /// reliance on the system’s sshd for individual tests. The fixture directly manages the TCP
    /// socket, ensuring that even when external tasks are interrupted, the independent workers
    /// still maintain connections.
    ///
    /// @author kongweiguang
    pub async fn spawn(options: SshServerOptions) -> AppResult<Self> {
        let private_key =
            russh::keys::decode_secret_key(TEST_SERVER_KEY, None).map_err(|error| {
                AppError::infrastructure_with_source("测试 SSH key 无法解析", error)
            })?;
        let fingerprint_sha256 = private_key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|error| {
            AppError::infrastructure_with_source("测试 SSH listener 创建失败", error)
        })?;
        let address = listener.local_addr().map_err(|error| {
            AppError::infrastructure_with_source("测试 SSH 地址读取失败", error)
        })?;
        let mut config = server::Config::default();
        config.keys.push(private_key);
        config.inactivity_timeout = None;
        // The delay in authentication responses is precisely controlled by the auth_delay of each use case, to avoid the situation where the default 1-second wait time for Russh’s rejection hides the budget assertion.
        config.auth_rejection_time = Duration::ZERO;
        config.auth_rejection_time_initial = Some(Duration::ZERO);
        // The server-sig-algs value comes directly from preferred.key. It is set before the mobile options, making it easier to simulate OpenSSH advertisements based on use cases.
        if let Some(algorithms) = options.preferred_key_algorithms.clone() {
            config.preferred.key = Cow::Owned(algorithms);
        }
        let config = Arc::new(config);
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let exec_commands = Arc::new(StdMutex::new(Vec::new()));
        let terminal_input = Arc::new(StdMutex::new(Vec::new()));
        let accepted_connections = Arc::new(AtomicUsize::new(0));
        let closed_connections = Arc::new(AtomicUsize::new(0));
        let pty_requests = Arc::new(AtomicUsize::new(0));
        let remote_forward_cancellations = Arc::new(StdMutex::new(Vec::new()));
        let remote_forward_request_count = Arc::new(AtomicUsize::new(0));
        let auth_none_attempts = Arc::new(AtomicUsize::new(0));
        let empty_password_attempts = Arc::new(AtomicUsize::new(0));
        let connection_abort_handles = Arc::new(StdMutex::new(Vec::new()));
        let server = FixtureServer {
            options: Arc::new(options),
            exec_commands: Arc::clone(&exec_commands),
            terminal_input: Arc::clone(&terminal_input),
            pty_requests: Arc::clone(&pty_requests),
            remote_forward_cancellations: Arc::clone(&remote_forward_cancellations),
            remote_forward_request_count: Arc::clone(&remote_forward_request_count),
            auth_none_attempts: Arc::clone(&auth_none_attempts),
            empty_password_attempts: Arc::clone(&empty_password_attempts),
        };
        let task_accepted_connections = Arc::clone(&accepted_connections);
        let task_closed_connections = Arc::clone(&closed_connections);
        let task_connection_abort_handles = Arc::clone(&connection_abort_handles);
        let accept_task = tokio::spawn(async move {
            let mut server = server;
            loop {
                tokio::select! {
                    _ = task_shutdown.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((mut stream, _)) => {
                            task_accepted_connections.fetch_add(1, Ordering::Relaxed);
                            let config = Arc::clone(&config);
                            let handler = server.new_client(None);
                            let closed_connections = Arc::clone(&task_closed_connections);
                            let connection_task = tokio::spawn(async move {
                                let _closed = FixtureConnectionClosed(closed_connections);
                                let (server_stream, mut relay) = tokio::io::duplex(64 * 1024);
                                let server = async {
                                    if let Ok(session) = server::run_stream(config, server_stream, handler).await {
                                        let _ = session.await;
                                    }
                                };
                                let _ = tokio::join!(server, tokio::io::copy_bidirectional(&mut stream, &mut relay));
                            });
                            task_connection_abort_handles
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner())
                                .push(connection_task.abort_handle());
                        }
                        Err(_) => break,
                    }
                }
            }
        });
        Ok(Self {
            address,
            fingerprint_sha256,
            exec_commands,
            terminal_input,
            accepted_connections,
            closed_connections,
            pty_requests,
            remote_forward_cancellations,
            remote_forward_request_count,
            auth_none_attempts,
            empty_password_attempts,
            connection_abort_handles,
            shutdown,
            accept_task: Some(accept_task),
        })
    }

    /// All accepted SSH TCP tasks will be terminated abruptly, and the task-drop count will be tracked. This mechanism will cover those connections where there are no SSH Close packets transmitted at all.
    ///
    /// @author kongweiguang
    pub async fn hard_disconnect_accepted_connections(&self) -> AppResult<()> {
        let accepted = self.accepted_connections.load(Ordering::Relaxed);
        if accepted == 0 {
            return Err(AppError::conflict(
                "测试尚未接受 SSH TCP 连接，不能执行硬断验证",
            ));
        }
        let handles = self
            .connection_abort_handles
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        for handle in handles {
            handle.abort();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.closed_connections.load(Ordering::Relaxed) < accepted {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .map_err(|_| AppError::timeout("测试 SSH TCP 断开未完成"))?;
        Ok(())
    }

    /// Clearly stop the testing listener and wait for the acceptance loop to complete, to avoid leaving backend ports open due to concurrent use cases.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.accept_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

/// Whether it is during normal termination or forced cancellation, the actual release of the accepted socket task is recorded.
struct FixtureConnectionClosed(Arc<AtomicUsize>);

impl Drop for FixtureConnectionClosed {
    /// The drops where the task future is aborted should also be counted as sockets that have been closed, to allow testing for actual reclaiming.
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for SshServerFixture {
    /// Even if the testing fails ahead of time, the loopback listener will still be notified to stop accepting new connections.
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

struct FixtureServer {
    options: Arc<SshServerOptions>,
    exec_commands: Arc<StdMutex<Vec<Vec<u8>>>>,
    terminal_input: Arc<StdMutex<Vec<Vec<u8>>>>,
    pty_requests: Arc<AtomicUsize>,
    remote_forward_cancellations: Arc<StdMutex<Vec<(String, u32)>>>,
    remote_forward_request_count: Arc<AtomicUsize>,
    auth_none_attempts: Arc<AtomicUsize>,
    empty_password_attempts: Arc<AtomicUsize>,
}

impl server::Server for FixtureServer {
    type Handler = FixtureHandler;

    /// Each connection uses a separate handler, but shares the same read-only options and command logger.
    ///
    /// @author kongweiguang
    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        FixtureHandler {
            options: Arc::clone(&self.options),
            exec_commands: Arc::clone(&self.exec_commands),
            terminal_input: Arc::clone(&self.terminal_input),
            pty_requests: Arc::clone(&self.pty_requests),

            remote_forward_cancellations: Arc::clone(&self.remote_forward_cancellations),
            remote_forward_request_count: Arc::clone(&self.remote_forward_request_count),
            auth_none_attempts: Arc::clone(&self.auth_none_attempts),
            empty_password_attempts: Arc::clone(&self.empty_password_attempts),
        }
    }
}

struct FixtureHandler {
    options: Arc<SshServerOptions>,
    exec_commands: Arc<StdMutex<Vec<Vec<u8>>>>,
    terminal_input: Arc<StdMutex<Vec<Vec<u8>>>>,
    pty_requests: Arc<AtomicUsize>,
    remote_forward_cancellations: Arc<StdMutex<Vec<(String, u32)>>>,
    remote_forward_request_count: Arc<AtomicUsize>,
    auth_none_attempts: Arc<AtomicUsize>,
    empty_password_attempts: Arc<AtomicUsize>,
}

impl server::Handler for FixtureHandler {
    type Error = russh::Error;

    /// The test user is fixed as kerminal, and the password is fixed as test-password. Real
    /// credentials are not read from environment variables. An empty password is only accepted when
    /// explicitly enabled, used to verify a one-time fallback scenario with no authentication.
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if password.is_empty() {
            self.empty_password_attempts.fetch_add(1, Ordering::Relaxed);
        }
        if !self.options.auth_delay.is_zero() {
            tokio::time::sleep(self.options.auth_delay).await;
        }
        if password.is_empty() && self.options.empty_password_partial_success {
            return Ok(Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(
                    &[russh::MethodKind::Password][..],
                )),
                partial_success: true,
            });
        }
        let accepts_test = self.options.accept_password && password == "test-password";
        let accepts_empty = self.options.accept_empty_password && password.is_empty();
        Ok(if user == "kerminal" && (accepts_test || accepts_empty) {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    /// The explicit authentication-free request can be configured to either accept directly or return a specified remaining method or partial success, thereby covering all fallback branches.
    async fn auth_none(&mut self, user: &str) -> Result<Auth, Self::Error> {
        self.auth_none_attempts.fetch_add(1, Ordering::Relaxed);
        if !self.options.auth_delay.is_zero() {
            tokio::time::sleep(self.options.auth_delay).await;
        }
        if user != "kerminal" {
            return Ok(Auth::reject());
        }
        if self.options.accept_none {
            return Ok(Auth::Accept);
        }
        let proceed_with_methods = self
            .options
            .none_rejection_methods
            .as_ref()
            .map(|methods| russh::MethodSet::from(methods.as_slice()));
        if self.options.none_partial_success {
            return Ok(Auth::Reject {
                proceed_with_methods,
                partial_success: true,
            });
        }
        if proceed_with_methods
            .as_ref()
            .is_some_and(|methods| methods.contains(&russh::MethodKind::Password))
            && let Some(cancel) = self.options.cancel_after_none_password_offer.as_ref()
        {
            cancel.cancel();
        }
        Ok(match proceed_with_methods {
            Some(methods) => Auth::Reject {
                proceed_with_methods: Some(methods),
                partial_success: false,
            },
            None => Auth::reject(),
        })
    }

    /// The test fixture only verifies the public key authentication process, without simulating the authorized_keys policies of real servers.
    async fn auth_publickey(
        &mut self,
        _user: &str,
        _public_key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if !self.options.auth_delay.is_zero() {
            tokio::time::sleep(self.options.auth_delay).await;
        }
        Ok(if self.options.accept_public_key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    /// Only dynamically allocated ports are updated. The counter is used for retry synchronization and dynamic port incrementing. Fixed ports do not require maintaining a history of duplicate requests.
    ///
    /// @author kongweiguang
    async fn tcpip_forward(
        &mut self,
        _address: &str,
        port: &mut u32,
        _session: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        let request_number = self
            .remote_forward_request_count
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        if request_number == 1 && !self.options.remote_forward_first_request_delay.is_zero() {
            tokio::time::sleep(self.options.remote_forward_first_request_delay).await;
        }
        if !self.options.accept_remote_forward {
            return Ok(false);
        }
        if *port == 0 {
            *port = self
                .options
                .remote_forward_assigned_port
                .saturating_add(u32::try_from(request_number.saturating_sub(1)).unwrap_or(0));
        }
        Ok(true)
    }

    /// It records the exact port used by the SSH client during termination, enabling verification of both static and dynamic listener closures.
    ///
    /// @author kongweiguang
    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        _session: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        self.remote_forward_cancellations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push((address.to_owned(), port));
        Ok(true)
    }

    /// Accept the session channel. Subsequent requests such as PTY, shell, exec, and subsystem-related requests will be confirmed separately.
    async fn channel_open_session(
        &mut self,
        _channel: russh::Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    /// Only fixtures are allowed to connect to the loopback target via SSH proxy, thereby preventing the test server from becoming a TCP proxy.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: russh::Channel<server::Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: server::ChannelOpenHandle,
        _session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if !self.options.allow_direct_tcpip
            || !matches!(host_to_connect, "127.0.0.1" | "localhost" | "::1")
        {
            drop(reply);
            return Ok(());
        }
        let Ok(port) = u16::try_from(port_to_connect) else {
            drop(reply);
            return Ok(());
        };
        let Ok(mut target) = tokio::net::TcpStream::connect((host_to_connect, port)).await else {
            drop(reply);
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let mut channel = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut channel, &mut target).await;
        });
        Ok(())
    }

    /// Select to confirm or reject the PTY based on the use cases. Ensure that the client does not consider the successful sending of the request as an acceptance by the server.
    ///
    /// @author kongweiguang
    async fn pty_request(
        &mut self,
        channel: russh::ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.pty_requests.fetch_add(1, Ordering::Relaxed);
        if !self.options.pty_request_delay.is_zero() {
            tokio::time::sleep(self.options.pty_request_delay).await;
        }
        if self.options.reject_pty {
            session.channel_failure(channel)?;
        } else {
            session.channel_success(channel)?;
        }
        Ok(())
    }

    /// Select to confirm or reject the interaction shell request based on the use case. It is
    /// optional to simulate a remote abnormal shutdown of PTY, ensuring that the client can
    /// distinguish between a real exit and a disconnection without any exit message.
    ///
    /// @author kongweiguang
    async fn shell_request(
        &mut self,
        channel: russh::ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if self.options.reject_shell {
            session.channel_failure(channel)?;
        } else {
            session.channel_success(channel)?;
            if self.options.close_shell_without_exit_status {
                session.close(channel)?;
            } else if self.options.send_shell_exit_signal {
                session.exit_signal_request(channel, russh::Sig::TERM, false, "", "")?;
                session.eof(channel)?;
                session.close(channel)?;
            }
        }
        Ok(())
    }

    /// The execution payload is recorded. Only those interactive startup commands that have been identified are acknowledged, and the channel remains open for use in client lifecycle testing purposes.
    ///
    /// @author kongweiguang
    async fn exec_request(
        &mut self,
        channel: russh::ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.exec_commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(command.to_vec());
        if self.options.reject_exec {
            session.channel_failure(channel)?;
            return Ok(());
        }
        session.channel_success(channel)?;
        if is_interactive_shell_startup(command) {
            return Ok(());
        }
        if let Some(marker) = shell_probe_marker(command, self.options.shell_probe_kind) {
            if !self.options.shell_probe_delay.is_zero() {
                tokio::time::sleep(self.options.shell_probe_delay).await;
            }
            if !self.options.shell_probe_stderr_prefix.is_empty() {
                session.extended_data(
                    channel,
                    1,
                    self.options.shell_probe_stderr_prefix.clone(),
                )?;
            }
            let mut response = self.options.shell_probe_stdout_prefix.clone();
            response.extend_from_slice(&marker);
            response.push(b'\n');
            session.data(channel, response)?;
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            if !self.options.shell_probe_omit_close {
                session.close(channel)?;
            }
            return Ok(());
        }
        if self.options.exec_burst_chunks == 0 {
            session.data(channel, b"fixture-stdout".to_vec())?;
        } else {
            for _ in 0..self.options.exec_burst_chunks {
                session.data(channel, b"x".to_vec())?;
            }
        }
        session.extended_data(channel, 1, b"fixture-stderr".to_vec())?;
        session.exit_status_request(channel, 7)?;
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }

    /// Recorded the input from the PTY client. Verified that the exec startup hook does not incorporate any initialization scripts into the user’s keyboard input.
    async fn data(
        &mut self,
        _channel: russh::ChannelId,
        data: &[u8],
        _session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.terminal_input
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(data.to_vec());
        Ok(())
    }

    /// Accept or reject the request to establish an SFTP subsystem connection. The fixture does not handle any actual SFTP protocol operations.
    async fn subsystem_request(
        &mut self,
        channel: russh::ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" && self.options.accept_sftp_subsystem {
            if !self.options.sftp_setup_stderr.is_empty() {
                session.extended_data(channel, 1, self.options.sftp_setup_stderr.clone())?;
            }
            if !self.options.sftp_setup_stdout.is_empty() {
                session.data(channel, self.options.sftp_setup_stdout.clone())?;
            }
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }
}

/// Only four known mechanisms for triggering interactions are allowed to remain active. Fixtures do not execute any scripts. Regular exec operations and nonce detection still work as expected.
///
/// @author kongweiguang
fn is_interactive_shell_startup(command: &[u8]) -> bool {
    let signatures: [&[u8]; 4] = [
        b"bash --posix --login -i",
        b"zsh -l -i",
        b"fish --login --interactive --init-command",
        b"$__kerminal_args = @('-NoLogo', '-NoExit', '-Command', $__kerminal_child_command)",
    ];
    signatures.iter().any(|signature| {
        command
            .windows(signature.len())
            .any(|window| window == *signature)
    })
}

/// Only the shell interface is accessed through the random nonce marker in the test commands. No detection scripts are executed.
fn shell_probe_marker(command: &[u8], kind: RemoteShellKind) -> Option<Vec<u8>> {
    let prefix: &[u8] = match kind {
        RemoteShellKind::Bash => b"KERM_BASH_",
        RemoteShellKind::Zsh => b"KERM_ZSH_",
        RemoteShellKind::Fish => b"KERM_FISH_",
        RemoteShellKind::PowerShell => b"KERM_POWERSHELL_",
        RemoteShellKind::Other => b"KERM_POSIX_",
        RemoteShellKind::Unknown => return None,
    };
    let start = command
        .windows(prefix.len())
        .position(|window| window == prefix)?;
    let suffix = &command[start..];
    let length = suffix
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
        .count();
    Some(suffix[..length].to_vec())
}

/// Let integration testing replace the use of profile files, without having to touch any specific configuration files or user directories.
pub struct StaticHostRepository {
    profile: HostConnectionProfile,
}

impl StaticHostRepository {
    /// Save each test profile separately, ensuring that each invocation is associated with a explicit HostId.
    pub fn new(profile: HostConnectionProfile) -> Self {
        Self { profile }
    }
}

#[async_trait]
impl HostConnectionRepository for StaticHostRepository {
    /// Only the pre-provided profile is returned, and the error ID will not be implicitly fallback to the test target.
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile> {
        if &self.profile.host_id == host_id {
            Ok(self.profile.clone())
        } else {
            Err(AppError::not_found("测试主机不存在"))
        }
    }
}

enum TestSecret {
    Password(String),
    PrivateKey(Vec<u8>),
}

/// Isolate the credential parser and record the number of calls to verify its functionality. The authentication phase will only occur after the host key is automatically trusted.
#[derive(Default)]
pub struct TestCredentialResolver {
    secrets: StdMutex<HashMap<String, TestSecret>>,
    pub resolve_count: AtomicUsize,
}

impl TestCredentialResolver {
    /// Enter the test password. This password is kept confidential and used only within the test process. It will not be displayed or written into any configuration files.
    pub fn insert_password(&self, reference: &str, password: &str) {
        self.secrets
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                reference.to_owned(),
                TestSecret::Password(password.to_owned()),
            );
    }

    /// Add the test private key bytes, used to verify the running state of the key authentication path.
    pub fn insert_private_key(&self, reference: &str, key: &[u8]) {
        self.secrets
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(reference.to_owned(), TestSecret::PrivateKey(key.to_vec()));
    }
}

#[async_trait]
impl CredentialResolver for TestCredentialResolver {
    /// When canceling, the secrets will not be returned. All test credentials will be packaged and destroyed by Zeroizing.
    async fn resolve(
        &self,
        reference: &kerminal_domain::connections::CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        self.resolve_count.fetch_add(1, Ordering::Relaxed);
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("测试凭据解析已取消"));
        }
        let secrets = self
            .secrets
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match secrets.get(reference.as_str()) {
            Some(TestSecret::Password(value)) => {
                Ok(ResolvedCredential::Password(Zeroizing::new(value.clone())))
            }
            Some(TestSecret::PrivateKey(value)) => Ok(ResolvedCredential::PrivateKey(
                Zeroizing::new(value.clone()),
            )),
            None => Err(AppError::not_found("测试凭据不存在")),
        }
    }
}

/// Isolates the known_hosts status based on endpoints, covering all three paths: unknown, known, and changed.
#[derive(Default)]
pub struct TestKnownHostsRepository {
    entries: StdMutex<HashMap<String, (String, String)>>,
}

impl TestKnownHostsRepository {
    /// Before the test starts, inject the recorded fingerprint to handle normal connections and change detection use cases.
    pub fn trust_fingerprint(&self, endpoint: &HostEndpoint, algorithm: &str, fingerprint: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                endpoint_key(endpoint),
                (algorithm.to_owned(), fingerprint.to_owned()),
            );
    }
}

#[async_trait]
impl KnownHostsRepository for TestKnownHostsRepository {
    /// For fingerprints that are unknown or have been changed, their respective states are returned before being explicitly written to the database. This information is used by the connection layer for automatic upsert operations.
    async fn inspect(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Ok(match entries.get(&endpoint_key(endpoint)) {
            Some((_, current)) if current == &identity.fingerprint_sha256 => HostKeyStatus::Known,
            Some((_, previous)) => HostKeyStatus::Changed {
                previous_fingerprint_sha256: previous.clone(),
            },
            None => HostKeyStatus::Unknown,
        })
    }

    /// Write the automatically recorded fingerprints from the application layer into the current test instance.
    async fn record(&self, endpoint: &HostEndpoint, identity: &HostKeyIdentity) -> AppResult<()> {
        self.trust_fingerprint(endpoint, &identity.algorithm, &identity.fingerprint_sha256);
        Ok(())
    }
}

/// When creating an SSH service, profiles, credentials, and trusted host repositories are explicitly injected into the configuration.
pub fn connection_service(
    profile: HostConnectionProfile,
    credentials: Arc<dyn CredentialResolver>,
    known_hosts: Arc<dyn KnownHostsRepository>,
) -> Arc<kerminal_infrastructure::connections::RusshRemoteConnectionService> {
    Arc::new(
        kerminal_infrastructure::connections::RusshRemoteConnectionService::new(
            kerminal_infrastructure::connections::RusshRemoteConnectionDependencies {
                hosts: Arc::new(StaticHostRepository::new(profile)),
                credentials,
                known_hosts,
            },
        ),
    )
}

/// This parameter returns a copy of the private key used for the upstream fixtures, which are necessary for the loopback tests within this process.
pub fn test_client_private_key() -> Vec<u8> {
    TEST_SERVER_KEY.as_bytes().to_vec()
}

/// Using stable endpoint tuples to isolate the known_hosts entries, without relying on the system’s HOME environment or SSH configuration settings.
fn endpoint_key(endpoint: &HostEndpoint) -> String {
    format!("{}:{}:{}", endpoint.host, endpoint.port, endpoint.username)
}
