//! Session registry, ID tombstone reservation, open/attach scheduling, and automatic reconnection monitoring.
//!
//! @author kongweiguang

use super::*;

/// It represents the unique SessionService instance shared among desktop applications, MCPs, agents, and operations tasks.
#[derive(Clone)]
pub struct SessionManager {
    pub(super) factory: Arc<dyn SessionTransportFactory>,
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) config: SessionRuntimeConfig,
    pub(super) sessions: Arc<StdMutex<SessionRegistry>>,
    pub(super) lifecycle_gate: Arc<RwLock<()>>,
    pub(super) shutdown_gate: Arc<Mutex<()>>,
    pub(super) shutting_down: Arc<AtomicBool>,
    pub(super) shutdown_complete: Arc<AtomicBool>,
    pub(super) shutdown_cancel: CancellationToken,
    pub(super) pending_creates: Arc<AtomicUsize>,
    pub(super) pending_create_changed: Arc<Notify>,
    pub(super) session_slots: Arc<Semaphore>,
    pub(super) output_recorder: Option<Arc<dyn SessionOutputRecorder>>,
    pub(super) pending_cleanup: Arc<Mutex<HashMap<SessionId, PendingCleanupOwner>>>,
    pub(super) pending_cleanup_gate: Arc<Mutex<()>>,
    pub(super) create_tasks: TaskTracker,
    pub(super) auto_reconnect_enabled: Arc<AtomicBool>,
    pub(super) auto_reconnect_policy: AutoReconnectPolicy,
    pub(super) host_reconnect_coordinator: HostReconnectCoordinator,
    pub(super) host_signals: broadcast::Sender<TerminalHostSignal>,
}

/// Live IDs, those in the creating state, those pending cleanup, and already published ID tombs must all be managed within the same short critical region.
///
/// @author kongweiguang
#[derive(Default)]
pub(super) struct SessionRegistry {
    pub(super) live: HashMap<SessionId, Arc<ManagedSession>>,
    pub(super) creating: HashSet<SessionId>,
    pub(super) pending_cleanup: HashSet<SessionId>,
    /// Once a session is released, the ID will not be reused. This helps prevent ABA situations where an old binding conflicts with a new session belonging to the same owner.
    pub(super) published_ids: HashSet<SessionId>,
}

/// The task is held by the manager who created it. The ID cannot be released until the task is successfully published or the owner takes over.
///
/// @author kongweiguang
pub(super) struct SessionIdReservation {
    pub(super) registry: Arc<StdMutex<SessionRegistry>>,
    pub(super) session_id: SessionId,
    pub(super) armed: AtomicBool,
}

impl SessionIdReservation {
    /// Under the same registry lock, atomically converts the creation reservation into the unique live owner and leaves a permanent tombstone.
    ///
    /// @author kongweiguang
    pub(super) fn publish(&self, session: Arc<ManagedSession>) -> AppResult<()> {
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !registry.creating.contains(&self.session_id)
            || registry.live.contains_key(&self.session_id)
            || registry.pending_cleanup.contains(&self.session_id)
            || registry.published_ids.contains(&self.session_id)
        {
            return Err(AppError::conflict("终端会话 ID 已被占用"));
        }
        registry.creating.remove(&self.session_id);
        registry.published_ids.insert(self.session_id.clone());
        registry.live.insert(self.session_id.clone(), session);
        self.armed.store(false, Ordering::Release);
        Ok(())
    }
}

impl Drop for SessionIdReservation {
    /// When the future fails or cancels, the creation marker will be released. The owner who needs to be cleaned up can extend the lifecycle of this guard using Arc.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.registry
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .creating
                .remove(&self.session_id);
        }
    }
}

/// Retain both runtime and caller-based cancellation sources; if the same pair of tokens is owned or borrowed, no sub-tokens are created, and cancellation semantics are not merged.
///
/// @author kongweiguang
pub(super) struct SessionOpenCancellation<T> {
    pub(super) runtime: T,
    pub(super) caller: T,
}

