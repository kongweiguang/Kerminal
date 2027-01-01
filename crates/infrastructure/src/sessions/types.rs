//! Core data types for terminal sessions, configuration budgets, and shared handles.
//!
//! @author kongweiguang

use super::*;

/// The upper limit of resources for each session; readers and writers use bounded streams, and notifications use mergeable watch states.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionRuntimeConfig {
    pub terminal_limits: TerminalLimits,
    pub maximum_sessions: usize,
    pub read_chunk_bytes: usize,
    pub close_wait: Duration,
}

impl Default for SessionRuntimeConfig {
    /// Protect the in-process runtime shared between the desktop and the MCP with a limited number of sessions, VT capacity, and read block size.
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

/// The target type corresponds to the explicit routing key in the combination of providers.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SessionTargetKind {
    Local,
    Ssh,
    Telnet,
    Serial,
    Container,
}

impl SessionTargetKind {
    /// Read the protocol type from the domain target. This prevents the provider from guessing the transport mode based on the UI owner or tab state.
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

/// By combining the Local and optional remote providers, SessionManager remains the only session registry.
pub struct CompositeSessionTransportFactory {
    providers: HashMap<SessionTargetKind, Arc<dyn SessionTransportFactory>>,
}

impl CompositeSessionTransportFactory {
    /// Initializes the factory with the local PTY provider; other transports can be injected at the composition root.
    ///
    /// @author kongweiguang
    pub fn new(local: Arc<dyn SessionTransportFactory>) -> Self {
        Self {
            providers: HashMap::from([(SessionTargetKind::Local, local)]),
        }
    }

    /// Register the provider for the specified protocol. If there are duplicate keys, the last registered one will be used, making it easier to configure settings during desktop switching.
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
    /// Only those providers that match the explicitly specified target will be called. In case of mismatches, other protocols will not be attempted, and the target will be automatically changed silently.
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

/// The simulation state within the session can be changed; all reader outputs and UI requests are ordered through the same lock.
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

/// A single shared session object for reading/writing transport data, managing protocol status, and coordinating watch operations.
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
    /// A lock-free mirror synchronized with `shell_integration.session_generation` for lock-free reads by reader/close paths.
    pub(super) shell_session_generation: AtomicU64,
    /// Lock-free double-buffered render snapshot slot plus an 8ms frame pacer; the UI snapshot hot path never preempts `state` or `shell_integration`.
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

/// The reconnect count, failure notifications, and joinable supervisors that are uniquely held by the same ManagedSession.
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

/// Failed to retain the number of errors when closing them in batches. Details of each security error have been recorded in the diagnostic logs one by one.
///
/// @author kongweiguang
#[derive(Debug)]
pub(super) struct SessionCleanupSummary {
    pub(super) failed_count: usize,
}

impl std::fmt::Display for SessionCleanupSummary {
    /// Only the number of failures described in the internal source chain is reported. Public AppError messages still use fixed masking content.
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

/// Translate the error message related to terminal grid capacity into a stable description suitable for the application layer. Also, indicate the cause of the error in the source code.
///
/// @author kongweiguang
pub(super) fn engine_error(error: TerminalEngineError) -> AppError {
    AppError::invalid("终端尺寸或引擎请求超过允许容量").with_source(error)
}

impl ManagedSession {
    /// Lock-free read of the current shell integration generation, avoiding reader and close paths contending for the `shell_integration` lock.
    ///
    /// @author kongweiguang
    pub(super) fn shell_session_generation(&self) -> u64 {
        self.shell_session_generation.load(Ordering::Acquire)
    }

    /// Synchronously updates the generation in both `shell_integration` and the lock-free mirror, keeping binding validation consistent with the event stream.
    ///
    /// @author kongweiguang
    pub(super) fn set_shell_session_generation(&self, generation: u64) {
        self.shell_session_generation
            .store(generation, Ordering::Release);
    }
}
