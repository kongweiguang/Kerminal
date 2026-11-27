//! Tokio serial transport 与串口设备目录适配器。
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

/// 按字节而非 Unicode 字符解析，确保非法字符和未配对半字节不会被静默跳过。
pub fn parse_hex_payload(input: &str) -> AppResult<Vec<u8>> {
    parse_hex_payload_bounded(input, usize::MAX)
}

/// 发送入口在解析时施加字节上限，不限制分隔符数量，也不先分配超额结果。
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

/// 仅接受 ASCII 十六进制数字，避免区域设置改变串口数据的解释。
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 固定对齐十六进制列并转义不可打印字节，终端可直接消费每行的 CRLF。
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

/// 把 CRLF 作为一个换行，其余 CR 或 LF 各自转换一次，供完整输入片段复用。
pub fn apply_line_ending(bytes: &[u8], ending: SerialLineEnding) -> Vec<u8> {
    normalize_line_endings(bytes, ending, &mut false)
}

/// 以 LF 作为终端换行边界；CR 是光标回车，因此跨片 CRLF 不会插入额外前缀。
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

/// 保留跨片 CR 状态，既能立即发送单独回车，也不会把后续 LF 再转换一次。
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

/// DTR/RTS 没有可移植的输出状态读取接口；None 表示本会话尚未成功设置该线路。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SerialLineControlState {
    pub dtr: Option<bool>,
    pub rts: Option<bool>,
}

