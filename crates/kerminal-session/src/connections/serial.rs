//! Tokio Serial Transport and Serial Device Directory Adapter.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    future::poll_fn,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{SerialPortDescriptor, SerialPortRepository},
    sessions::{
        SerialDebugControl, SerialDebugRegistry, SerialDebugSnapshot, SessionOpenCleanupOwner,
        SessionTransport, SessionTransportControl, SessionTransportFactory,
        SessionTransportOpenError,
    },
};
use kerminal_domain::{
    identity::SessionId,
    sessions::{
        SerialDataBits, SerialDisplayOptions, SerialFlowControl, SerialLineControl,
        SerialLineEnding, SerialParity, SerialSessionTarget, SerialStopBits, SessionExitStatus,
        SessionTarget, TerminalSize,
    },
};
use tokio::{
    io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_serial::{
    DataBits, FlowControl, Parity, SerialPort, SerialPortBuilderExt, SerialStream, StopBits,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Parses data by byte rather than Unicode characters. This ensures that invalid characters and unpaired half-bytes are silently skipped over.
pub fn parse_hex_payload(input: &str) -> AppResult<Vec<u8>> {
    parse_hex_payload_bounded(input, usize::MAX)
}

/// The sending interface imposes a maximum number of bytes during parsing. The number of separators is not limited, and no excess resources are allocated for handling such cases.
fn parse_hex_payload_bounded(input: &str, limit: usize) -> AppResult<Vec<u8>> {
    let mut result = Vec::new();
    for token in input
        .as_bytes()
        .split(|byte| matches!(*byte, b' ' | b'\t' | b'\r' | b'\n' | b','))
    {
        if token.is_empty() {
            continue;
        }
        let digits = if token.starts_with(b"0x") || token.starts_with(b"0X") {
            &token[2..]
        } else {
            token
        };
        if digits.is_empty() || digits.len() % 2 != 0 {
            return Err(AppError::invalid("十六进制输入必须包含完整的字节"));
        }
        for &[high, low] in digits.as_chunks::<2>().0 {
            let high =
                hex_digit(high).ok_or_else(|| AppError::invalid("十六进制输入包含非法字符"))?;
            let low =
                hex_digit(low).ok_or_else(|| AppError::invalid("十六进制输入包含非法字符"))?;
            if result.len() >= limit {
                return Err(AppError::invalid("十六进制输入超过串口缓冲容量"));
            }
            result.push((high << 4) | low);
        }
    }
    Ok(result)
}

/// Only ASCII hexadecimal numbers are accepted. This helps prevent misinterpretation of serial data due to differences in regional settings.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The hexadecimal columns are aligned precisely, and any non-printable bytes are escaped. The terminal can directly process each line as CRLF-separated data.
pub fn format_hex_dump(bytes: &[u8], timestamp: Option<&str>) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut result = Vec::new();
    for chunk in bytes.chunks(16) {
        if let Some(timestamp) = timestamp {
            result.push(b'[');
            result.extend_from_slice(timestamp.as_bytes());
            result.extend_from_slice(b"] ");
        }
        for index in 0..16 {
            if index == 8 {
                result.push(b' ');
            }
            if let Some(byte) = chunk.get(index) {
                result.push(HEX[usize::from(byte >> 4)]);
                result.push(HEX[usize::from(byte & 0x0f)]);
                result.push(b' ');
            } else {
                result.extend_from_slice(b"   ");
            }
        }
        result.extend_from_slice(b" |");
        for byte in chunk {
            result.push(if (0x20..=0x7e).contains(byte) {
                *byte
            } else {
                b'.'
            });
        }
        result.extend_from_slice(b"|\r\n");
    }
    result
}

/// Treat CRLF as a line break. All other CR or LF characters should be converted separately, so that the complete input segment can be reused.
pub fn apply_line_ending(bytes: &[u8], ending: SerialLineEnding) -> Vec<u8> {
    normalize_line_endings(bytes, ending, &mut false)
}

/// Using LF as the terminal newline delimiter; CR is used for cursor movement. Therefore, CRLF delimiters between files do not require any additional prefixes.
pub fn prepend_line_timestamps(bytes: &[u8], at_line_start: &mut bool, timestamp: &str) -> Vec<u8> {
    let mut result = Vec::new();
    for &byte in bytes {
        if *at_line_start {
            result.push(b'[');
            result.extend_from_slice(timestamp.as_bytes());
            result.extend_from_slice(b"] ");
            *at_line_start = false;
        }
        result.push(byte);
        if byte == b'\n' {
            *at_line_start = true;
        }
    }
    result
}

/// Keeping the cross-sheet CR state allows for immediate sending of individual responses, without the need to re-convert any subsequent LF messages.
fn normalize_line_endings(
    bytes: &[u8],
    ending: SerialLineEnding,
    previous_cr: &mut bool,
) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        if *previous_cr {
            *previous_cr = false;
            if byte == b'\n' {
                continue;
            }
        }
        if byte == b'\r' || byte == b'\n' {
            match ending {
                SerialLineEnding::Lf => result.push(b'\n'),
                SerialLineEnding::Cr => result.push(b'\r'),
                SerialLineEnding::CrLf => result.extend_from_slice(b"\r\n"),
            }
            *previous_cr = byte == b'\r';
        } else {
            result.push(byte);
        }
    }
    result
}

/// DTR/RTS does not have a portable interface for reading output status; "None" indicates that this session has not successfully set up the line yet.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SerialLineControlState {
    pub dtr: Option<bool>,
    pub rts: Option<bool>,
}

/// It is a unique identifier for a device instance, as well as an entry point for commands. It is not equivalent to the SessionId at the application layer.
#[derive(Clone)]
pub struct SerialSessionControlHandle {
    id: Uuid,
    device: Arc<str>,
    commands: mpsc::Sender<SerialSendCommand>,
    line_commands: mpsc::Sender<SerialLineCommand>,
    display: watch::Sender<DisplayState>,
    alive: Arc<AtomicBool>,
    line_state: Arc<StdMutex<SerialLineControlState>>,
    cancellation: CancellationToken,
    buffer_capacity: usize,
}

impl SerialSessionControlHandle {
    /// Use a unique UUID to distinguish between reconnections or different transport instances of the same device.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Returns the original device name, which facilitates the installation of connections associated with the formula.
    pub fn device(&self) -> &str {
        &self.device
    }

