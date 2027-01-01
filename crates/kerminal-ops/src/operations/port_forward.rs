//! There are four types of forwarding mechanisms at the data plane: Tokyo TCP listeners, SSH direct-tcpip, and SOCKS5.
//!
//! @author kongweiguang

use std::{net::SocketAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use fast_socks5::{
    ReplyError, Socks5Command, server::Socks5ServerProtocol, util::target_addr::TargetAddr,
};
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        ConnectionIntent, RemoteConnectionLease, RemoteConnectionService, RemoteForwardHandle,
        RemoteForwardRequest, TunnelChannelHandle, TunnelRequest,
    },
    operations::{PortForwardRuntime, PortForwardRuntimeHandle},
};
use kerminal_domain::{
    connections::TunnelEndpoint,
    operations::{ForwardEndpoint, ForwardKind, PortForwardConfig},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::timeout_at,
};
use tokio_util::sync::CancellationToken;

const SOCKS5_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const SOCKS5_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// It allows for the reuse of the same SSH lease and channel for Local, Remote, Dynamic, and RemoteDynamic configurations.
pub struct SshPortForwardRuntime {
    connections: Arc<dyn RemoteConnectionService>,
}

impl SshPortForwardRuntime {
    /// The port used for data transmission relies solely on the connected application’s port. It does not perform any parsing of credentials or attempt to establish a second SSH connection.
    pub fn new(connections: Arc<dyn RemoteConnectionService>) -> Self {
        Self { connections }
    }
}

#[async_trait]
impl PortForwardRuntime for SshPortForwardRuntime {
    /// Create local listeners or SSH remote listeners based on the direction of forwarding, and return them as independent resource handles.
    async fn start(
        &self,
        _id: String,
        config: PortForwardConfig,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn PortForwardRuntimeHandle>> {
        let lease = self
            .connections
            .connect(
                config.host_id.clone(),
                ConnectionIntent::Tunnel,
                cancel.clone(),
            )
            .await?;
        let runtime_cancel = CancellationToken::new();
        let (shutdown_deadline, shutdown_deadline_rx) = tokio::sync::watch::channel(None);
        let setup = async {
            match config.kind {
                ForwardKind::Local | ForwardKind::Dynamic => {
                    let listener =
                        TcpListener::bind((config.bind.host.as_str(), config.bind.port.get()))
                            .await
                            .map_err(|error| {
                                AppError::infrastructure_with_source("本机端口转发监听失败", error)
                            })?;
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("端口转发启动已取消"));
                    }
                    let local_addr = listener.local_addr().map_err(|error| {
                        AppError::infrastructure_with_source("读取本机转发端点失败", error)
                    })?;
                    let actual_bind = endpoint_from_socket(local_addr)?;
                    let (task, failure) = spawn_local_forward(
                        listener,
                        lease.clone(),
                        config.clone(),
                        runtime_cancel.clone(),
                        shutdown_deadline_rx.clone(),
                    );
                    Ok((actual_bind, task, failure))
                }
                ForwardKind::Remote | ForwardKind::RemoteDynamic => {
                    let mut listener = lease
                        .request_remote_forward(
                            RemoteForwardRequest {
                                bind_host: config.bind.host.clone(),
                                bind_port: config.bind.port.get(),
                            },
                            cancel.clone(),
                        )
                        .await?;
                    if cancel.is_cancelled() {
                        return match listener.close().await {
                            Ok(()) => Err(AppError::cancelled("端口转发启动已取消")),
                            Err(close_error) => {
                                Err(AppError::cancelled("端口转发启动已取消")
                                    .with_source(close_error))
                            }
                        };
                    }
                    let (host, port) = listener.bind_endpoint();
                    let actual_bind = match ForwardEndpoint::new(host.to_owned(), port) {
                        Ok(endpoint) => endpoint,
                        Err(_) => {
                            let error =
                                AppError::infrastructure("SSH server 返回的转发监听端点无效");
                            return match listener.close().await {
                                Ok(()) => Err(error),
                                Err(close_error) => Err(error.with_source(close_error)),
                            };
                        }
                    };
                    let (task, failure) = spawn_remote_forward(
                        listener,
                        lease.clone(),
                        config.clone(),
                        runtime_cancel.clone(),
                        shutdown_deadline_rx.clone(),
                    );
                    Ok((actual_bind, task, failure))
                }
            }
        }
        .await;
        let (actual_bind, task, failure) = match setup {
            Ok(resources) => resources,
            Err(error) => {
                return match lease
                    .close_until(
                        tokio::time::Instant::now() + Duration::from_secs(5),
                        "端口转发启动失败",
                    )
                    .await
                {
                    Ok(()) => Err(error),
                    Err(close_error) => Err(error.with_source(close_error)),
                };
            }
        };
        Ok(Arc::new(TokioPortForwardHandle::new(
            actual_bind,
            runtime_cancel,
            shutdown_deadline,
            task,
            failure,
        )))
    }
}

