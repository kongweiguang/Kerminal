//! 会话注册表、ID 墓碑预留、打开/附着编排与自动重连监督。
//!
//! @author kongweiguang

use super::*;

/// 桌面、MCP、Agent 和运维操作共享的唯一 SessionService 实例。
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

/// live、creating、pending-cleanup 与已发布 ID 墓碑必须在同一短临界区内维护。
///
/// @author kongweiguang
#[derive(Default)]
pub(super) struct SessionRegistry {
    pub(super) live: HashMap<SessionId, Arc<ManagedSession>>,
    pub(super) creating: HashSet<SessionId>,
    pub(super) pending_cleanup: HashSet<SessionId>,
    /// 一旦发布就不复用 ID，避免旧 binding 与同 owner 的新会话发生 ABA。
    pub(super) published_ids: HashSet<SessionId>,
}

/// 由 manager-owned 创建任务持有；发布成功或清理 owner 接管前不可释放 ID。
///
/// @author kongweiguang
pub(super) struct SessionIdReservation {
    pub(super) registry: Arc<StdMutex<SessionRegistry>>,
    pub(super) session_id: SessionId,
    pub(super) armed: AtomicBool,
}

impl SessionIdReservation {
    /// 在同一 registry 锁下把创建 reservation 原子转换为唯一 live owner，并留下永久墓碑。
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
    /// future 失败或取消时释放创建标记；待清理 owner 通过 Arc 延长本 guard 生命周期。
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

/// 保留 runtime 与调用方两种取消来源；拥有或借用同一对 token，不创建子 token 或合并取消语义。
///
/// @author kongweiguang
pub(super) struct SessionOpenCancellation<T> {
    pub(super) runtime: T,
    pub(super) caller: T,
}

/// 一次 transport open 的 session 身份、清理资源与取消源保持同一所有权包络。
///
/// @author kongweiguang
pub(super) struct SessionOpenContext {
    pub(super) session_id: SessionId,
    pub(super) reservation: Option<Arc<SessionIdReservation>>,
    pub(super) slot: Option<OwnedSemaphorePermit>,
    pub(super) cancellations: SessionOpenCancellation<CancellationToken>,
}

impl SessionManager {
    /// 注入 transport provider、应用 runtime 和明确的资源预算；可直接包装为 `Arc<dyn SessionService>`。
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

    /// 注入有界原始输出 recorder；VT reader 只尝试入队，不等待日志磁盘写入。
    ///
    /// @author kongweiguang
    pub fn with_output_recorder(mut self, recorder: Arc<dyn SessionOutputRecorder>) -> Self {
        self.output_recorder = Some(recorder);
        self
    }

    /// 通过 factory 建立 transport，再由统一 attach 路径登记和启动 reader task。
    ///
    /// @author kongweiguang
    pub async fn create(&self, request: CreateSessionRequest) -> AppResult<SessionInfo> {
        self.create_cancellable(request, CancellationToken::new())
            .await
    }

    /// 将调用方取消与 manager shutdown 合并为本次创建的 token，并保证未发布资源被关闭。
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

    /// 仅供内部恢复事务使用；显式 ID 与自动 ID 共享同一 live/creating/cleanup reservation gate。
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

    /// 把单次 provider 与创建流程交给 manager-owned task，调用方取消或 drop 时仍保留清理 owner。
    ///
    /// 创建前先取得容量 permit，且在生命周期读门禁内登记任务；shutdown 写门禁通过后不会再有新任务越过扫描。
    /// 未确认的发布结果仍按原顺序关闭，保留 manager 对迟到 transport 的清理所有权。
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

    /// 在 manager-owned task 启动前预留目标 ID；同一门禁也拒绝成功发布过的 ID。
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

    /// 检查 live、creating 与 pending cleanup 并一次登记 ID；锁不跨越 provider 或异步调用。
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

    /// 在 manager-owned task 中传递同一 open context，并把首帧 palette 一起送到 attach，避免拆散 ID、permit 与取消/清理 owner。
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

    /// 在关闭门禁与容量 permit 已确认后接入 transport，并原子地把 context reservation 转成 live；
    /// engine 在 reader 启动前应用首帧 palette；若内部上下文缺少必需 owner，则先清理已打开的 transport。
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
        // 只有 session 已正式发布才登记对应的 transport；失败路径仍由原控制句柄回收。
        let shell_generation = session.shell_integration.lock().await.session_generation;
        transport
            .control
            .bind_session(&session_id, shell_generation);
        drop(_publication);
        Ok(session.state.lock().await.info.clone())
    }

    /// 仅在短生命周期门禁内登记正在创建的操作，让 shutdown 可以随后取消并等待它们收尾。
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

    /// 保留 caller 优先的取消判定；open context 让清理 owner 与 ID/permit 同步转移。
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

    /// 以 Notify 避免轮询，在统一 shutdown deadline 内等待已登记的创建流程释放资源。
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

    /// 查询显式 ID 并只在短 registry 临界区克隆 handle，后续异步操作不占用注册锁。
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

    /// 使用桌面组合根提供的绝对 deadline 收拢所有 transport 与日志 writer。
    ///
    /// @author kongweiguang
    pub async fn close_all_until(&self, deadline: Instant) -> AppResult<()> {
        close_all_until(self, deadline).await
    }
}
