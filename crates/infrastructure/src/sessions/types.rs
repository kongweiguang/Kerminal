//! 终端会话核心数据类型、配置预算与共享句柄。
//!
//! @author kongweiguang

use super::*;

/// 各会话的资源上限；reader 与 writer 使用有界流，通知采用可合并的 watch 状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionRuntimeConfig {
    pub terminal_limits: TerminalLimits,
    pub maximum_sessions: usize,
    pub read_chunk_bytes: usize,
    pub close_wait: Duration,
}

impl Default for SessionRuntimeConfig {
    /// 以有限会话数、VT 容量和读块大小保护桌面与 MCP 共用的进程内 runtime。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            terminal_limits: TerminalLimits::default(),
            maximum_sessions: 256,
            read_chunk_bytes: 16 * 1024,
            close_wait: DEFAULT_SESSION_CLOSE_BUDGET,
        }
    }
}

/// 目标类型在组合 provider 中的显式路由键。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SessionTargetKind {
    Local,
    Ssh,
    Telnet,
    Serial,
    Container,
}

impl SessionTargetKind {
    /// 从领域目标读取协议类型，避免 provider 按 UI owner 或 Tab 状态猜测 transport。
    ///
    /// @author kongweiguang
    pub(super) const fn from_target(target: &SessionTarget) -> Self {
        match target {
            SessionTarget::Local(_) => Self::Local,
            SessionTarget::Ssh(_) => Self::Ssh,
            SessionTarget::Telnet(_) => Self::Telnet,
            SessionTarget::Serial(_) => Self::Serial,
            SessionTarget::Container(_) => Self::Container,
        }
    }
}

/// 将 Local 与可选远程 provider 组合起来，SessionManager 仍是唯一会话注册表。
pub struct CompositeSessionTransportFactory {
    providers: HashMap<SessionTargetKind, Arc<dyn SessionTransportFactory>>,
}

impl CompositeSessionTransportFactory {
    /// 以本地 PTY provider 初始化工厂；其它 transport 可在 composition root 注入。
    ///
    /// @author kongweiguang
    pub fn new(local: Arc<dyn SessionTransportFactory>) -> Self {
        Self {
            providers: HashMap::from([(SessionTargetKind::Local, local)]),
        }
    }

    /// 注册指定协议的 provider；重复键采用后注册者，便于桌面切换明确配置。
    ///
    /// @author kongweiguang
    pub fn with_provider(
        mut self,
        kind: SessionTargetKind,
        provider: Arc<dyn SessionTransportFactory>,
    ) -> Self {
        self.providers.insert(kind, provider);
        self
    }
}

#[async_trait]
impl SessionTransportFactory for CompositeSessionTransportFactory {
    /// 只调用与显式目标匹配的 provider，失配时不尝试其它协议或静默换目标。
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        size: TerminalSize,
        cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let kind = SessionTargetKind::from_target(target);
        let provider = self.providers.get(&kind).ok_or(AppError::unsupported(
            "当前会话目标没有已注册的 transport provider",
        ))?;
        provider.open(target, size, cancel).await
    }
}

/// 会话内可变仿真状态；所有 reader 输出和 UI 请求通过同一锁保持顺序。
pub(super) struct SessionState {
    pub(super) engine: TerminalEngine,
    pub(super) info: SessionInfo,
    /// Only proves read access after a close attempt that began from an ended lifecycle.
    pub(super) close_history_proof: Option<CloseHistoryProof>,
}

/// Binds post-close history access to the exact ended owner and transport generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CloseHistoryProof {
    pub(super) origin: SessionLifecycle,
    pub(super) owner: SessionOwner,
    pub(super) shell_session_generation: u64,
    pub(super) transport_generation: u64,
    pub(super) recorder_cleanup_failed: bool,
}