    /// The setting will be notified to the actor immediately. Only when explicitly set for the first time will the line break conversion be enabled to maintain the default pass through state.
    pub fn set_display_options(&self, options: SerialDisplayOptions) -> AppResult<()> {
        self.update_display(options, true)
    }

    /// Restore all default values and the original row endings from when the session was initiated, allowing the debugging mode to be fully exited.
    pub fn reset_display_options(&self) -> AppResult<()> {
        self.update_display(SerialDisplayOptions::default(), false)
    }

    /// By default, the domain is set to LF, which is used for both pass through and explicit conversion. This flag allows the caller to distinguish between these two states of activation.
    pub fn is_line_ending_normalization_enabled(&self) -> bool {
        self.display.borrow().normalize_lines
    }

    /// Unify the inspection of the session lifecycle to prevent devices that are being shut down from accepting display settings again.
    fn update_display(
        &self,
        options: SerialDisplayOptions,
        normalize_lines: bool,
    ) -> AppResult<()> {
        if !self.alive.load(Ordering::Acquire) || self.cancellation.is_cancelled() {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        if self.display.receiver_count() == 0 {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        self.display.send_modify(|state| {
            if state.options.hex_send != options.hex_send {
                state.hex_generation = state.hex_generation.wrapping_add(1);
            }
            if state.normalize_lines != normalize_lines
                || state.options.line_ending != options.line_ending
            {
                state.line_generation = state.line_generation.wrapping_add(1);
            }
            state.options = options;
            state.normalize_lines = normalize_lines;
        });
        Ok(())
    }

    /// Retain the configurations selected by the caller, so that the last valid value can be read even after the session has ended.
    pub fn display_options(&self) -> SerialDisplayOptions {
        self.display.borrow().options.clone()
    }

    /// Wait for the actor to complete the operation on the unique device owner. If some operations are successful, the successful lines will not be disguised as rollbacks.
    pub async fn set_line_control(
        &self,
        control: SerialLineControl,
    ) -> AppResult<SerialLineControlState> {
        if self.cancellation.is_cancelled() {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        let (reply, response) = oneshot::channel();
        let request_cancel = CancellationToken::new();
        let _cancel_on_drop = request_cancel.clone().drop_guard();
        let command = SerialLineCommand {
            control,
            reply,
            request_cancel,
        };
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(AppError::conflict("串口会话已关闭")),
            result = self.line_commands.send(command) => {
                result.map_err(|_| AppError::conflict("串口会话已关闭"))?;
            }
        }
        response
            .await
            .map_err(|_| AppError::conflict("串口会话已关闭"))?
    }

    /// First, verify the entire input and limit the number of bytes to be queued. Then, wait for
    /// the driver to actually write the data, to avoid sending incorrect input parts. The results
    /// of canceling attempts at the same time as the initial write attempt may be unknown.
    /// Therefore, the caller must check the device before retrying. Any already started short
    /// writes will continue to be completed.
    pub async fn send_hex(&self, input: &str) -> AppResult<usize> {
        if self.cancellation.is_cancelled() {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        // First, reserve a limited number of queue slots, then allocate the decoding results. This prevents a large number of concurrent processors from having full buffers to store their results.
        let permit = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(AppError::conflict("串口会话已关闭")),
            result = self.commands.reserve() => {
                result.map_err(|_| AppError::conflict("串口会话已关闭"))?
            }
        };
        let bytes = parse_hex_payload_bounded(input, self.buffer_capacity)?;
        let (reply, response) = oneshot::channel();
        let request_cancel = CancellationToken::new();
        let _cancel_on_drop = request_cancel.clone().drop_guard();
        permit.send(SerialSendCommand {
            bytes,
            reply,
            request_cancel,
        });
        response
            .await
            .map_err(|_| AppError::conflict("串口会话已关闭"))?
    }
}

/// The lightweight directory that can be injected only stores active transports. Transports that are disabled or terminated due to errors will be removed from the registered leases.
#[derive(Clone, Default)]
pub struct SerialControlRegistry {
    entries: Arc<StdMutex<BTreeMap<Uuid, SerialSessionControlHandle>>>,
    bindings: Arc<StdMutex<BTreeMap<SessionId, (u64, Uuid)>>>,
}

impl SerialControlRegistry {
    /// Return the snapshot of the currently active instance. The caller does not need to hold a lock to access the session.
    pub fn sessions(&self) -> Vec<SerialSessionControlHandle> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Search precisely by transport UUID. Old identifiers that have been disconnected will not be matched with reconnection instances.
    pub fn get(&self, id: Uuid) -> Option<SerialSessionControlHandle> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .cloned()
    }

    /// The actual transport UUID and application generation are associated only after the session is published. Actors that have been disconnected cannot be re-registered.
    ///
    /// @author kongweiguang
    fn bind(&self, session_id: &SessionId, generation: u64, id: Uuid) {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries.get(&id).is_some_and(|handle| {
            handle.alive.load(Ordering::Acquire) && !handle.cancellation.is_cancelled()
        }) {
            self.bindings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(session_id.clone(), (generation, id));
        }
    }

    /// Register a lease that lasts as long as the device owner’s lifespan, to avoid leaving any operational old handles in case of cancellation or panic.
    fn register(
        &self,
        device: String,
        buffer_capacity: usize,
        cancellation: CancellationToken,
    ) -> (
        SerialRegistration,
        mpsc::Receiver<SerialSendCommand>,
        mpsc::Receiver<SerialLineCommand>,
        watch::Receiver<DisplayState>,
    ) {
        let id = Uuid::new_v4();
        let alive = Arc::new(AtomicBool::new(true));
        let line_state = Arc::new(StdMutex::new(SerialLineControlState::default()));
        let (commands, receiver) = mpsc::channel(16);
        let (line_commands, line_receiver) = mpsc::channel(16);
        let (display, display_receiver) = watch::channel(DisplayState::default());
        let handle = SerialSessionControlHandle {
            id,
            device: Arc::from(device),
            commands,
            line_commands,
            display,
            alive: Arc::clone(&alive),
            line_state: Arc::clone(&line_state),
            cancellation,
            buffer_capacity,
        };
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, handle);
        (
            SerialRegistration {
                registry: self.clone(),
                id,
                alive,
                line_state,
            },
            receiver,
            line_receiver,
            display_receiver,
        )
    }
}