/// The identity of the canceled transport open session, resource cleanup, and cancellation source remain within the same ownership envelope.
///
/// @author kongweiguang
pub(super) struct SessionOpenContext {
    pub(super) session_id: SessionId,
    pub(super) reservation: Option<Arc<SessionIdReservation>>,
    pub(super) slot: Option<OwnedSemaphorePermit>,
    pub(super) cancellations: SessionOpenCancellation<CancellationToken>,
}

impl SessionManager {
    /// Injects the transport provider, application runtime and explicit resource budget; can be wrapped directly as `Arc<dyn SessionService>`.
    ///
    /// @author kongweiguang
    pub fn new(
        factory: Arc<dyn SessionTransportFactory>,
        runtime: tokio::runtime::Handle,
        config: SessionRuntimeConfig,
    ) -> Self {
        let maximum_sessions = config.maximum_sessions;
        let (host_signals, _) = broadcast::channel(HOST_SIGNAL_CAPACITY);
        Self {
            factory,
            runtime,
            config,
            sessions: Arc::new(StdMutex::new(SessionRegistry::default())),
            lifecycle_gate: Arc::new(RwLock::new(())),
            shutdown_gate: Arc::new(Mutex::new(())),
            shutting_down: Arc::new(AtomicBool::new(false)),
            shutdown_complete: Arc::new(AtomicBool::new(false)),
            shutdown_cancel: CancellationToken::new(),
            pending_creates: Arc::new(AtomicUsize::new(0)),
            pending_create_changed: Arc::new(Notify::new()),
            session_slots: Arc::new(Semaphore::new(maximum_sessions)),
            output_recorder: None,
            pending_cleanup: Arc::new(Mutex::new(HashMap::new())),
            pending_cleanup_gate: Arc::new(Mutex::new(())),
            create_tasks: TaskTracker::new(),
            auto_reconnect_enabled: Arc::new(AtomicBool::new(false)),
            auto_reconnect_policy: AutoReconnectPolicy::default(),
            host_reconnect_coordinator: HostReconnectCoordinator::default(),
            host_signals,
        }
    }

    /// The output stream is injected into a bounded recorder. The VT reader only attempts to add data to the queue, without waiting for the log data to be written to disk.
    ///
    /// @author kongweiguang
    pub fn with_output_recorder(mut self, recorder: Arc<dyn SessionOutputRecorder>) -> Self {
        self.output_recorder = Some(recorder);
        self
    }

    /// Create a transport through the factory mechanism, and then use a unified approach to register the attachment path and initiate the reader task.
    ///
    /// @author kongweiguang
    pub async fn create(&self, request: CreateSessionRequest) -> AppResult<SessionInfo> {
        self.create_cancellable(request, CancellationToken::new())
            .await
    }

    /// Combine the caller's cancel operation with the manager shutdown into the newly created token, ensuring that any unpublished resources are closed properly.
    ///
    /// @author kongweiguang
    pub async fn create_cancellable(
        &self,
        request: CreateSessionRequest,
        caller_cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        self.create_with_transport_factory(request, Arc::clone(&self.factory), caller_cancellation)
            .await
    }

    /// For internal recovery transactions only; explicit and automatic IDs share the same live/creating/cleanup reservation gate.
    ///
    /// @author kongweiguang
    pub async fn create_with_session_id(
        &self,
        request: CreateSessionRequest,
        session_id: SessionId,
        caller_cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        self.create_with_transport_factory_and_id(
            request,
            Arc::clone(&self.factory),
            caller_cancellation,
            Some(session_id),
        )
        .await
    }

    /// Hands the one-shot provider plus creation flow to a manager-owned task so the cleanup owner is retained even if the caller cancels or drops.
    ///
    /// The system obtains the necessary permissions before creating tasks, and registers these
    /// tasks within the specified lifecycle gates. Once the “shutdown” gate is passed, no new tasks
    /// can proceed beyond these gates during the scanning process. Unconfirmed release results
    /// continue to be executed in their original order, allowing the system to still take care of
    /// any late-transmitted tasks.
    ///
    /// @author kongweiguang
    pub async fn create_with_transport_factory(
        &self,
        request: CreateSessionRequest,
        factory: Arc<dyn SessionTransportFactory>,
        caller_cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        self.create_with_transport_factory_and_id(request, factory, caller_cancellation, None)
            .await
    }

