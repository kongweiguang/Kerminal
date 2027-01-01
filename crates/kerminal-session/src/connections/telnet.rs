//! The Telnet TCP transport supports adaptation to the RFC 854 protocol.
//!
//! @author kongweiguang

use std::time::Duration;

use async_trait::async_trait;
use justelnet_core::{Core, Event, OptionPolicy};
use kerminal_application::{
    AppError, AppResult,
    sessions::{
        SessionTransport, SessionTransportControl, SessionTransportFactory,
        SessionTransportOpenError,
    },
};
use kerminal_domain::sessions::{
    SessionExitStatus, SessionTarget, TelnetSessionTarget, TerminalSize,
};
use tokio::{
    io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, tcp::OwnedWriteHalf},
    sync::{Mutex, watch},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const TELNET_READ_BUFFER_BYTES: usize = 16 * 1024;

/// The timeout of the Telnet connection and the session buffer budget are explicitly configured by the composition root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TelnetRuntimeConfig {
    pub connect_timeout: Duration,
    pub channel_buffer_bytes: usize,
}

impl Default for TelnetRuntimeConfig {
    /// Establish a bounded wait for the connection, and control the backpressure of the terminal using a fixed-size duplex channel.
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            channel_buffer_bytes: 256 * 1024,
        }
    }
}

/// Use Tokio TCP and Sans-IO Telnet core to establish independent remote sessions.
pub struct TelnetSessionTransportFactory {
    config: TelnetRuntimeConfig,
}

impl TelnetSessionTransportFactory {
    /// During the construction phase, invalid resource budgets are rejected to prevent any connection from having to handle the same error repeatedly.
    pub fn new(config: TelnetRuntimeConfig) -> AppResult<Self> {
        if config.connect_timeout.is_zero() {
            return Err(AppError::invalid("Telnet 连接超时必须大于零"));
        }
        if config.channel_buffer_bytes == 0 {
            return Err(AppError::invalid("Telnet 通道缓冲容量必须大于零"));
        }
        Ok(Self { config })
    }
}

#[async_trait]
impl SessionTransportFactory for TelnetSessionTransportFactory {
    /// The cancel operation only applies to this connection. After a successful return, the connection becomes owned solely by SessionTransportControl.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        size: TerminalSize,
        cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let SessionTarget::Telnet(target) = target else {
            return Err(AppError::invalid("Telnet transport 收到了非 Telnet 目标").into());
        };
        validate_telnet_target(target)?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("Telnet 连接已取消").into());
        }

        let address = (target.host.as_str(), target.port);
        let stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::cancelled("Telnet 连接已取消").into()),
            result = timeout(self.config.connect_timeout, TcpStream::connect(address)) => {
                match result {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => {
                        return Err(AppError::infrastructure_with_source("Telnet TCP 连接失败", error).into());
                    }
                    Err(_) => return Err(AppError::timeout("Telnet connect").into()),
                }
            }
        };
        if cancel.is_cancelled() {
            drop(stream);
            return Err(AppError::cancelled("Telnet 连接已取消").into());
        }
        Ok(make_telnet_transport(
            stream,
            size,
            self.config.channel_buffer_bytes,
        ))
    }
}

/// Reject any spaces or control characters that cannot be represented as part of a safe socket target. Do not include raw input in error messages.
///
/// @author kongweiguang
fn validate_telnet_target(target: &TelnetSessionTarget) -> AppResult<()> {
    if target.host.trim().is_empty()
        || target
            .host
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(AppError::invalid("Telnet 主机地址无效"));
    }
    if target.port == 0 {
        return Err(AppError::invalid("Telnet 端口必须大于零"));
    }
    Ok(())
}

/// Connect the owned stream of GPUI/terminals to TCP actors, and provide idempotent control for resizing/closure operations.
///
/// @author kongweiguang
fn make_telnet_transport(
    stream: TcpStream,
    initial_size: TerminalSize,
    channel_buffer_bytes: usize,
) -> SessionTransport {
    let (terminal, bridge) = io::duplex(channel_buffer_bytes);
    let (reader, writer) = io::split(terminal);
    let (mut bridge_reader, mut bridge_writer) = io::split(bridge);
    let (size_sender, size_receiver) = watch::channel(initial_size);
    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        run_telnet_actor(
            stream,
            &mut bridge_reader,
            &mut bridge_writer,
            size_receiver,
            task_cancellation,
            initial_size,
        )
        .await
    });
    let control = TelnetSessionTransportControl {
        cancellation,
        size_sender,
        state: Mutex::new(TelnetControlState {
            task: Some(task),
            finished: None,
        }),
    };
    SessionTransport::new(reader, writer, control)
}