/// When the actor exits, the old handle is first disabled, then the directory entry is removed, and any exceptions or task cancellation paths are overwritten.
struct SerialRegistration {
    registry: SerialControlRegistry,
    id: Uuid,
    alive: Arc<AtomicBool>,
    line_state: Arc<StdMutex<SerialLineControlState>>,
}

impl Drop for SerialRegistration {
    /// The lease agreement includes a mechanism for canceling leases, preventing any premature returns or situations where resources need to be cleaned up in a hurry.
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.registry
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
        self.registry
            .bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, (_, bound_id)| *bound_id != self.id);
    }
}

/// The public application port only returns active instances from the same session generation. The UUID after reconnection will not be obtained by the previous caller.
impl SerialDebugRegistry for SerialControlRegistry {
    /// First, find the fixed UUID, then check whether the handle is still valid. Any concurrent cancellation will cause the returned handle to refuse writing by itself.
    ///
    /// @author kongweiguang
    fn for_session(
        &self,
        session_id: &SessionId,
        session_generation: u64,
    ) -> Option<Arc<dyn SerialDebugControl>> {
        let (generation, id) = *self
            .bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)?;
        if generation != session_generation {
            return None;
        }
        let handle = self.get(id)?;
        (handle.alive.load(Ordering::Acquire) && !handle.cancellation.is_cancelled())
            .then(|| Arc::new(handle) as Arc<dyn SerialDebugControl>)
    }
}

#[async_trait]
impl SerialDebugControl for SerialSessionControlHandle {
    /// All fields refer to the confirmation status of the current actor; handles that are closed cannot report operable snapshots.
    ///
    /// @author kongweiguang
    fn snapshot(&self) -> AppResult<SerialDebugSnapshot> {
        if !self.alive.load(Ordering::Acquire) || self.cancellation.is_cancelled() {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        let lines = *self
            .line_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(SerialDebugSnapshot {
            display: self.display_options(),
            dtr: lines.dtr,
            rts: lines.rts,
        })
    }

    /// The shared display status is received through the watch channel of the original transport and cannot be forwarded to subsequent serial port instances.
    ///
    /// @author kongweiguang
    fn update_display(&self, options: SerialDisplayOptions) -> AppResult<()> {
        self.set_display_options(options)
    }

    /// Utilize the bounded queues and device write receipts from the original instance.
    ///
    /// @author kongweiguang
    async fn send_hex(&self, text: &str) -> AppResult<usize> {
        SerialSessionControlHandle::send_hex(self, text).await
    }

    /// Even after a failure, it is still possible to read some successfully processed routes through snapshots, thereby avoiding errors where error receipts are mistaken for rollbacks.
    ///
    /// @author kongweiguang
    async fn set_line_control(&self, control: SerialLineControl) -> AppResult<SerialDebugSnapshot> {
        SerialSessionControlHandle::set_line_control(self, control).await?;
        self.snapshot()
    }
}

/// Explicitly setting the values to be recorded separately from the default values in the domain, ensuring compatibility with both default LF and pass through constraints.
#[derive(Clone, Default)]
struct DisplayState {
    options: SerialDisplayOptions,
    normalize_lines: bool,
    hex_generation: u64,
    line_generation: u64,
}

/// Data transmission and line control are processed in separate queues. Line adjustments cannot be recorded by devices, resulting in backpressure issues.
struct SerialLineCommand {
    control: SerialLineControl,
    reply: oneshot::Sender<AppResult<SerialLineControlState>>,
    request_cancel: CancellationToken,
}

/// Decoding is only performed after reserving slots for the bounded queue, thereby preventing concurrent requests from accumulating indefinitely outside the queue.
struct SerialSendCommand {
    bytes: Vec<u8>,
    reply: oneshot::Sender<AppResult<usize>>,
    request_cancel: CancellationToken,
}

/// Serial bridge only uses a fixed-sized duplex buffer. The reverse copying process is affected by the read/write speed of the terminal, resulting in some backpressure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SerialRuntimeConfig {
    pub channel_buffer_bytes: usize,
}

impl Default for SerialRuntimeConfig {
    /// Limit the number of bytes queued for a single serial port session, to avoid unbounded data accumulation during disconnections or UI pauses.
    fn default() -> Self {
        Self {
            channel_buffer_bytes: 256 * 1024,
        }
    }
}

/// Map each line configuration for the domain serial port targets to corresponding settings in tokio-serial.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SerialSettings {
    baud_rate: u32,
    data_bits: DataBits,
    stop_bits: StopBits,
    parity: Parity,
    flow_control: FlowControl,
}

impl SerialSettings {
    /// Before turning on the device, verify the target configuration to prevent the driver from attempting to repair corrupted settings using implicit default values.
    fn from_target(target: &SerialSessionTarget) -> AppResult<Self> {
        if target.baud_rate < 300 || target.baud_rate > 4_000_000 {
            return Err(AppError::invalid("串口波特率必须在 300 到 4000000 之间"));
        }
        Ok(Self {
            baud_rate: target.baud_rate,
            data_bits: match target.data_bits {
                SerialDataBits::Five => DataBits::Five,
                SerialDataBits::Six => DataBits::Six,
                SerialDataBits::Seven => DataBits::Seven,
                SerialDataBits::Eight => DataBits::Eight,
            },
            stop_bits: match target.stop_bits {
                SerialStopBits::One => StopBits::One,
                SerialStopBits::Two => StopBits::Two,
            },
            parity: match target.parity {
                SerialParity::None => Parity::None,
                SerialParity::Even => Parity::Even,
                SerialParity::Odd => Parity::Odd,
            },
            flow_control: match target.flow_control {
                SerialFlowControl::None => FlowControl::None,
                SerialFlowControl::Software => FlowControl::Software,
                SerialFlowControl::Hardware => FlowControl::Hardware,
            },
        })
    }
}

/// Create a local asynchronous serial port session; the serial port does not support PTY window size semantics.
pub struct SerialSessionTransportFactory {
    config: SerialRuntimeConfig,
    registry: SerialControlRegistry,
}