    /// Reserve the target ID before the manager-owned task is initiated; the same gate will also reject IDs that have already been successfully published.
    ///
    /// @author kongweiguang
    pub(super) async fn create_with_transport_factory_and_id(
        &self,
        request: CreateSessionRequest,
        factory: Arc<dyn SessionTransportFactory>,
        caller_cancellation: CancellationToken,
        requested_session_id: Option<SessionId>,
    ) -> AppResult<SessionInfo> {
        if caller_cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端会话创建已取消"));
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AppError::conflict("终端 runtime 正在关闭"));
        }
        TerminalEngine::validate_size(request.size, self.config.terminal_limits)
            .map_err(engine_error)?;
        let cancel = self.shutdown_cancel.child_token();
        let pending = self.register_pending_creation(cancel.clone()).await?;
        let session_id = requested_session_id.unwrap_or_default();
        let reservation = self.reserve_session_id(session_id.clone())?;
        let cleanup_deadline = Instant::now() + self.config.close_wait;
        tokio::select! {
            biased;
            _ = caller_cancellation.cancelled() => return Err(AppError::cancelled("终端会话创建已取消")),
            _ = cancel.cancelled() => return Err(AppError::conflict("终端 runtime 正在关闭")),
            result = self.retry_all_pending_cleanup(cleanup_deadline) => result?,
        }
        let permit = Arc::clone(&self.session_slots)
            .try_acquire_owned()
            .map_err(|_| AppError::conflict("终端会话数量已达到上限"))?;
        let (mut result_sender, mut result_receiver) = oneshot::channel();
        let (ack_sender, ack_receiver) = oneshot::channel();
        let manager = self.clone();
        let worker_token = caller_cancellation.child_token();
        let open_context = SessionOpenContext {
            session_id,
            reservation: Some(reservation),
            slot: Some(permit),
            cancellations: SessionOpenCancellation {
                runtime: cancel,
                caller: worker_token.clone(),
            },
        };
        let _publication = self.lifecycle_gate.read().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AppError::conflict("终端 runtime 正在关闭"));
        }
        self.create_tasks.spawn_on(async move {
            let mut operation =
                Box::pin(manager.create_with_permit(request, factory, open_context, pending));
            let result = tokio::select! {
                biased;
                result = &mut operation => result,
                _ = result_sender.closed() => {
                    worker_token.cancel();
                    operation.await
                }
            };
            let abandoned_session = result
                .as_ref()
                .ok()
                .map(|info| info.session_id.clone());
            match result_sender.send(result) {
                Ok(()) => {
                    let acknowledged = tokio::select! {
                        biased;
                        result = ack_receiver => result.is_ok(),
                        _ = manager.shutdown_cancel.cancelled() => false,
                    };
                    if !acknowledged
                        && let Some(session_id) = abandoned_session
                        && let Err(error) = manager
                            .close_until(
                                session_id.clone(),
                                Instant::now() + manager.config.close_wait,
                            )
                            .await
                    {
                        tracing::error!(
                            session_id = %session_id,
                            error = %error,
                            "terminal create response was abandoned and cleanup remains pending"
                        );
                    }
                }
                Err(Ok(info)) => {
                    if let Err(error) = manager
                        .close_until(info.session_id, Instant::now() + manager.config.close_wait)
                        .await
                    {
                        tracing::error!(error = %error, "abandoned terminal create could not be closed");
                    }
                }
                Err(Err(error)) => {
                    tracing::debug!(error = %error, "terminal create caller dropped before result");
                }
            }
        }, &self.runtime);
        drop(_publication);

        tokio::select! {
            biased;
            result = &mut result_receiver => {
                let result = result.map_err(|_| AppError::infrastructure("终端创建任务意外结束"))?;
                let _ = ack_sender.send(());
                if let Ok(info) = &result
                    && let SessionTarget::Ssh(target) = &info.target
                {
                    self.host_reconnect_coordinator
                        .clear_cooldown(&target.host_id);
                }
                result
            }
            _ = caller_cancellation.cancelled() => Err(AppError::cancelled("终端会话创建已取消")),
        }
    }

    /// Checks live, creating and pending cleanup then registers the ID in one pass; the lock never spans provider or async calls.
    ///
    /// @author kongweiguang
    pub(super) fn reserve_session_id(
        &self,
        session_id: SessionId,
    ) -> AppResult<Arc<SessionIdReservation>> {
        let mut registry = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if registry.live.contains_key(&session_id)
            || registry.creating.contains(&session_id)
            || registry.pending_cleanup.contains(&session_id)
            || registry.published_ids.contains(&session_id)
        {
            return Err(AppError::conflict("终端会话 ID 已被占用或仍待清理"));
        }
        registry.creating.insert(session_id.clone());
        Ok(Arc::new(SessionIdReservation {
            registry: Arc::clone(&self.sessions),
            session_id,
            armed: AtomicBool::new(true),
        }))
    }

    /// Passes the same open context through the manager-owned task and delivers the first-frame palette to attach together, avoiding splitting ID, permit and cancel/cleanup ownership.
    ///
    /// @author kongweiguang
    pub(super) async fn create_with_permit(
        &self,
        request: CreateSessionRequest,
        factory: Arc<dyn SessionTransportFactory>,
        open_context: SessionOpenContext,
        mut pending: PendingCreationGuard,
    ) -> AppResult<SessionInfo> {
        let (transport, open_context) = self
            .open_transport_cancellable(
                factory.as_ref(),
                &request.target,
                request.size,
                open_context,
            )
            .await?;
        let result = self
            .attach_with_permit(
                AttachTransportRequest {
                    target: request.target,
                    owner: request.owner,
                    size: request.size,
                    initial_palette: request.initial_palette,
                },
                transport,
                open_context,
            )
            .await;
        if result.is_ok() {
            pending.disarm();
        }
        result
    }

    /// Attaches the transport after the close gate and capacity permit are confirmed, atomically converting the context reservation to live;
    /// The engine applies the first-frame palette before the reader starts; if the internal context lacks a required owner, the already-opened transport is cleaned up first.
    ///
    /// @author kongweiguang
    pub(super) async fn attach_with_permit(
        &self,
        request: AttachTransportRequest,
        transport: SessionTransport,
        mut open_context: SessionOpenContext,
    ) -> AppResult<SessionInfo> {
        let session_id = open_context.session_id.clone();
        let reservation = match open_context.reservation.clone() {
            Some(reservation) => reservation,
            None => {
                return Err(self
                    .cleanup_unpublished_transport_with_reservation(
                        session_id,
                        Arc::clone(&transport.control),
                        open_context.slot.take(),
                        AppError::infrastructure("终端创建上下文缺少 ID reservation"),
                        None,
                    )
                    .await);
            }
        };
        let permit = match open_context.slot.take() {
            Some(permit) => permit,
            None => {
                return Err(self
                    .cleanup_unpublished_transport_with_reservation(
                        session_id,
                        Arc::clone(&transport.control),
                        None,
                        AppError::infrastructure("终端创建上下文缺少 capacity permit"),
                        Some(reservation),
                    )
                    .await);
            }
        };
        let cancellation = open_context.cancellations.runtime.clone();
        let caller_cancellation = open_context.cancellations.caller.clone();
        if cancellation.is_cancelled()
            || caller_cancellation.is_cancelled()
            || self.shutting_down.load(Ordering::Acquire)
        {
            let primary = if caller_cancellation.is_cancelled() {
                AppError::cancelled("终端会话创建已取消")
            } else {
                AppError::conflict("终端 runtime 正在关闭")
            };
            cancellation.cancel();
            return Err(self
                .cleanup_unpublished_transport_with_reservation(
                    session_id,
                    Arc::clone(&transport.control),
                    Some(permit),
                    primary,
                    Some(Arc::clone(&reservation)),
                )
                .await);
        }
        let resize_policy = match transport.control.terminal_resize_capability() {
            TerminalResizeCapability::Generic => TerminalResizePolicy::Generic,
            TerminalResizeCapability::WindowsConPty => TerminalResizePolicy::ConPty,
        };
        let engine = match TerminalEngine::new_with_resize_policy(
            session_id.clone(),
            request.size,
            self.config.terminal_limits,
            resize_policy,
        ) {
            Ok(engine) => engine,
            Err(error) => {
                return Err(self
                    .cleanup_unpublished_transport_with_reservation(
                        session_id,
                        Arc::clone(&transport.control),
                        Some(permit),
                        engine_error(error),
                        Some(Arc::clone(&reservation)),
                    )
                    .await);
            }
        };
        let mut engine = engine;
        if let Some(palette) = request.initial_palette {
            engine.set_palette(palette);
        }
        let resized = tokio::select! {
            _ = caller_cancellation.cancelled() => {
                cancellation.cancel();
                return Err(self.cleanup_unpublished_transport_with_reservation(
                    session_id,
                    Arc::clone(&transport.control),
                    Some(permit),
                    AppError::cancelled("终端会话创建已取消"),
                    Some(Arc::clone(&reservation)),
                ).await);
            }
            _ = cancellation.cancelled() => {
                return Err(self.cleanup_unpublished_transport_with_reservation(
                    session_id,
                    Arc::clone(&transport.control),
                    Some(permit),
                    AppError::conflict("终端 runtime 正在关闭"),
                    Some(Arc::clone(&reservation)),
                ).await);
            }
            result = transport.control.resize(request.size) => result,
        };
        if let Err(error) = resized {
            return Err(self
                .cleanup_unpublished_transport_with_reservation(
                    session_id,
                    Arc::clone(&transport.control),
                    Some(permit),
                    error,
                    Some(Arc::clone(&reservation)),
                )
                .await);
        }

        let info = SessionInfo {
            session_id: session_id.clone(),
            target: request.target,
            owner: request.owner,
            size: request.size,
            lifecycle: SessionLifecycle::Running,
            exit_status: None,
        };
        let (changes, receiver) = watch::channel(SessionChange {
            revision: 0,
            kind: SessionChangeKind::Lifecycle,
        });
        drop(receiver);
        let (shell_events, unused_shell_receiver) = broadcast::channel(SHELL_EVENT_CAPACITY);
        drop(unused_shell_receiver);
        let coalesce_cursor = conpty_output_coalescer::enabled(&info.target, &transport);
        let shell_dialect = transport.shell_dialect;
        let process_id = transport.process_id;
        let shell_integration_enabled = transport.shell_integration_enabled;
        let session = Arc::new(ManagedSession {
            session_id: session_id.clone(),
            transport_generation: AtomicU64::new(1),
            retiring_transport_generation: Mutex::new(None),
            resize_diagnostic_session_sequence: NEXT_RESIZE_DIAGNOSTIC_SESSION_SEQUENCE
                .fetch_add(1, Ordering::Relaxed),
            resize_diagnostic_generation: AtomicU64::new(0),
            resize_diagnostic_cpr_generation: AtomicU64::new(0),
            resize_diagnostic_reader_budget: AtomicU64::new(0),
            native_exit_deadline: Mutex::new(None),
            process_id: RwLock::new(process_id),
            shell_integration_enabled: RwLock::new(shell_integration_enabled),
            state: Mutex::new(SessionState {
                engine,
                info: info.clone(),
                close_history_proof: None,
            }),
            writer: Mutex::new(transport.writer),
            writer_shutdown: AtomicBool::new(false),
            control: RwLock::new(Arc::clone(&transport.control)),
            cancellation: Mutex::new(cancellation.clone()),
            changes,
            host_signals: HostSignalPublisher::new(self.host_signals.clone()),
            input_gate: Mutex::new(()),
            zmodem: Mutex::default(),
            shell_session_generation: AtomicU64::new(0),
            frame_slot: FrameSlot::new(),
            shell_integration: Mutex::new(ShellIntegrationState::default()),
            shell_editing: Arc::new(StdMutex::new(editing_runtime::EditingRuntime::new(
                1,
                transport.shell_editing_nonce,
            ))),
            shell_events,
            shell_dialect: RwLock::new(shell_dialect),
            operation_gate: Mutex::new(()),
            child_exit_task: Mutex::new(None),
            reader_task: Mutex::new(None),
            output_sequence: AtomicU64::new(0),
            auto_reconnect: Mutex::new(AutoReconnectRuntime::default()),
            auto_reconnect_changed: Notify::new(),
            _slot: permit,
        });
        {
            let mut state = session.state.lock().await;
            publish_frame_now(&session, &mut state, SessionChangeKind::Lifecycle);
        }
        let generation = session.transport_generation.load(Ordering::Acquire);
        let child_exit_task = self.spawn_child_exit_observer(
            Arc::clone(&session),
            Arc::clone(&transport.control),
            generation,
        );
        *session.child_exit_task.lock().await = Some(child_exit_task);
        let reader_task = self.spawn_reader(
            Arc::clone(&session),
            transport.reader,
            cancellation.clone(),
            Arc::clone(&transport.control),
            generation,
            coalesce_cursor,
        );
        *session.reader_task.lock().await = Some(reader_task);
        let publication = tokio::select! {
            _ = caller_cancellation.cancelled() => None,
            _ = cancellation.cancelled() => None,
            guard = self.lifecycle_gate.read() => Some(guard),
        };
        let Some(_publication) = publication else {
            cancellation.cancel();
            let primary = if caller_cancellation.is_cancelled() {
                AppError::cancelled("终端会话创建已取消")
            } else {
                AppError::conflict("终端 runtime 正在关闭")
            };
            return Err(self
                .cleanup_unpublished_session(session, primary, Some(Arc::clone(&reservation)))
                .await);
        };
        if self.shutting_down.load(Ordering::Acquire)
            || cancellation.is_cancelled()
            || caller_cancellation.is_cancelled()
        {
            drop(_publication);
            cancellation.cancel();
            let primary = if caller_cancellation.is_cancelled() {
                AppError::cancelled("终端会话创建已取消")
            } else {
                AppError::conflict("终端 runtime 正在关闭")
            };
            return Err(self
                .cleanup_unpublished_session(session, primary, Some(Arc::clone(&reservation)))
                .await);
        }
        if self.shutting_down.load(Ordering::Acquire)
            || cancellation.is_cancelled()
            || caller_cancellation.is_cancelled()
        {
            drop(_publication);
            cancellation.cancel();
            let primary = if caller_cancellation.is_cancelled() {
                AppError::cancelled("终端会话创建已取消")
            } else {
                AppError::conflict("终端 runtime 正在关闭")
            };
            return Err(self
                .cleanup_unpublished_session(session, primary, Some(Arc::clone(&reservation)))
                .await);
        }
        if let Err(error) = reservation.publish(Arc::clone(&session)) {
            drop(_publication);
            cancellation.cancel();
            return Err(self
                .cleanup_unpublished_session(session, error, Some(reservation))
                .await);
        }
        // Only when the session is officially released will the corresponding transport be registered; in case of failure, the original control handle will still be reclaimed.
        let shell_generation = session.shell_integration.lock().await.session_generation;
        transport
            .control
            .bind_session(&session_id, shell_generation);
        drop(_publication);
        Ok(session.state.lock().await.info.clone())
    }

    /// Only the operations being created are registered within the short lifecycle of the gate, allowing the shutdown to be canceled later and waiting for them to complete their cleanup.
    ///
    /// @author kongweiguang
    pub(super) async fn register_pending_creation(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<PendingCreationGuard> {
        let _publication = self.lifecycle_gate.read().await;
        if self.shutting_down.load(Ordering::Acquire) || cancellation.is_cancelled() {
            return Err(AppError::conflict("终端 runtime 正在关闭"));
        }
        self.pending_creates.fetch_add(1, Ordering::AcqRel);
        if self.shutting_down.load(Ordering::Acquire) || cancellation.is_cancelled() {
            self.pending_creates.fetch_sub(1, Ordering::AcqRel);
            self.pending_create_changed.notify_waiters();
            return Err(AppError::conflict("终端 runtime 正在关闭"));
        }
        Ok(PendingCreationGuard {
            manager: self.clone(),
            cancellation,
            armed: true,
        })
    }

    /// Keeps caller-first cancellation semantics; the open context lets the cleanup owner transfer in sync with ID/permit.
    ///
    /// @author kongweiguang
    pub(super) async fn open_transport_cancellable(
        &self,
        factory: &dyn SessionTransportFactory,
        target: &SessionTarget,
        size: TerminalSize,
        mut open_context: SessionOpenContext,
    ) -> AppResult<(SessionTransport, SessionOpenContext)> {
        let cancellation = open_context.cancellations.runtime.clone();
        let caller_cancellation = open_context.cancellations.caller.clone();
        let session_id = open_context.session_id.clone();
        let reservation = open_context.reservation.clone();
        let mut slot = open_context.slot.take();
        if caller_cancellation.is_cancelled() {
            cancellation.cancel();
            return Err(AppError::cancelled("终端会话创建已取消"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::conflict("终端 runtime 正在关闭"));
        }
        let provider_cancellation = CancellationToken::new();
        let mut opening = Box::pin(factory.open(target, size, provider_cancellation.clone()));
        let cancelled = tokio::select! {
            biased;
            result = &mut opening => {
                return match result {
                    Ok(transport) if !caller_cancellation.is_cancelled() && !cancellation.is_cancelled() => {
                        open_context.slot = slot.take();
                        Ok((transport, open_context))
                    }
                    Ok(transport) => {
                        let primary = if caller_cancellation.is_cancelled() {
                            AppError::cancelled("终端会话创建已取消")
                        } else {
                            AppError::conflict("终端 runtime 正在关闭")
                        };
                        cancellation.cancel();
                        Err(self.cleanup_unpublished_transport_with_reservation(
                            session_id.clone(),
                            Arc::clone(&transport.control),
                            slot.take(),
                            primary,
                            reservation.clone(),
                        ).await)
                    }
                    Err(error) if caller_cancellation.is_cancelled() => Err(self.cleanup_failed_open(
                        session_id.clone(),
                        error,
                        slot.take(),
                        Some(AppError::cancelled("终端会话创建已取消")),
                        reservation.clone(),
                    ).await),
                    Err(error) if cancellation.is_cancelled() => Err(self.cleanup_failed_open(
                        session_id.clone(),
                        error,
                        slot.take(),
                        Some(AppError::conflict("终端 runtime 正在关闭")),
                        reservation.clone(),
                    ).await),
                    Err(error) => Err(self.cleanup_failed_open(
                        session_id.clone(), error, slot.take(), None, reservation.clone(),
                    ).await),
                };
            }
            _ = caller_cancellation.cancelled() => AppError::cancelled("终端会话创建已取消"),
            _ = cancellation.cancelled() => AppError::conflict("终端 runtime 正在关闭"),
        };
        cancellation.cancel();
        provider_cancellation.cancel();
        match opening.await {
            Ok(transport) => Err(self
                .cleanup_unpublished_transport_with_reservation(
                    session_id.clone(),
                    Arc::clone(&transport.control),
                    slot.take(),
                    cancelled,
                    reservation.clone(),
                )
                .await),
            Err(error) => Err(self
                .cleanup_failed_open(
                    session_id.clone(),
                    error,
                    slot.take(),
                    Some(cancelled),
                    reservation,
                )
                .await),
        }
    }

    /// Use Notify to avoid polling, and wait within the unified shutdown deadline for registered creation processes to release resources.
    ///
    /// @author kongweiguang
    pub(super) async fn wait_for_pending_creates(&self, deadline: Instant) -> bool {
        loop {
            let changed = self.pending_create_changed.notified();
            if self.pending_creates.load(Ordering::Acquire) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return self.pending_creates.load(Ordering::Acquire) == 0;
            }
        }
    }

    /// Query the explicit ID and clone the handle only during the short registry critical section. Subsequent asynchronous operations do not occupy the registration lock.
    ///
    /// @author kongweiguang
    pub(super) async fn session(&self, session_id: &SessionId) -> AppResult<Arc<ManagedSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .live
            .get(session_id)
            .cloned()
            .ok_or_else(|| AppError::not_found("终端会话不存在"))
    }

    /// Use the absolute deadline provided by the desktop combination root to complete the integration of all transport and log writers.
    ///
    /// @author kongweiguang
    pub async fn close_all_until(&self, deadline: Instant) -> AppResult<()> {
        close_all_until(self, deadline).await
    }
}