/// In a single task, it serializes the processing of terminal inputs, TCP outputs, Telnet negotiations, and window size updates.
async fn run_telnet_actor(
    stream: TcpStream,
    bridge_reader: &mut (impl AsyncRead + Unpin),
    bridge_writer: &mut (impl AsyncWrite + Unpin),
    mut size_receiver: watch::Receiver<TerminalSize>,
    cancellation: CancellationToken,
    initial_size: TerminalSize,
) -> AppResult<SessionExitStatus> {
    let (mut socket_reader, mut socket_writer) = stream.into_split();
    let mut protocol = TelnetProtocol::new(initial_size);
    if !write_protocol_output(&mut socket_writer, protocol.take_transmit(), &cancellation).await? {
        return Ok(closed_status());
    }

    let mut socket_buffer = [0_u8; TELNET_READ_BUFFER_BYTES];
    let mut input_buffer = [0_u8; TELNET_READ_BUFFER_BYTES];
    let mut input_closed = false;
    loop {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let _ = socket_writer.shutdown().await;
                let _ = bridge_writer.shutdown().await;
                return Ok(closed_status());
            }
            changed = size_receiver.changed() => {
                if changed.is_err() {
                    return Err(AppError::infrastructure("Telnet resize channel 已提前关闭"));
                }
                let size = *size_receiver.borrow_and_update();
                protocol.set_window_size(size);
                if !write_protocol_output(&mut socket_writer, protocol.take_transmit(), &cancellation).await? {
                    return Ok(closed_status());
                }
            }
            result = socket_reader.read(&mut socket_buffer) => {
                let count = result.map_err(|error| {
                    AppError::infrastructure_with_source("Telnet TCP 读取失败", error)
                })?;
                if count == 0 {
                    let _ = bridge_writer.shutdown().await;
                    return Ok(peer_closed_status());
                }
                let terminal_data = protocol.receive(&socket_buffer[..count]);
                if !write_terminal_output(bridge_writer, &terminal_data, &cancellation).await? {
                    return Ok(closed_status());
                }
                if !write_protocol_output(&mut socket_writer, protocol.take_transmit(), &cancellation).await? {
                    return Ok(closed_status());
                }
            }
            result = bridge_reader.read(&mut input_buffer), if !input_closed => {
                let count = result.map_err(|error| {
                    AppError::infrastructure_with_source("Telnet 终端输入读取失败", error)
                })?;
                if count == 0 {
                    // When the input is disabled, only TCP FIN packets are sent. The remaining data from the remote end continues to be transmitted to the terminal reader.
                    socket_writer.shutdown().await.map_err(|error| {
                        AppError::infrastructure_with_source("Telnet TCP 输入半关闭失败", error)
                    })?;
                    input_closed = true;
                } else {
                    protocol.send_data(&input_buffer[..count]);
                    if !write_protocol_output(&mut socket_writer, protocol.take_transmit(), &cancellation).await? {
                        return Ok(closed_status());
                    }
                }
            }
        }
    }
}

/// Write the application data generated by the parser into the SessionService reader in a bounded manner.
async fn write_terminal_output(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    cancellation: &CancellationToken,
) -> AppResult<bool> {
    if bytes.is_empty() {
        return Ok(true);
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Ok(false),
        result = writer.write_all(bytes) => result
            .map(|()| true)
            .map_err(|error| AppError::infrastructure_with_source("Telnet 终端输出写入失败", error)),
    }
}

/// Only the limited Telnet bytes that are already queued in the Core are sent. Canceling this will interrupt the write operations of sockets that are under backpressure.
async fn write_protocol_output(
    writer: &mut OwnedWriteHalf,
    bytes: Vec<u8>,
    cancellation: &CancellationToken,
) -> AppResult<bool> {
    if bytes.is_empty() {
        return Ok(true);
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Ok(false),
        result = writer.write_all(&bytes) => result
            .map(|()| true)
            .map_err(|error| AppError::infrastructure_with_source("Telnet TCP 写入失败", error)),
    }
}

/// A protocol layer that is invisible to end users: All original data bytes are processed and encoded by the robust Sans-IO Core framework.
struct TelnetProtocol {
    core: Core,
}

impl TelnetProtocol {
    /// It specifies the xterm terminal type, and ensures that the initial NAWS matches the currently displayed grid layout.
    fn new(size: TerminalSize) -> Self {
        let policy = OptionPolicy::builder()
            .terminal_types(["xterm-256color", "xterm"])
            .window_size(size.columns(), size.rows())
            .build();
        Self {
            core: Core::with_policy(policy),
        }
    }