struct TokioPortForwardHandle {
    actual_bind: ForwardEndpoint,
    cancel: CancellationToken,
    shutdown_deadline: tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
    task: tokio::sync::Mutex<Option<JoinHandle<AppResult<()>>>>,
    failure: tokio::sync::watch::Receiver<Option<PublicErrorCode>>,
}

impl TokioPortForwardHandle {
    /// The resource handle has a single background task; repeated closes will still share the same join result and will not re-create the listening port.
    fn new(
        actual_bind: ForwardEndpoint,
        cancel: CancellationToken,
        shutdown_deadline: tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
        task: JoinHandle<AppResult<()>>,
        failure: tokio::sync::watch::Receiver<Option<PublicErrorCode>>,
    ) -> Self {
        Self {
            actual_bind,
            cancel,
            shutdown_deadline,
            task: tokio::sync::Mutex::new(Some(task)),
            failure,
        }
    }
}

#[async_trait]
impl PortForwardRuntimeHandle for TokioPortForwardHandle {
    /// Returns the actual bind endpoint confirmed by either the local machine or a remote server. It does not directly send back the request configuration.
    fn actual_bind(&self) -> ForwardEndpoint {
        self.actual_bind.clone()
    }

    /// The main loop of the listener is bound to a separate cancel token by handle during creation. The failure code is injected by the monitoring task.
    fn subscribe_failure(&self) -> tokio::sync::watch::Receiver<Option<PublicErrorCode>> {
        self.failure.clone()
    }

    /// Cancel the main loop with a unified absolute deadline, and wait for the cleanup of listeners, active channels, and SSH leases to complete.
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.shutdown_deadline.send_replace(Some(deadline));
        self.cancel.cancel();
        let Some(mut task) = self.task.lock().await.take() else {
            return Ok(());
        };
        match timeout_at(deadline, &mut task).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(AppError::infrastructure_with_source(
                "端口转发任务异常结束",
                error,
            )),
            Err(error) => {
                *self.task.lock().await = Some(task);
                Err(AppError::infrastructure_with_source(
                    "端口转发资源释放超时",
                    error,
                ))
            }
        }
    }
}

/// Use a separate watcher channel to map the reasons for exiting the underlying tasks to standardized error codes.
fn monitored_task<F>(
    cancel: CancellationToken,
    failure: tokio::sync::watch::Sender<Option<PublicErrorCode>>,
    operation: F,
) -> JoinHandle<AppResult<()>>
where
    F: std::future::Future<Output = AppResult<()>> + Send + 'static,
{
    tokio::spawn(async move {
        let result = operation.await;
        if result.is_err() && !cancel.is_cancelled() {
            let _ = failure.send(Some(PublicErrorCode::Infrastructure));
        }
        result
    })
}