/// 一个设备实例的独立标识和命令入口；它不等同于应用层 SessionId。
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
    /// 使用独立 UUID 区分重连或同一设备的不同 transport 实例。
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// 返回原始设备名，方便装配方关联对应的连接目标。
    pub fn device(&self) -> &str {
        &self.device
    }

    /// 设置会即时通知 actor；首次显式设置才启用换行转换，以维持默认原样透传。
    pub fn set_display_options(&self, options: SerialDisplayOptions) -> AppResult<()> {
        self.update_display(options, true)
    }

    /// 恢复会话启动时的所有默认值和原样行尾，使调试模式可完整退出。
    pub fn reset_display_options(&self) -> AppResult<()> {
        self.update_display(SerialDisplayOptions::default(), false)
    }

    /// 领域默认 LF 同时用于初始透传和显式转换，此标记让调用方区分两种生效状态。
    pub fn is_line_ending_normalization_enabled(&self) -> bool {
        self.display.borrow().normalize_lines
    }

    /// 统一检查会话生命周期，防止关闭中的设备再次接受显示设置。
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

    /// 保留调用方所选配置，即使会话刚结束也可读取最后一次生效值。
    pub fn display_options(&self) -> SerialDisplayOptions {
        self.display.borrow().options.clone()
    }

    /// 等待 actor 在唯一设备 owner 上完成操作；部分成功时已成功线路不会被伪装成回滚。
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

    /// 先验证整个输入并限制排队字节，再等待驱动实际写入，避免错误输入部分发送。
    /// 取消与首次写入尝试并发时结果可能未知，调用方重试前需核对设备；已开始的短写会继续完成。
    pub async fn send_hex(&self, input: &str) -> AppResult<usize> {
        if self.cancellation.is_cancelled() {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        // 先预留有限队列槽，再分配解码结果，避免大量并发等待者各自持有满额缓冲。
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

/// 可注入的轻量目录只保存活动 transport，关闭和异常退出均由注册租约移除。
#[derive(Clone, Default)]
pub struct SerialControlRegistry {
    entries: Arc<StdMutex<BTreeMap<Uuid, SerialSessionControlHandle>>>,
    bindings: Arc<StdMutex<BTreeMap<SessionId, (u64, Uuid)>>>,
}

impl SerialControlRegistry {
    /// 返回当前活动实例的快照，调用方无需持锁即可访问会话。
    pub fn sessions(&self) -> Vec<SerialSessionControlHandle> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// 按 transport UUID 精确查找，断开后的旧标识不会命中重连实例。
    pub fn get(&self, id: Uuid) -> Option<SerialSessionControlHandle> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .cloned()
    }

    /// 会话发布后才关联实际 transport UUID 与应用代次；断开的 actor 不得重新登记。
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

    /// 注册与设备 owner 同寿命的租约，避免取消或 panic 时遗留可操作的旧句柄。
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

/// actor 退出时先禁用旧句柄，再移除目录项，覆盖异常和任务取消路径。
struct SerialRegistration {
    registry: SerialControlRegistry,
    id: Uuid,
    alive: Arc<AtomicBool>,
    line_state: Arc<StdMutex<SerialLineControlState>>,
}

impl Drop for SerialRegistration {
    /// 租约拥有注销职责，避免任何提前返回或 panic 绕过资源清理。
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

/// 公开应用端口只返回同一会话代次的活动实例，重连后的 UUID 不会被旧调用方取得。
impl SerialDebugRegistry for SerialControlRegistry {
    /// 查找先固定 UUID，再检查句柄存活；任何并发注销都使返回句柄自行拒绝写入。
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
    /// 所有字段来自当前 actor 的确认状态；已关闭句柄不能报告可操作快照。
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

    /// 共享显示状态由原 transport 的 watch 通道接收，不能转发给后继串口实例。
    ///
    /// @author kongweiguang
    fn update_display(&self, options: SerialDisplayOptions) -> AppResult<()> {
        self.set_display_options(options)
    }

    /// 使用原实例的有界队列及设备写入回执。
    ///
    /// @author kongweiguang
    async fn send_hex(&self, text: &str) -> AppResult<usize> {
        SerialSessionControlHandle::send_hex(self, text).await
    }

    /// 失败后仍可通过 snapshot 读取部分成功的线路，避免错误回执伪装成回滚。
    ///
    /// @author kongweiguang
    async fn set_line_control(&self, control: SerialLineControl) -> AppResult<SerialDebugSnapshot> {
        SerialSessionControlHandle::set_line_control(self, control).await?;
        self.snapshot()
    }
}

/// 显式设置与领域默认值分开记录，兼容默认 LF 和历史原样透传两个约束。
#[derive(Clone, Default)]
struct DisplayState {
    options: SerialDisplayOptions,
    normalize_lines: bool,
    hex_generation: u64,
    line_generation: u64,
}

/// 数据发送和线路控制分别排队，线路调整不能被设备写入背压卡住。
struct SerialLineCommand {
    control: SerialLineControl,
    reply: oneshot::Sender<AppResult<SerialLineControlState>>,
    request_cancel: CancellationToken,
}

/// 有界队列预留槽后才解码，避免并发请求在队列外无限累积分配。
struct SerialSendCommand {
    bytes: Vec<u8>,
    reply: oneshot::Sender<AppResult<usize>>,
    request_cancel: CancellationToken,
}

/// 串口桥接只使用固定容量的 duplex buffer，反向复制会随终端读写速度施加背压。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SerialRuntimeConfig {
    pub channel_buffer_bytes: usize,
}

impl Default for SerialRuntimeConfig {
    /// 限制单个串口会话的排队字节数，避免断开或 UI 停顿时无界积压数据。
    fn default() -> Self {
        Self {
            channel_buffer_bytes: 256 * 1024,
        }
    }
}

/// 将领域串口目标的每项线制设置一对一映射到 tokio-serial 设置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SerialSettings {
    baud_rate: u32,
    data_bits: DataBits,
    stop_bits: StopBits,
    parity: Parity,
    flow_control: FlowControl,
}

impl SerialSettings {
    /// 在打开设备前校验目标，避免驱动以隐式默认值修正损坏的旧配置。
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

/// 创建本地异步串口会话；串口不支持 PTY 窗口尺寸语义。
pub struct SerialSessionTransportFactory {
    config: SerialRuntimeConfig,
    registry: SerialControlRegistry,
}

impl SerialSessionTransportFactory {
    /// 注入会话缓冲预算，便于平台装配和资源边界测试使用相同实现。
    pub fn new(config: SerialRuntimeConfig) -> AppResult<Self> {
        if config.channel_buffer_bytes == 0 {
            return Err(AppError::invalid("串口通道缓冲容量必须大于零"));
        }
        Ok(Self {
            config,
            registry: SerialControlRegistry::default(),
        })
    }

    /// 返回与此工厂共享的活动会话目录，装配方需在把工厂擦除为 trait 前持有它。
    pub fn registry(&self) -> SerialControlRegistry {
        self.registry.clone()
    }

    /// 注入共享目录，允许组合根和多个工厂使用同一会话查询入口。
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
    /// 按领域参数打开唯一目标设备；取消只作用于打开阶段，生命周期关闭交由 control 管理。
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
                // Windows CreateFile 和 Unix open 都不可由 Tokio 中止；owner 保留 join handle，接手迟到设备句柄。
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

/// 保留不可取消的阻塞设备打开任务，直到迟到的 stream 被关闭或原生 open 返回错误。
///
/// @author kongweiguang
pub(crate) struct SerialOpenCleanupOwner {
    state: Mutex<SerialOpenCleanupState>,
}

/// 在锁内保留未完成的 JoinHandle，超时或等待 future 被取消都不会遗失回收入口。
struct SerialOpenCleanupState {
    task: Option<JoinHandle<tokio_serial::Result<SerialStream>>>,
    finished: bool,
}

impl SerialOpenCleanupOwner {
    /// 把唯一串口 open task 移交给可由 SessionManager 重试的 owner。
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
    /// 共用绝对 deadline 等待阻塞 open 完成；超时保留 handle，成功 stream 在此处立即 Drop。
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
                // worker 已结束且栈展开会 Drop 局部资源；首轮报告 panic，重试即可确认已清理。
                return Err(AppError::infrastructure_with_source(
                    "串口取消打开 task 异常退出",
                    error,
                ));
            }
        }
        Ok(())
    }
}