    /// Any number of TCP packets can be sent to the persistent parser for processing. The data events are then delivered to the terminal in sequence.
    fn receive(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.core.receive(bytes);
        let mut terminal_data = Vec::new();
        while let Some(event) = self.core.poll_event() {
            if let Event::Data(data) = event {
                terminal_data.extend_from_slice(&data);
            }
        }
        terminal_data
    }

    /// Submit CR/NUL, BINARY, and IAC escape rules to Sans-IO Core for processing.
    fn send_data(&mut self, bytes: &[u8]) {
        self.core.send_data(bytes);
    }

    /// Record changes in split pane size; Core sends updates to peers only when NAWS has completed the negotiation.
    fn set_window_size(&mut self, size: TerminalSize) {
        self.core.set_window_size(size.columns(), size.rows());
    }

    /// Remove the wire bytes generated during this round of negotiations, as well as those generated by NAWS or user inputs. This helps to avoid sharing an unbounded sending queue.
    fn take_transmit(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.core.poll_transmit(&mut bytes);
        bytes
    }
}

/// It serves as the only entry point for controlling Telnet sessions. Both the closure of sessions and querying their status are processed through the same mechanism.
struct TelnetSessionTransportControl {
    cancellation: CancellationToken,
    size_sender: watch::Sender<TerminalSize>,
    state: Mutex<TelnetControlState>,
}

/// Save the tasks that have not been completed, as well as the results of the first exit attempt. This ensures that the `close/wait_exit` function can be called again and again.
struct TelnetControlState {
    task: Option<JoinHandle<AppResult<SessionExitStatus>>>,
    finished: Option<AppResult<SessionExitStatus>>,
}

#[async_trait]
impl SessionTransportControl for TelnetSessionTransportControl {
    /// The latest grid data is written to the watch list, preventing any network operations from being performed by the UI thread.
    async fn resize(&self, size: TerminalSize) -> AppResult<()> {
        if self.cancellation.is_cancelled() || self.size_sender.is_closed() {
            return Err(AppError::conflict("Telnet 会话已关闭"));
        }
        self.size_sender
            .send(size)
            .map_err(|_| AppError::conflict("Telnet 会话已关闭"))
    }

    /// Cancel the actor using a unified deadline set by the caller; retain the JoinHandle after the timeout occurs to avoid losing ownership of TCP cleanup.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.cancellation.cancel();
        self.finish_until(Some(deadline)).await.map(|_| ())
    }

    /// Waiting for a stable exit signal, either a remote FIN signal or an explicit shutdown request.
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        self.finish().await
    }
}

impl TelnetSessionTransportControl {
    /// Cache the final state of the actor. Repeatedly performing wait/close operations will still yield the same result, and the first I/O error encountered will remain intact.
    async fn finish(&self) -> AppResult<SessionExitStatus> {
        self.finish_until(None).await
    }

    /// Use an absolute deadline to obtain the actor's status and wait for it to exit. If the timeout occurs, save the task so that it can be reconnected later.
    ///
    /// @author kongweiguang
    async fn finish_until(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> AppResult<SessionExitStatus> {
        let mut state = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, self.state.lock())
                .await
                .map_err(|_| AppError::timeout("Telnet 关闭等待状态锁"))?,
            None => self.state.lock().await,
        };
        if let Some(result) = &state.finished {
            return result.clone();
        }
        let Some(mut task) = state.task.take() else {
            let result = Err(AppError::infrastructure("Telnet actor 缺少退出结果"));
            state.finished = Some(result.clone());
            return result;
        };
        let joined = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(joined) => joined,
                Err(_) => {
                    state.task = Some(task);
                    return Err(AppError::timeout("Telnet TCP transport 释放"));
                }
            },
            None => task.await,
        };
        let result = match joined {
            Ok(result) => result,
            Err(error) => Err(AppError::infrastructure_with_source(
                "Telnet actor 异常退出",
                error,
            )),
        };
        state.finished = Some(result.clone());
        result
    }
}

/// Use fixed states to indicate local active shutdown, so as not to disguise cancellations of requests as remote failures.
fn closed_status() -> SessionExitStatus {
    SessionExitStatus {
        code: None,
        signal: Some("telnet session closed".to_owned()),
        success: true,
    }
}

/// Using a fixed status to indicate that the peer has sent a FIN message. This is useful for displaying information about sources that are closed, while still keeping their addresses confidential.
fn peer_closed_status() -> SessionExitStatus {
    SessionExitStatus {
        code: None,
        signal: Some("telnet peer closed".to_owned()),
        success: true,
    }
}

#[cfg(test)]
#[path = "../../tests/support/telnet_protocol.rs"]
mod tests;