impl SerialSessionTransportFactory {
    /// Inject the session buffer budget to facilitate the use of the same implementation for platform assembly and resource boundary testing.
    pub fn new(config: SerialRuntimeConfig) -> AppResult<Self> {
        if config.channel_buffer_bytes == 0 {
            return Err(AppError::invalid("串口通道缓冲容量必须大于零"));
        }
        Ok(Self {
            config,
            registry: SerialControlRegistry::default(),
        })
    }

    /// Returns the active session directory shared with this factory. The container must hold this directory until the factory is erased as a trait.
    pub fn registry(&self) -> SerialControlRegistry {
        self.registry.clone()
    }

    /// Inject the shared directory, allowing the root and multiple factories to use the same session query entry.
    pub fn with_registry(
        config: SerialRuntimeConfig,
        registry: SerialControlRegistry,
    ) -> AppResult<Self> {
        let mut factory = Self::new(config)?;
        factory.registry = registry;
        Ok(factory)
    }
}

#[async_trait]
impl SessionTransportFactory for SerialSessionTransportFactory {
    /// Open the unique target device based on the domain parameter; the cancel function only applies during the opening phase, while the lifecycle management is handled by the control system.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        _size: TerminalSize,
        cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let SessionTarget::Serial(target) = target else {
            return Err(AppError::invalid("串口 transport 收到了非串口目标").into());
        };
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("串口打开已取消").into());
        }
        let device = serial_device_name(&target.device)?;
        let registry_device = device.clone();
        let settings = SerialSettings::from_target(target)?;
        let mut open = tokio::task::spawn_blocking(move || {
            tokio_serial::new(device, settings.baud_rate)
                .data_bits(settings.data_bits)
                .stop_bits(settings.stop_bits)
                .parity(settings.parity)
                .flow_control(settings.flow_control)
                .timeout(Duration::from_millis(100))
                .open_native_async()
        });
        let stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // Both Windows CreateFile and Unix open operations cannot be aborted by Tokio. The owner retains the join handle, taking over the late-arriving device handle.
                let cleanup = SerialOpenCleanupOwner::new(open);
                return Err(SessionTransportOpenError::with_cleanup(
                    AppError::cancelled("串口打开已取消"),
                    Arc::new(cleanup),
                ));
            }
            result = &mut open => {
                result
                    .map_err(|error| AppError::infrastructure_with_source("串口打开 task 异常退出", error))?
                    .map_err(|error| AppError::infrastructure_with_source("无法打开串口设备", error))?
            }
        };
        if cancel.is_cancelled() {
            drop(stream);
            return Err(AppError::cancelled("串口打开已取消").into());
        }
        Ok(make_serial_transport(
            stream,
            self.config.channel_buffer_bytes,
            registry_device,
            self.registry.clone(),
        ))
    }
}

/// Keep the non-cancelable blocking devices open until the delayed stream is closed or a error is returned from the native open operation.
///
/// @author kongweiguang
pub(crate) struct SerialOpenCleanupOwner {
    state: Mutex<SerialOpenCleanupState>,
}

/// The unfinished JoinHandle is retained within the lock. It will not be lost if the timeout occurs or when the future is canceled.
struct SerialOpenCleanupState {
    task: Option<JoinHandle<tokio_serial::Result<SerialStream>>>,
    finished: bool,
}

impl SerialOpenCleanupOwner {
    /// Transfer the responsibility for opening the unique serial port to someone who can be retried by SessionManager.
    ///
    /// @author kongweiguang
    pub(crate) fn new(task: JoinHandle<tokio_serial::Result<SerialStream>>) -> Self {
        Self {
            state: Mutex::new(SerialOpenCleanupState {
                task: Some(task),
                finished: false,
            }),
        }
    }
}

#[async_trait]
impl SessionOpenCleanupOwner for SerialOpenCleanupOwner {
    /// Wait for the blocking of the open to complete within the shared absolute deadline; if the timeout occurs, the handle will be retained, and the successfully streamed data will be dropped immediately here.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        let mut state = tokio::time::timeout_at(deadline, self.state.lock())
            .await
            .map_err(|_| AppError::timeout("串口取消打开资源回收锁"))?;
        if state.finished {
            return Ok(());
        }
        let Some(task) = state.task.as_mut() else {
            return Err(AppError::infrastructure("串口取消打开缺少资源回收任务"));
        };
        let joined = tokio::time::timeout_at(deadline, task)
            .await
            .map_err(|_| AppError::timeout("串口取消打开等待设备释放"))?;
        state.task.take();
        state.finished = true;
        match joined {
            Ok(Ok(stream)) => drop(stream),
            Ok(Err(_)) => {}
            Err(error) => {
                // The worker has completed its tasks, and when the stack is expanded, some resources will be released. If there was a panic during the first round of reporting, simply retrying will ensure that all resources are properly cleared.
                return Err(AppError::infrastructure_with_source(
                    "串口取消打开 task 异常退出",
                    error,
                ));
            }
        }
        Ok(())
    }
}

/// Return the name of the UTF-8 device that owns the ownership, in order to meet the `'static` lifecycle constraints related to blocking and opening tasks.
///
/// @author kongweiguang
fn serial_device_name(device: &Path) -> AppResult<String> {
    let value = device
        .to_str()
        .ok_or(AppError::invalid("串口设备路径必须是有效文本"))?;
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(AppError::invalid("串口设备路径不能为空或包含控制字符"));
    }
    Ok(value.to_owned())
}

/// The same unique owner is retained for both real-world drivers and test devices. Route calls are executed by blocking workers.
pub(crate) trait SerialDevice: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// Route errors must be returned to the requester, to avoid confusing driver rejects with actual state changes.
    fn write_dtr(&mut self, level: bool) -> AppResult<()>;
    /// Hardware-based flow control may consume RTS resources, so it’s important not to ignore the rejection messages from the driver.
    fn write_rts(&mut self, level: bool) -> AppResult<()>;
    /// The native serial port does not have an independent mode for reading data in a semi-closed state. Reading the end of the file is considered as indicating that the device is disconnected, thereby allowing the resource to be released.
    fn read_eof_is_disconnect(&self) -> bool {
        true
    }
}

impl SerialDevice for SerialStream {
    /// Retain the underlying error sources, and avoid reporting false successes due to incorrect settings in the driver’s rejection mechanisms.
    fn write_dtr(&mut self, level: bool) -> AppResult<()> {
        self.write_data_terminal_ready(level)
            .map_err(|error| AppError::infrastructure_with_source("设置串口 DTR 失败", error))
    }