/// The local listener processes fixed-target or SOCKS5 requests, and all accepted connections are reclaimed when the system shuts down.
fn spawn_local_forward(
    listener: TcpListener,
    lease: RemoteConnectionLease,
    config: PortForwardConfig,
    parent_cancel: CancellationToken,
    shutdown_deadline: tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
) -> (
    JoinHandle<AppResult<()>>,
    tokio::sync::watch::Receiver<Option<PublicErrorCode>>,
) {
    let cancel = parent_cancel;
    let (failure_tx, failure_rx) = tokio::sync::watch::channel(None);
    let operation_cancel = cancel.clone();
    let task = monitored_task(cancel, failure_tx, async move {
        let destination = config.destination;
        let dynamic = config.kind == ForwardKind::Dynamic;
        run_local_listener(
            listener,
            lease,
            destination,
            dynamic,
            operation_cancel,
            shutdown_deadline,
        )
        .await
    });
    (task, failure_rx)
}

/// The SSH remote listener receives new forwarded-tcpip channels. The destination of these channels is determined by configuration settings or SOCKS5 requests.
fn spawn_remote_forward(
    listener: RemoteForwardHandle,
    lease: RemoteConnectionLease,
    config: PortForwardConfig,
    parent_cancel: CancellationToken,
    shutdown_deadline: tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
) -> (
    JoinHandle<AppResult<()>>,
    tokio::sync::watch::Receiver<Option<PublicErrorCode>>,
) {
    let cancel = parent_cancel;
    let (failure_tx, failure_rx) = tokio::sync::watch::channel(None);
    let operation_cancel = cancel.clone();
    let task = monitored_task(cancel, failure_tx, async move {
        let destination = config.destination;
        let dynamic = config.kind == ForwardKind::RemoteDynamic;
        run_remote_listener(
            listener,
            lease,
            destination,
            dynamic,
            operation_cancel,
            shutdown_deadline,
        )
        .await
    });
    (task, failure_rx)
}

/// This machine’s SOCKS service passes the target connections directly to the SSH exit point. If one connection fails, other connections will continue to be forwarded smoothly.
///
/// @author kongweiguang
async fn run_local_listener(
    listener: TcpListener,
    lease: RemoteConnectionLease,
    destination: Option<ForwardEndpoint>,
    dynamic: bool,
    cancel: CancellationToken,
    shutdown_deadline: tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
) -> AppResult<()> {
    let mut clients = JoinSet::new();
    let clients_cancel = cancel.child_token();
    let result = loop {
        tokio::select! {
            _ = cancel.cancelled() => break Ok(()),
            Some(_) = clients.join_next(), if !clients.is_empty() => {},
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                let lease = lease.clone();
                let destination = destination.clone();
                let client_cancel = clients_cancel.child_token();
                clients.spawn(async move {
                    let result = match (dynamic, destination) {
                        (true, _) => {
                            proxy_socks(socket, client_cancel, move |destination, cancel| async move {
                                open_tunnel(&lease, &destination, &cancel).await
                            }).await
                        },
                        (false, Some(destination)) => {
                            proxy_fixed_tcp(socket, lease, destination, client_cancel).await
                        }
                        (false, None) => Err(AppError::invalid("固定转发缺少目标端点")),
                    };
                    if let Err(error) = result {
                        tracing::debug!(error_code = error.public_code().as_str(), "单个本机端口转发连接结束");
                    }
                });
                }
                Err(error) => break Err(AppError::infrastructure_with_source("本机转发监听器失败", error)),
            }
        }
    };
    if result.is_err() {
        clients_cancel.cancel();
    }
    let deadline = current_shutdown_deadline(shutdown_deadline);
    let clients_result = join_clients_until(&mut clients, deadline).await;
    let lease_result = lease.close_until(deadline, "本机端口转发已停止").await;
    combine_cleanup(combine_cleanup(result, clients_result), lease_result)
}