/// 返回拥有所有权的 UTF-8 设备名，以满足阻塞打开 task 的 `'static` 生命周期约束。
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

/// 对真实驱动和测试设备保留相同的唯一 owner，线路调用由阻塞 worker 执行。
pub(crate) trait SerialDevice: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// 线路错误必须返回给请求者，避免把驱动拒绝当成状态变更。
    fn write_dtr(&mut self, level: bool) -> AppResult<()>;
    /// 硬件流控可能占用 RTS，因此不能忽略驱动的拒绝。
    fn write_rts(&mut self, level: bool) -> AppResult<()>;
    /// 原生串口没有独立的读半关闭；读 EOF 视为设备断开以便注销资源。
    fn read_eof_is_disconnect(&self) -> bool {
        true
    }
}

impl SerialDevice for SerialStream {
    /// 保留底层错误源，不把驱动拒绝线路设置误报成成功。
    fn write_dtr(&mut self, level: bool) -> AppResult<()> {
        self.write_data_terminal_ready(level)
            .map_err(|error| AppError::infrastructure_with_source("设置串口 DTR 失败", error))
    }

    /// RTS 可能受硬件流控限制，必须把驱动错误返回给调用方。
    fn write_rts(&mut self, level: bool) -> AppResult<()> {
        self.write_request_to_send(level)
            .map_err(|error| AppError::infrastructure_with_source("设置串口 RTS 失败", error))
    }
}

/// 建立有限缓冲和唯一设备 actor；注册租约与设备共同结束，支持关闭超时重试。
/// 调试通道与线路共享状态一起移交 actor，保持它们属于同一个设备实例。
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

/// 保存尚未完整写入的单次发送，确保设备短写不会造成数据交错或提前确认。
struct PendingSerialSend {
    bytes: Vec<u8>,
    offset: usize,
    echo: Option<SerialDisplayOptions>,
    reply: Option<oneshot::Sender<AppResult<usize>>>,
    request_cancel: Option<CancellationToken>,
}

/// Hex 终端输入按回车提交，跨片保存半字节与 CRLF 状态并限制单行长度。
#[derive(Default)]
struct HexInputState {
    line: Vec<u8>,
    overflow: bool,
    previous_cr: bool,
}

/// 汇总同一设备上的读写就绪事件，以单次可变借用支持不可克隆的 SerialStream。
enum SerialIoEvent {
    Read(io::Result<usize>),
    Write(io::Result<usize>),
    Shutdown(io::Result<()>),
    SendCancelled,
}

/// 同时注册读写唤醒；两个方向都未就绪时让 Tokio 调度其他会话。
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

/// 调试通道及线路状态共同归属一个串口 actor，随设备实例整体移交。
struct SerialActorInputs {
    commands: mpsc::Receiver<SerialSendCommand>,
    line_commands: mpsc::Receiver<SerialLineCommand>,
    display: watch::Receiver<DisplayState>,
    shared_line_state: Arc<StdMutex<SerialLineControlState>>,
}