    /// RTS may be limited by hardware-based flow control mechanisms. Therefore, driver-related errors must be reported to the caller.
    fn write_rts(&mut self, level: bool) -> AppResult<()> {
        self.write_request_to_send(level)
            .map_err(|error| AppError::infrastructure_with_source("设置串口 RTS 失败", error))
    }
}

/// Establish a limited buffer and a unique device actor; register the lease with the device to
/// terminate it together. Support for closing timeout retries is available. The debugging channel
/// and line share the status with the actor, ensuring that they belong to the same device instance.
///
/// @author kongweiguang
pub(crate) fn make_serial_transport<D: SerialDevice>(
    serial: D,
    channel_buffer_bytes: usize,
    device: String,
    registry: SerialControlRegistry,
) -> SessionTransport {
    let (terminal, bridge) = io::duplex(channel_buffer_bytes);
    let (reader, writer) = io::split(terminal);
    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let (registration, commands, line_commands, display) =
        registry.register(device, channel_buffer_bytes, cancellation.clone());
    let id = registration.id;
    let line_state = Arc::clone(&registration.line_state);
    let task = tokio::spawn(async move {
        let _registration = registration;
        run_serial_actor(
            serial,
            bridge,
            channel_buffer_bytes,
            task_cancellation,
            SerialActorInputs {
                commands,
                line_commands,
                display,
                shared_line_state: line_state,
            },
        )
        .await
    });
    let control = SerialSessionTransportControl {
        registry,
        id,
        cancellation,
        state: Mutex::new(SerialControlState {
            task: Some(task),
            finished: None,
        }),
    };
    SessionTransport::new(reader, writer, control)
}

/// Save single transmissions that have not been fully written to the storage system. This ensures that short writes by devices do not lead to data interleaving or premature confirmation of data.
struct PendingSerialSend {
    bytes: Vec<u8>,
    offset: usize,
    echo: Option<SerialDisplayOptions>,
    reply: Option<oneshot::Sender<AppResult<usize>>>,
    request_cancel: Option<CancellationToken>,
}

/// Enter the command at the Hex terminal. Save the data in half-bytes, along with CRLF delimiters. Also, limit the length of each line of data.
#[derive(Default)]
struct HexInputState {
    line: Vec<u8>,
    overflow: bool,
    previous_cr: bool,
}

/// Summarize the read and write readiness events on the same device, to support non-clonable SerialStream with a single variable borrow.
enum SerialIoEvent {
    Read(io::Result<usize>),
    Write(io::Result<usize>),
    Shutdown(io::Result<()>),
    SendCancelled,
}

/// Register both read and write capabilities for the session. When neither direction is ready, let Tokio schedule other sessions.
async fn serial_io_event<D: SerialDevice>(
    serial: &mut D,
    read_buffer: &mut [u8],
    can_read: bool,
    write_bytes: Option<&[u8]>,
    write_cancel: Option<&CancellationToken>,
    needs_shutdown: bool,
) -> SerialIoEvent {
    poll_fn(|cx| {
        if write_cancel.is_some_and(CancellationToken::is_cancelled) {
            return Poll::Ready(SerialIoEvent::SendCancelled);
        }
        if let Some(bytes) = write_bytes
            && let Poll::Ready(result) = Pin::new(&mut *serial).poll_write(cx, bytes)
        {
            return Poll::Ready(SerialIoEvent::Write(result));
        }
        if needs_shutdown && let Poll::Ready(result) = Pin::new(&mut *serial).poll_shutdown(cx) {
            return Poll::Ready(SerialIoEvent::Shutdown(result));
        }
        if can_read {
            let mut buffer = ReadBuf::new(read_buffer);
            if let Poll::Ready(result) = Pin::new(&mut *serial).poll_read(cx, &mut buffer) {
                return Poll::Ready(SerialIoEvent::Read(result.map(|()| buffer.filled().len())));
            }
        }
        Poll::Pending
    })
    .await
}

/// The status of the debugging channel and lines is collectively managed by a single serial port actor, and is transferred along with the overall device instance.
struct SerialActorInputs {
    commands: mpsc::Receiver<SerialSendCommand>,
    line_commands: mpsc::Receiver<SerialLineCommand>,
    display: watch::Receiver<DisplayState>,
    shared_line_state: Arc<StdMutex<SerialLineControlState>>,
}