/// Receives connections forwarded by the SSH server, and bridges these connections to a fixed local target or a SOCKS5 dynamic target.
///
/// The target connection and domain name resolution for SOCKS must remain on this machine. The
/// `None` of the listener may also be canceled or unexpectedly closed. It is necessary to handle it
/// separately based on the parent token, to avoid mislabeling a normal stop as a failure.
///
/// @author kongweiguang
async fn run_remote_listener(
    mut listener: RemoteForwardHandle,
    lease: RemoteConnectionLease,
    destination: Option<ForwardEndpoint>,
    dynamic: bool,
    cancel: CancellationToken,
    shutdown_deadline: tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
) -> AppResult<()> {
    let mut clients = JoinSet::new();
    let clients_cancel = cancel.child_token();
    let result = loop {
        tokio::select! {
            _ = cancel.cancelled() => break Ok(()),
            Some(_) = clients.join_next(), if !clients.is_empty() => {},
            accepted = listener.accept(cancel.child_token()) => match accepted {
                Ok(Some(channel)) => {
                    let destination = destination.clone();
                    let client_cancel = clients_cancel.child_token();
                    clients.spawn(async move {
                        let result = match (dynamic, destination) {
                            (true, _) => {
                                proxy_socks(channel, client_cancel, move |destination, _| async move {
                                    TcpStream::connect((destination.host.as_str(), destination.port.get()))
                                        .await
                                        .map_err(|error| AppError::infrastructure_with_source("本机 SOCKS5 目标连接失败", error))
                                }).await
                            },
                            (false, Some(destination)) => {
                                proxy_fixed_channel(channel, destination, client_cancel).await
                            }
                            (false, None) => Err(AppError::invalid("固定转发缺少目标端点")),
                        };
                        if let Err(error) = result {
                            tracing::debug!(error_code = error.public_code().as_str(), "单个 SSH 转发连接结束");
                        }
                    });
                }
                Ok(None) if cancel.is_cancelled() => break Ok(()),
                Ok(None) => break Err(AppError::infrastructure("SSH 远端转发 listener 意外结束")),
                Err(_) if cancel.is_cancelled() => break Ok(()),
                Err(error) => break Err(error),
            }
        }
    };
    if result.is_err() {
        clients_cancel.cancel();
    }
    let deadline = current_shutdown_deadline(shutdown_deadline);
    let close_result = match timeout_at(deadline, listener.close()).await {
        Ok(result) => result,
        Err(error) => Err(AppError::infrastructure_with_source(
            "SSH 远端转发 listener 撤销超过统一清理时限",
            error,
        )),
    };
    let clients_result = join_clients_until(&mut clients, deadline).await;
    let lease_result = lease.close_until(deadline, "远端端口转发已停止").await;
    combine_cleanup(
        combine_cleanup(combine_cleanup(result, close_result), clients_result),
        lease_result,
    )
}

/// Wait for all the accepted TCP/SSH channel tasks to be processed and canceled, and then closed automatically.
async fn join_clients(clients: &mut JoinSet<()>) -> AppResult<()> {
    let mut result = Ok(());
    while let Some(joined) = clients.join_next().await {
        if let Err(error) = joined {
            result = combine_cleanup(
                result,
                Err(AppError::infrastructure_with_source(
                    "端口转发连接任务未能正常退出",
                    error,
                )),
            );
        }
    }
    result
}

/// Let the current cleanup process use the absolute deadline set by handle for writing; even in case of exceptions, there is a fixed budget.
fn current_shutdown_deadline(
    deadline: tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
) -> tokio::time::Instant {
    deadline
        .borrow()
        .as_ref()
        .copied()
        .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(5))
}

/// Wait for the accepted clients within the specified time limit. If the timeout occurs, the process will be terminated explicitly, and the JoinSet will be drained. No tasks will be abandoned.
async fn join_clients_until(
    clients: &mut JoinSet<()>,
    deadline: tokio::time::Instant,
) -> AppResult<()> {
    match timeout_at(deadline, join_clients(clients)).await {
        Ok(result) => result,
        Err(error) => {
            clients.abort_all();
            let joined = join_clients(clients).await;
            let timeout = Err(AppError::infrastructure_with_source(
                "端口转发活动连接超过统一清理时限",
                error,
            ));
            combine_cleanup(timeout, joined)
        }
    }
}