/// 分方向施加背压，并在所有等待点优先响应关闭；阻塞线路调用保留 owner 直至真实结束。
/// 调试入口与共享状态作为同一实例的上下文传入，避免混淆不同设备的控制通道。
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
                    // changed() 已标记版本已读，此处仍需应用其完整快照。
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
                        // 保留输出方向以承载后续本地回显，两个方向结束且输出排空后再关闭。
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
                    // 保留设备到终端的输出方向，和 copy_bidirectional 的半关闭语义一致。
                    if !hex_input.line.is_empty() || hex_input.overflow {
                        output.extend_from_slice("\r\n[未提交的十六进制输入已取消]\r\n".as_bytes());
                        at_line_start = true;
                        hex_input = HexInputState::default();
                    }
                    input_closed = true;
                    continue;
                }
                // 读取可能与配置切换并发；暂存一个有界片段，在最新模式满足背压后处理。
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
                            // 阻塞池可能排队很久；只有真正开始前仍有效的请求才可触碰线路。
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

/// 在处理刚就绪的数据前再次读取配置，避免已完成设置却仍按旧模式解释输入。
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

/// 模式切换明确丢弃未提交的 Hex 行并提示，防止它在下次开启时意外发出。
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

/// 仅在驱动确认后更新各路状态；第二路失败时第一路的真实状态仍保留。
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

/// 允许终端逐字符输入和粘贴多行；坏行不会污染其他完整行或部分发出。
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

/// 所有输出共用行首状态；未开启格式化时直接追加原始字节并只检查最后一个字节。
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

/// 使用 UTC 系统时间，避免依赖未启用的 chrono 本地时钟 feature 或阻塞时区查询。
fn current_timestamp() -> String {
    let now: chrono::DateTime<chrono::Utc> = SystemTime::now().into();
    now.format("%H:%M:%S%.3f").to_string()
}

/// 将串口和终端结束原因保留在标准会话终态中，供现有生命周期代码处理。
fn serial_exit(reason: &str) -> SessionExitStatus {
    SessionExitStatus {
        code: None,
        signal: Some(reason.to_owned()),
        success: true,
    }
}

/// 部分写入后的失败不能按完全未发送处理，调用方须先核对设备状态再决定是否重试。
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

/// 串口设备读取与终端输出共享同一个 Tokio task，避免双向写竞争和轮询线程。
struct SerialSessionTransportControl {
    registry: SerialControlRegistry,
    id: Uuid,
    cancellation: CancellationToken,
    state: Mutex<SerialControlState>,
}

/// 最后一个 transport 控制引用释放时请求关闭，避免静默设备占用端口。
impl Drop for SerialSessionTransportControl {
    /// Drop 只发出取消信号，真正释放仍由设备 owner 和显式 close 等待。
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// 串行化对 join handle 的消费，并缓存首次终态供重复 close/wait 调用。
struct SerialControlState {
    task: Option<JoinHandle<AppResult<SessionExitStatus>>>,
    finished: Option<AppResult<SessionExitStatus>>,
}

#[async_trait]
impl SessionTransportControl for SerialSessionTransportControl {
    /// 由 SessionManager 在发布后绑定 UUID 和会话代次；旧 transport 关闭不会移除新绑定。
    ///
    /// @author kongweiguang
    fn bind_session(&self, session_id: &SessionId, session_generation: u64) {
        self.registry.bind(session_id, session_generation, self.id);
    }

    /// 调整终端 emulator 的显示尺寸；串口线路本身没有 PTY 的窗口尺寸控制协议。
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        if self.cancellation.is_cancelled() {
            return Err(AppError::conflict("串口会话已关闭"));
        }
        Ok(())
    }

    /// 用调用方统一的截止时间取消双向拷贝；超时后保留 task 句柄供下一次关闭继续 join。
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.cancellation.cancel();
        self.finish_until(Some(deadline)).await.map(|_| ())
    }

    /// 等待设备断开或显式关闭，不把设备访问错误伪装成正常终端退出。
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        self.finish().await
    }
}

impl SerialSessionTransportControl {
    /// 缓存 task 终态，使 close 与 wait_exit 可重复调用且不丢失首次错误。
    async fn finish(&self) -> AppResult<SessionExitStatus> {
        self.finish_until(None).await
    }

    /// 按同一绝对截止时间获取状态锁并 join；超时路径不消费仍在运行的 JoinHandle。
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

/// 使用 tokio-serial 只读枚举系统当前串口，并将第三方类型映射成应用 DTO。
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSerialPortRepository;

#[async_trait]
impl SerialPortRepository for TokioSerialPortRepository {
    /// 把可能阻塞的系统设备枚举移出 Tokio worker，取消后不会杀掉共享 runtime 线程。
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