/// Apply backpressure in different directions, and prioritize closing at all pending points; block
/// line calls until the actual end of the process. The debugging entry and shared state are passed
/// as part of the same instance’s context, to avoid confusion between control channels of different
/// devices.
///
/// @author kongweiguang
async fn run_serial_actor<D: SerialDevice>(
    mut serial: D,
    bridge: io::DuplexStream,
    buffer_capacity: usize,
    cancellation: CancellationToken,
    inputs: SerialActorInputs,
) -> AppResult<SessionExitStatus> {
    let SerialActorInputs {
        mut commands,
        mut line_commands,
        mut display,
        shared_line_state,
    } = inputs;
    let (mut terminal_reader, mut terminal_writer) = io::split(bridge);
    let mut terminal_buffer = vec![0; buffer_capacity.min(8192)];
    let mut serial_buffer = vec![0; buffer_capacity.min(8192)];
    let mut output = Vec::new();
    let mut output_offset = 0;
    let mut pending: Option<PendingSerialSend> = None;
    let mut staged_input: Option<Vec<u8>> = None;
    let mut staged_command: Option<SerialSendCommand> = None;
    let mut line_state = SerialLineControlState::default();
    let mut hex_input = HexInputState::default();
    let mut previous_cr = false;
    let mut input_closed = false;
    let mut serial_write_shutdown = false;
    let mut device_read_closed = false;
    let mut at_line_start = true;
    let mut active_display = display.borrow_and_update().clone();

    loop {
        if cancellation.is_cancelled() {
            fail_pending(&mut pending, &AppError::conflict("串口会话已关闭"));
            return Ok(serial_exit("serial session closed"));
        }
        if device_read_closed && serial_write_shutdown && output_offset == output.len() {
            return Ok(serial_exit("serial device disconnected"));
        }
        if pending.as_ref().is_some_and(|send| {
            send.offset == 0 && send.reply.as_ref().is_some_and(|reply| reply.is_closed())
        }) {
            pending = None;
        }
        if staged_command
            .as_ref()
            .is_some_and(|command| command.reply.is_closed())
        {
            staged_command = None;
        }
        refresh_serial_display(
            &mut display,
            &mut active_display,
            &mut hex_input,
            &mut previous_cr,
            &mut output,
            &mut at_line_start,
        );
        let output_ready = output_offset == output.len();
        let can_stage_input = pending.is_none()
            && (output_ready
                || (!active_display.options.hex_send && !active_display.options.local_echo));
        if can_stage_input && staged_input.is_some() {
            if let Some(bytes) = staged_input.take() {
                let send = if active_display.options.hex_send {
                    let (bytes, invalid) =
                        collect_hex_input(&bytes, &mut hex_input, buffer_capacity);
                    if invalid {
                        output.extend_from_slice(
                            "\r\n[十六进制输入无效或超过缓冲容量]\r\n".as_bytes(),
                        );
                        at_line_start = true;
                    }
                    bytes
                } else if active_display.normalize_lines {
                    normalize_line_endings(
                        &bytes,
                        active_display.options.line_ending,
                        &mut previous_cr,
                    )
                } else {
                    bytes
                };
                if !send.is_empty() {
                    pending = Some(PendingSerialSend {
                        bytes: send,
                        offset: 0,
                        echo: active_display
                            .options
                            .local_echo
                            .then(|| active_display.options.clone()),
                        reply: None,
                        request_cancel: None,
                    });
                }
            }
            continue;
        }
        let can_stage_command =
            pending.is_none() && (output_ready || !active_display.options.local_echo);
        if can_stage_command && staged_command.is_some() {
            if let Some(SerialSendCommand {
                bytes,
                reply,
                request_cancel,
            }) = staged_command.take()
                && !reply.is_closed()
            {
                if input_closed {
                    let _ = reply.send(Err(AppError::conflict("串口写入方向已关闭")));
                } else if bytes.is_empty() {
                    let _ = reply.send(Ok(0));
                } else {
                    pending = Some(PendingSerialSend {
                        bytes,
                        offset: 0,
                        echo: active_display
                            .options
                            .local_echo
                            .then(|| active_display.options.clone()),
                        reply: Some(reply),
                        request_cancel: Some(request_cancel),
                    });
                }
            }
            continue;
        }
        let can_read_input = !input_closed && staged_input.is_none() && can_stage_input;
        let can_receive_command = staged_command.is_none() && can_stage_command;
        tokio::select! {
            _ = cancellation.cancelled() => {
                fail_pending(&mut pending, &AppError::conflict("串口会话已关闭"));
                return Ok(serial_exit("serial session closed"));
            },
            changed = display.changed() => {
                if changed.is_ok() {
                    // Changed(). The marked version has been read; the full snapshot still needs to be applied here.
                    apply_serial_display(
                        display.borrow_and_update().clone(),
                        &mut active_display,
                        &mut hex_input,
                        &mut previous_cr,
                        &mut output,
                        &mut at_line_start,
                    );
                }
            }
            event = serial_io_event(
                &mut serial,
                &mut serial_buffer,
                output_ready && !device_read_closed,
                pending.as_ref().map(|send| &send.bytes[send.offset..]),
                pending.as_ref().filter(|send| send.offset == 0).and_then(|send| send.request_cancel.as_ref()),
                input_closed && !serial_write_shutdown && pending.is_none(),
            ) => {
                refresh_serial_display(
                    &mut display, &mut active_display, &mut hex_input,
                    &mut previous_cr, &mut output, &mut at_line_start,
                );
                match event {
                    SerialIoEvent::Read(Ok(0)) if serial.read_eof_is_disconnect() => {
                        fail_pending(&mut pending, &AppError::infrastructure("串口设备已断开"));
                        return Ok(serial_exit("serial device disconnected"));
                    }
                    SerialIoEvent::Read(Ok(0)) => {
                        // Keep the output direction open for subsequent local echoing purposes. Close the system after both directions have been used, and ensure that any remaining output is properly drained.
                        device_read_closed = true;
                    }
                    SerialIoEvent::Read(Ok(count)) => append_serial_output(
                        &mut output,
                        &serial_buffer[..count],
                        &active_display.options,
                        &mut at_line_start,
                    ),
                    SerialIoEvent::Read(Err(error)) => {
                        let error = AppError::infrastructure_with_source("串口会话读取失败", error);
                        fail_pending(&mut pending, &error);
                        return Err(error);
                    }
                    SerialIoEvent::Write(Ok(0)) => {
                        let error = AppError::infrastructure_with_source(
                            "串口会话写入失败",
                            io::Error::new(io::ErrorKind::WriteZero, "serial write returned zero"),
                        );
                        fail_pending(&mut pending, &error);
                        return Err(error);
                    }
                    SerialIoEvent::Write(Ok(count)) => {
                        if let Some(send) = pending.as_mut() {
                            send.offset += count;
                            if send.offset == send.bytes.len()
                                && let Some(mut send) = pending.take()
                            {
                                if let Some(options) = &send.echo {
                                    append_serial_output(&mut output, &send.bytes, options, &mut at_line_start);
                                }
                                if let Some(reply) = send.reply.take() {
                                    let _ = reply.send(Ok(send.bytes.len()));
                                }
                            }
                        }
                    }
                    SerialIoEvent::SendCancelled => pending = None,
                    SerialIoEvent::Shutdown(Ok(())) => serial_write_shutdown = true,
                    SerialIoEvent::Shutdown(Err(error)) => {
                        return Err(AppError::infrastructure_with_source("关闭串口写入方向失败", error));
                    }
                    SerialIoEvent::Write(Err(error)) => {
                        let error = AppError::infrastructure_with_source("串口会话写入失败", error);
                        fail_pending(&mut pending, &error);
                        return Err(error);
                    }
                }
            }
            _ = async {
                if let Some(token) = pending.as_ref().and_then(|send| send.request_cancel.as_ref()) {
                    token.cancelled().await;
                }
            }, if pending.as_ref().is_some_and(|send| send.offset == 0 && send.request_cancel.is_some()) => {
                pending = None;
            }
            result = terminal_writer.write(&output[output_offset..]), if output_offset < output.len() => {
                let count = match result {
                    Ok(count) => count,
                    Err(error) => {
                        let error = AppError::infrastructure_with_source("串口终端输出失败", error);
                        fail_pending(&mut pending, &error);
                        return Err(error);
                    }
                };
                if count == 0 {
                    let error = AppError::infrastructure("串口终端输出已关闭");
                    fail_pending(&mut pending, &error);
                    return Err(error);
                }
                output_offset += count;
                if output_offset == output.len() {
                    output.clear();
                    output_offset = 0;
                }
            }
            result = terminal_reader.read(&mut terminal_buffer), if can_read_input => {
                refresh_serial_display(
                    &mut display, &mut active_display, &mut hex_input,
                    &mut previous_cr, &mut output, &mut at_line_start,
                );
                let count = result.map_err(|error| AppError::infrastructure_with_source("串口终端输入失败", error))?;
                if count == 0 {
                    // Retaining the output direction of the device to the terminal is consistent with the semi-closed semantics of `copy_bidirectional`.
                    if !hex_input.line.is_empty() || hex_input.overflow {
                        output.extend_from_slice("\r\n[未提交的十六进制输入已取消]\r\n".as_bytes());
                        at_line_start = true;
                        hex_input = HexInputState::default();
                    }
                    input_closed = true;
                    continue;
                }
                // Reading may occur concurrently with the switching of configurations. The data is temporarily stored in a bounded segment, and processed after the latest mode satisfies the backpressure conditions.
                staged_input = Some(terminal_buffer[..count].to_vec());
            }
            command = commands.recv(), if can_receive_command => {
                refresh_serial_display(
                    &mut display, &mut active_display, &mut hex_input,
                    &mut previous_cr, &mut output, &mut at_line_start,
                );
                match command {
                    Some(command) => staged_command = Some(command),
                    None => return Ok(serial_exit("serial send channel closed")),
                }
            }
            command = line_commands.recv() => {
                match command {
                    Some(SerialLineCommand { control, reply, request_cancel }) => {
                        if reply.is_closed() {
                            continue;
                        }
                        let worker_cancellation = cancellation.clone();
                        let worker = tokio::task::spawn_blocking(move || {
                            let mut state = line_state;
                            // The blocking pool may have a long queue of pending requests. Only those requests that are still valid before the process actually starts can be processed.
                            let result = if request_cancel.is_cancelled() || worker_cancellation.is_cancelled() {
                                Err(AppError::cancelled("串口线路控制已取消"))
                            } else {
                                apply_serial_line_control(&mut serial, &mut state, control)
                            };
                            (serial, state, result)
                        });
                        match worker.await {
                            Ok((device, state, result)) => {
                                serial = device;
                                line_state = state;
                                *shared_line_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
                                let _ = reply.send(result);
                            }
                            Err(error) => {
                                let error = AppError::infrastructure_with_source("串口线路控制任务异常退出", error);
                                let _ = reply.send(Err(error.clone()));
                                return Err(error);
                            }
                        }
                    }
                    None => return Ok(serial_exit("serial control channel closed")),
                }
            }
        }
    }
}