/// Disable both error streams on both sides. When using independent SSH leases, keep two copies of evidence: one for failed operations, and another for cleanup failures.
fn combine_cleanup<T>(result: AppResult<T>, cleanup: AppResult<()>) -> AppResult<T> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Err(error), Err(cleanup_error)) => Err(error.with_source(cleanup_error)),
    }
}

/// The local TCP client connects to the target via SSH direct-tcpip. The entire data stream is transmitted without caching it at the application layer.
async fn proxy_fixed_tcp(
    mut socket: TcpStream,
    lease: RemoteConnectionLease,
    destination: ForwardEndpoint,
    cancel: CancellationToken,
) -> AppResult<()> {
    let mut tunnel = open_tunnel(&lease, &destination, &cancel).await?;
    bridge(&mut socket, &mut tunnel, cancel).await
}

/// The SSH forwarded-tcpip channel connects to a fixed local target. The connection process is also subject to cancellation and time limits, to avoid leaving any connection tasks unresolved after the connection is terminated.
///
/// @author kongweiguang
async fn proxy_fixed_channel(
    mut channel: TunnelChannelHandle,
    destination: ForwardEndpoint,
    cancel: CancellationToken,
) -> AppResult<()> {
    let connection = TcpStream::connect((destination.host.as_str(), destination.port.get()));
    let mut socket = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("转发目标连接已取消")),
        result = tokio::time::timeout(SOCKS5_CONNECT_TIMEOUT, connection) => match result {
            Ok(Ok(socket)) => socket,
            Ok(Err(error)) => return Err(AppError::infrastructure_with_source("转发目标连接失败", error)),
            Err(_) => return Err(AppError::timeout("转发目标连接")),
        },
    };
    bridge(&mut channel, &mut socket, cancel).await
}

/// It uses unauthenticated CONNECT negotiation, but the caller chooses the connection endpoint to
/// ensure that the domain name is resolved on the corresponding endpoint. Both connection and
/// handshake processes are governed by the same cancellation token and independent time limits. If
/// there is a failure, the actual result is returned to the SOCKS client.
///
/// @author kongweiguang
async fn proxy_socks<S, F, Fut, T>(
    incoming: S,
    cancel: CancellationToken,
    connect: F,
) -> AppResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(ForwardEndpoint, CancellationToken) -> Fut,
    Fut: std::future::Future<Output = AppResult<T>>,
    T: AsyncRead + AsyncWrite + Unpin,
{
    let negotiation = tokio::time::timeout(SOCKS5_HANDSHAKE_TIMEOUT, async {
        let protocol = Socks5ServerProtocol::accept_no_auth(incoming)
            .await
            .map_err(|error| AppError::infrastructure_with_source("SOCKS5 握手失败", error))?;
        protocol
            .read_command()
            .await
            .map_err(|error| AppError::infrastructure_with_source("SOCKS5 请求解析失败", error))
    });
    let (protocol, command, target) = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("SOCKS5 握手已取消")),
        result = negotiation => match result {
            Ok(Ok(parsed)) => parsed,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(AppError::timeout("SOCKS5 握手")),
        }
    };

    if command != Socks5Command::TCPConnect {
        protocol
            .reply_error(&ReplyError::CommandNotSupported)
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("SOCKS5 拒绝不支持的命令失败", error)
            })?;
        return Err(AppError::unsupported("SOCKS5 仅支持 CONNECT"));
    }

    let destination = match socks_target_endpoint(target) {
        Ok(destination) => destination,
        Err(error) => {
            protocol
                .reply_error(&ReplyError::AddressTypeNotSupported)
                .await
                .map_err(|reply_error| {
                    AppError::infrastructure_with_source("SOCKS5 返回目标错误失败", reply_error)
                })?;
            return Err(error);
        }
    };

    let mut tunnel = tokio::select! {
        _ = cancel.cancelled() => {
            protocol.reply_error(&ReplyError::GeneralFailure).await.map_err(|error| {
                AppError::infrastructure_with_source("SOCKS5 返回取消状态失败", error)
            })?;
            return Err(AppError::cancelled("SOCKS5 目标连接已取消"));
        },
        result = tokio::time::timeout(SOCKS5_CONNECT_TIMEOUT, connect(destination, cancel.clone())) => {
            match result {
                Ok(Ok(tunnel)) => tunnel,
                Ok(Err(error)) => {
                    protocol.reply_error(&ReplyError::GeneralFailure).await.map_err(|reply_error| {
                        AppError::infrastructure_with_source("SOCKS5 返回连接失败状态失败", reply_error)
                    })?;
                    return Err(error);
                }
                Err(_) => {
                    protocol.reply_error(&ReplyError::ConnectionTimeout).await.map_err(|error| {
                        AppError::infrastructure_with_source("SOCKS5 返回超时状态失败", error)
                    })?;
                    return Err(AppError::timeout("SOCKS5 目标连接"));
                }
            }
        }
    };
    let mut incoming = protocol
        .reply_success(SocketAddr::from(([0, 0, 0, 0], 0)))
        .await
        .map_err(|error| AppError::infrastructure_with_source("SOCKS5 返回成功状态失败", error))?;
    bridge(&mut incoming, &mut tunnel, cancel).await
}