/// transport 读写、协议状态和合并 watch 的单一共享会话对象。
pub(super) struct ManagedSession {
    pub(super) session_id: SessionId,
    pub(super) transport_generation: AtomicU64,
    /// Old reader failures are ignored only while their generation remains the retained retirement owner.
    pub(super) retiring_transport_generation: Mutex<Option<u64>>,
    pub(super) resize_diagnostic_session_sequence: u64,
    pub(super) resize_diagnostic_generation: AtomicU64,
    pub(super) resize_diagnostic_cpr_generation: AtomicU64,
    pub(super) resize_diagnostic_reader_budget: AtomicU64,
    pub(super) native_exit_deadline: Mutex<Option<Instant>>,
    pub(super) process_id: RwLock<Option<u32>>,
    pub(super) shell_integration_enabled: RwLock<bool>,
    pub(super) shell_dialect: RwLock<RemoteShellDialect>,
    pub(super) state: Mutex<SessionState>,
    pub(super) writer: Mutex<std::pin::Pin<Box<dyn AsyncWrite + Send + 'static>>>,
    pub(super) writer_shutdown: AtomicBool,
    pub(super) control: RwLock<Arc<dyn SessionTransportControl>>,
    pub(super) cancellation: Mutex<CancellationToken>,
    pub(super) changes: watch::Sender<SessionChange>,
    pub(super) host_signals: HostSignalPublisher,
    pub(super) input_gate: Mutex<()>,
    pub(super) zmodem: Mutex<zmodem_runtime::Slot>,
    /// 与 `shell_integration.session_generation` 同步的无锁镜像，供 reader/close 免锁读取。
    pub(super) shell_session_generation: AtomicU64,
    /// 无锁双缓冲渲染快照槽与 8ms 帧节拍器；UI 快照热路径免抢占 `state` 与 `shell_integration`。
    pub(super) frame_slot: FrameSlot,
    pub(super) shell_integration: Mutex<ShellIntegrationState>,
    pub(super) shell_editing: Arc<StdMutex<editing_runtime::EditingRuntime>>,
    pub(super) shell_events: broadcast::Sender<ShellRuntimeEvent>,
    pub(super) child_exit_task: Mutex<Option<JoinHandle<()>>>,
    pub(super) reader_task: Mutex<Option<JoinHandle<()>>>,
    pub(super) output_sequence: AtomicU64,
    pub(super) auto_reconnect: Mutex<AutoReconnectRuntime>,
    pub(super) auto_reconnect_changed: Notify,
    pub(super) _slot: OwnedSemaphorePermit,
    pub(super) operation_gate: Mutex<()>,
}

/// 同一 ManagedSession 唯一持有的重连退避计数、失败通知与 joinable supervisor。
///
/// @author kongweiguang
#[derive(Default)]
pub(super) struct AutoReconnectRuntime {
    pub(super) active: bool,
    pub(super) attempts_started: u8,
    pub(super) max_attempts: u8,
    pub(super) last_error: Option<String>,
    pub(super) cancellation: Option<CancellationToken>,
    pub(super) task: Option<JoinHandle<()>>,
    pub(super) pending_failure: Option<AppError>,
}

/// 批量关闭错误摘要保留失败数量，单条安全错误详情已逐个写入诊断日志。
///
/// @author kongweiguang
#[derive(Debug)]
pub(super) struct SessionCleanupSummary {
    pub(super) failed_count: usize,
}

impl std::fmt::Display for SessionCleanupSummary {
    /// 仅在内部 source 链描述失败数量，公开 AppError 文案仍使用固定脱敏内容。
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} terminal session cleanup operation(s) failed",
            self.failed_count
        )
    }
}

impl std::error::Error for SessionCleanupSummary {}

/// 将终端网格容量错误转为应用层稳定文案，同时在 source chain 留下原因。
///
/// @author kongweiguang
pub(super) fn engine_error(error: TerminalEngineError) -> AppError {
    AppError::invalid("终端尺寸或引擎请求超过允许容量").with_source(error)
}

impl ManagedSession {
    /// 无锁读取当前 shell integration generation，避免 reader 与关闭路径争抢 `shell_integration` 锁。
    ///
    /// @author kongweiguang
    pub(super) fn shell_session_generation(&self) -> u64 {
        self.shell_session_generation.load(Ordering::Acquire)
    }

    /// 同步更新 `shell_integration` 与无锁镜像中的 generation，保持绑定校验与事件流一致。
    ///
    /// @author kongweiguang
    pub(super) fn set_shell_session_generation(&self, generation: u64) {
        self.shell_session_generation
            .store(generation, Ordering::Release);
    }
}