/// Read the configuration again before processing the newly processed data. This ensures that even if the settings have been completed, the input values will still be interpreted according to the previous mode.
fn refresh_serial_display(
    display: &mut watch::Receiver<DisplayState>,
    active: &mut DisplayState,
    hex_input: &mut HexInputState,
    previous_cr: &mut bool,
    output: &mut Vec<u8>,
    at_line_start: &mut bool,
) {
    if matches!(display.has_changed(), Ok(true)) {
        apply_serial_display(
            display.borrow_and_update().clone(),
            active,
            hex_input,
            previous_cr,
            output,
            at_line_start,
        );
    }
}

/// When the mode is switched, any uncommitted Hex lines will be explicitly discarded, and a prompt will be displayed to prevent such lines from being executed during the next operation.
fn apply_serial_display(
    next: DisplayState,
    active: &mut DisplayState,
    hex_input: &mut HexInputState,
    previous_cr: &mut bool,
    output: &mut Vec<u8>,
    at_line_start: &mut bool,
) {
    if active.hex_generation != next.hex_generation {
        *previous_cr = false;
        if !hex_input.line.is_empty() || hex_input.overflow {
            output.extend_from_slice("\r\n[未提交的十六进制输入已取消]\r\n".as_bytes());
            *at_line_start = true;
        }
        *hex_input = HexInputState::default();
    }
    if active.line_generation != next.line_generation {
        *previous_cr = false;
    }
    *active = next;
}

/// The status of each path will only be updated after confirmation by the driver. If the second path fails, the actual status of the first path will still be retained.
fn apply_serial_line_control<D: SerialDevice>(
    serial: &mut D,
    state: &mut SerialLineControlState,
    control: SerialLineControl,
) -> AppResult<SerialLineControlState> {
    if let Some(level) = control.dtr {
        serial.write_dtr(level)?;
        state.dtr = Some(level);
    }
    if let Some(level) = control.rts {
        serial.write_rts(level)?;
        state.rts = Some(level);
    }
    Ok(*state)
}

/// It allows terminals to input and paste multiple lines of text character by character. Invalid lines will not contaminate other valid lines or entire records.
fn collect_hex_input(bytes: &[u8], state: &mut HexInputState, limit: usize) -> (Vec<u8>, bool) {
    let mut output = Vec::new();
    let mut invalid = false;
    for &byte in bytes {
        if state.previous_cr {
            state.previous_cr = false;
            if byte == b'\n' {
                continue;
            }
        }
        match byte {
            b'\r' | b'\n' => {
                if state.overflow {
                    invalid = true;
                } else {
                    match std::str::from_utf8(&state.line)
                        .ok()
                        .and_then(|line| parse_hex_payload(line).ok())
                    {
                        Some(bytes) => output.extend_from_slice(&bytes),
                        None => invalid = true,
                    }
                }
                state.line.clear();
                state.overflow = false;
                state.previous_cr = byte == b'\r';
            }
            8 | 127 if !state.overflow => {
                state.line.pop();
            }
            _ if state.overflow => {}
            _ if state.line.len() >= limit => state.overflow = true,
            _ => state.line.push(byte),
        }
    }
    (output, invalid)
}