/// Keep the SOCKS domain name active until the connection is established. This ensures that both the local machine and the SSH side are able to resolve the domain name correctly.
///
/// @author kongweiguang
fn socks_target_endpoint(target: TargetAddr) -> AppResult<ForwardEndpoint> {
    let (host, port) = match target {
        TargetAddr::Ip(address) => (address.ip().to_string(), address.port()),
        TargetAddr::Domain(domain, port) => (domain, port),
    };
    ForwardEndpoint::new(host, port).map_err(|_| AppError::invalid("SOCKS5 目标端点无效"))
}

/// By configuring the host/port, a separate SSH direct-tcpip channel can be established.
async fn open_tunnel(
    lease: &RemoteConnectionLease,
    destination: &ForwardEndpoint,
    cancel: &CancellationToken,
) -> AppResult<TunnelChannelHandle> {
    lease
        .open_tunnel(
            TunnelRequest {
                destination: TunnelEndpoint {
                    host: destination.host.clone(),
                    port: destination.port.get(),
                },
            },
            cancel.clone(),
        )
        .await
}

/// Use a bounded Tokio to establish a bidirectional connection between two streams; close the current data channel if either side encounters an EOF.
async fn bridge<A, B>(left: &mut A, right: &mut B, cancel: CancellationToken) -> AppResult<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let copy_result = tokio::select! {
        result = copy_bidirectional(left, right) => result
            .map(|_| ())
            .map_err(io_failure),
        _ = cancel.cancelled() => Ok(()),
    };
    let (left_close, right_close) = tokio::join!(left.shutdown(), right.shutdown());
    let left_close = left_close.map_err(io_failure);
    let right_close = right_close.map_err(io_failure);
    combine_cleanup(combine_cleanup(copy_result, left_close), right_close)
}

/// It accepts local connections concurrently, and aborts/await all sub-tasks when the process exits, thereby preventing connection leaks.
fn endpoint_from_socket(address: SocketAddr) -> AppResult<ForwardEndpoint> {
    ForwardEndpoint::new(address.ip().to_string(), address.port())
        .map_err(|_| AppError::infrastructure("操作系统返回的本机绑定端点无效"))
}

/// Socket IO errors are kept as internal sources, while IPC/MCP only receives fixed security messages.
fn io_failure(error: std::io::Error) -> AppError {
    AppError::infrastructure_with_source("端口转发数据通道失败", error)
}