/// All output shares the same initial state. When formatting is not enabled, the original bytes are simply appended, and only the last byte is checked.
fn append_serial_output(
    output: &mut Vec<u8>,
    bytes: &[u8],
    options: &SerialDisplayOptions,
    at_line_start: &mut bool,
) {
    if bytes.is_empty() {
        return;
    }
    let timestamp = options.show_timestamps.then(current_timestamp);
    if options.hex_view {
        output.extend_from_slice(&format_hex_dump(bytes, timestamp.as_deref()));
        *at_line_start = true;
    } else if let Some(timestamp) = timestamp {
        output.extend_from_slice(&prepend_line_timestamps(bytes, at_line_start, &timestamp));
    } else {
        output.extend_from_slice(bytes);
        *at_line_start = bytes.last() == Some(&b'\n');
    }
}

/// Use the UTC system time to avoid relying on the deprecated `choro local clock` feature or encountering delays during time zone queries.
fn current_timestamp() -> String {
    let now: chrono::DateTime<chrono::Utc> = SystemTime::now().into();
    now.format("%H:%M:%S%.3f").to_string()
}

/// The reasons for ending the serial port and terminal are retained in the standard session state, so that they can be processed by the existing lifecycle code.
fn serial_exit(reason: &str) -> SessionExitStatus {
    SessionExitStatus {
        code: None,
        signal: Some(reason.to_owned()),
        success: true,
    }
}

/// If a failure occurs after part of the data has been written, it cannot be treated as a complete failure. The caller must first check the device’s status before deciding whether to retry or not.
fn fail_pending(pending: &mut Option<PendingSerialSend>, error: &AppError) {
    if let Some(mut send) = pending.take()
        && let Some(reply) = send.reply.take()
    {
        let result = if send.offset == 0 {
            error.clone()
        } else {
            AppError::outcome_unknown("串口数据已部分发送，请先核对设备状态")
        };
        let _ = reply.send(Err(result));
    }
}

/// Serial devices use the same Tokio task for reading data and outputting results, thereby avoiding conflicts during bidirectional writing operations and reducing the need for polling threads.
struct SerialSessionTransportControl {
    registry: SerialControlRegistry,
    id: Uuid,
    cancellation: CancellationToken,
    state: Mutex<SerialControlState>,
}

/// The last transport control reference is released during shutdown, preventing silent devices from occupying ports.
impl Drop for SerialSessionTransportControl {
    /// “Drop” only sends a cancel signal; the actual release still depends on the device owner and explicit close operations.
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// Serialize the consumption of the join handle, and cache the final state for repeated close/wait calls.
struct SerialControlState {
    task: Option<JoinHandle<AppResult<SessionExitStatus>>>,
    finished: Option<AppResult<SessionExitStatus>>,
}

#[async_trait]
impl SessionTransportControl for SerialSessionTransportControl {
    /// The SessionManager binds the UUID and session generation after the release; the new binding will not be removed if the old transport is disabled.
    ///
    /// @author kongweiguang
    fn bind_session(&self, session_id: &SessionId, session_generation: u64) {
        self.registry.bind(session_id, session_generation, self.id);
    }

    /// Adjust the display size of the terminal emulator. The serial port itself does not have any protocol for controlling the window size of PTY interfaces.
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        if self.cancellation.is_cancelled() {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        Ok(())
    }

    /// Cancel the bidirectional copy using a unified deadline set by the caller; retain the task handle in case it is needed for subsequent closures.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.cancellation.cancel();
        self.finish_until(Some(deadline)).await.map(|_| ())
    }

    /// Wait for the device to disconnect or be explicitly turned off. Do not mask any errors related to device access as normal terminal exits.
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        self.finish().await
    }
}

impl SerialSessionTransportControl {
    /// Cache the final state of tasks, allowing for repeated invocation of `close` and `wait_exit` without losing any information from previous errors.
    async fn finish(&self) -> AppResult<SessionExitStatus> {
        self.finish_until(None).await
    }

    /// Obtain the state lock and join at the same absolute deadline; paths that exceed the deadline will not consume any still-running JoinHandles.
    ///
    /// @author kongweiguang
    async fn finish_until(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> AppResult<SessionExitStatus> {
        let mut state = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, self.state.lock())
                .await
                .map_err(|_| AppError::timeout("串口关闭等待状态锁"))?,
            None => self.state.lock().await,
        };
        if let Some(result) = &state.finished {
            return result.clone();
        }
        let Some(task) = state.task.as_mut() else {
            let result = Err(AppError::infrastructure("串口会话缺少终态"));
            state.finished = Some(result.clone());
            return result;
        };
        let joined = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, task)
                .await
                .map_err(|_| AppError::timeout("串口设备句柄释放"))?,
            None => task.await,
        };
        state.task.take();
        let result = match joined {
            Ok(result) => result,
            Err(error) => Err(AppError::infrastructure_with_source(
                "串口会话 task 异常退出",
                error,
            )),
        };
        state.finished = Some(result.clone());
        result
    }
}

/// Use tokio-serial to read-only enumerate the current serial ports, and map third-party types into application-specific DTOs.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSerialPortRepository;

#[async_trait]
impl SerialPortRepository for TokioSerialPortRepository {
    /// Remove the system devices that may cause blocking from the Tokio worker. After cancellation, the shared runtime threads will not be terminated.
    async fn list(&self, cancel: CancellationToken) -> AppResult<Vec<SerialPortDescriptor>> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("串口设备枚举已取消"));
        }
        let ports = tokio::task::spawn_blocking(tokio_serial::available_ports)
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("串口设备枚举 task 异常退出", error)
            })?
            .map_err(|error| AppError::infrastructure_with_source("无法枚举串口设备", error))?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("串口设备枚举已取消"));
        }
        Ok(ports
            .into_iter()
            .map(|port| {
                let (manufacturer, product, vendor_id, product_id) = match port.port_type {
                    tokio_serial::SerialPortType::UsbPort(info) => (
                        info.manufacturer,
                        info.product,
                        Some(info.vid),
                        Some(info.pid),
                    ),
                    _ => (None, None, None, None),
                };
                SerialPortDescriptor {
                    name: port.port_name,
                    manufacturer,
                    product,
                    vendor_id,
                    product_id,
                }
            })
            .collect())
    }
}

#[cfg(test)]
#[path = "../../tests/support/serial_options.rs"]
mod tests;
