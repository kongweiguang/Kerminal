//! Each plugin has a managed actor responsible for generation, heartbeat, and limited crash recovery.
//! @author kongweiguang

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    executor::ApplicationTaskExecutor,
    plugin_ports::{
        PluginHostRouter, PluginProcessMessage, PluginProcessPort, PluginResponseObserver,
    },
};
use kerminal_domain::plugins::{PluginId, PluginRuntimeState};
use serde_json::{Value, json};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot},
    time::{Instant as TokioInstant, sleep_until, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{
    process::{FailedProcess, OneshotProcessSpec, PluginProcess, PluginProcessSpec, StartFailure},
    rpc::{RouterSlot, RpcConnection},
};

/// The number of controlled sub-procedures that a single Oneshot plugin allows to run simultaneously.
pub const ONESHOT_PER_PLUGIN_CONCURRENCY: usize = 4;
/// The maximum total number of concurrent sub-pro processes that all OneShot plugins can use simultaneously.
pub const ONESHOT_GLOBAL_CONCURRENCY: usize = 16;

/// All windows share the same supervisor. Plugins can only search among the frozen startup configurations.
pub struct ProcessSupervisor {
    slots: BTreeMap<PluginId, Arc<Slot>>,
    oneshot_slots: BTreeMap<PluginId, Arc<OneshotSlot>>,
    oneshot_global_limit: Arc<Semaphore>,
    oneshot_tasks: TaskTracker,
    oneshot_shutdown: CancellationToken,
    oneshot_shutdown_deadline: Arc<Mutex<Option<Instant>>>,
    pending_oneshot_cleanups: Arc<Mutex<Vec<FailedProcess>>>,
    router: RouterSlot,
    events: broadcast::Sender<PluginProcessMessage>,
    executor: ApplicationTaskExecutor,
    stopping: AtomicBool,
}

struct Slot {
    spec: PluginProcessSpec,
    state: Mutex<PluginRuntimeState>,
    connection: Mutex<Option<(u64, RpcConnection)>>,
    sender: Mutex<Option<mpsc::Sender<Control>>>,
}

struct OneshotSlot {
    spec: PluginProcessSpec,
    timeout: Option<Duration>,
    semaphore: Arc<Semaphore>,
}

/// Encapsulates parameters related to the execution of One-Shot plugins, preventing excessive expansion of internal scheduling parameters.
///
/// @author kongweiguang
struct OneshotRunRequest<'a> {
    slot: Arc<OneshotSlot>,
    generation: u64,
    method: &'a str,
    params: Value,
    deadline: Instant,
    cancellation: CancellationToken,
    observer: Option<PluginResponseObserver>,
}

enum Control {
    Activate {
        deadline: Instant,
        retry: bool,
        reply: oneshot::Sender<AppResult<u64>>,
    },
    Shutdown {
        deadline: Instant,
        reply: oneshot::Sender<AppResult<()>>,
    },
    RestartStop {
        deadline: Instant,
        reply: oneshot::Sender<AppResult<()>>,
    },
    HeartbeatFailed(u64),
}

type ActivationWaiter = (Instant, oneshot::Sender<AppResult<u64>>);

enum StartOutcome {
    Ready(PluginProcess),
    Failed(StartFailure),
    Stopped {
        owner: Option<FailedProcess>,
        reply: Option<oneshot::Sender<AppResult<()>>>,
        result: AppResult<()>,
    },
}

enum HandshakeOutcome {
    Finished(AppResult<()>),
    Interrupted(Instant, Option<oneshot::Sender<AppResult<()>>>),
}

impl ProcessSupervisor {
    /// Both the creation of directories and the activation of actors are delayed until the time of activation. As a result, declarative plugins will not initiate processes without reason.
    pub fn new(
        specs: Vec<PluginProcessSpec>,
        executor: ApplicationTaskExecutor,
    ) -> AppResult<Self> {
        Self::new_with_oneshot(specs, Vec::new(), executor)
    }

    /// At the same time, freeze both Sidecar and OneShot startup specifications to ensure that both operating modes share the same host routing and end-time.
    ///
    /// @author kongweiguang
    pub fn new_with_oneshot(
        sidecar_specs: Vec<PluginProcessSpec>,
        oneshot_specs: Vec<OneshotProcessSpec>,
        executor: ApplicationTaskExecutor,
    ) -> AppResult<Self> {
        let (events, _) = broadcast::channel(256);
        let mut slots = BTreeMap::new();
        for spec in sidecar_specs {
            spec.validate()?;
            let id = spec.id.clone();
            let slot = Slot {
                spec,
                state: Mutex::new(PluginRuntimeState::Idle),
                connection: Mutex::new(None),
                sender: Mutex::new(None),
            };
            if slots.insert(id, Arc::new(slot)).is_some() {
                return Err(AppError::conflict("插件进程配置重复"));
            }
        }
        let supervisor = Self {
            slots,
            oneshot_slots: BTreeMap::new(),
            oneshot_global_limit: Arc::new(Semaphore::new(ONESHOT_GLOBAL_CONCURRENCY)),
            oneshot_tasks: TaskTracker::new(),
            oneshot_shutdown: CancellationToken::new(),
            oneshot_shutdown_deadline: Arc::new(Mutex::new(None)),
            pending_oneshot_cleanups: Arc::new(Mutex::new(Vec::new())),
            router: Arc::new(Mutex::new(None)),
            events,
            executor,
            stopping: AtomicBool::new(false),
        };
        supervisor.with_oneshot_specs(oneshot_specs)
    }

    /// Please update the specifications of the OneShot plugin. It is necessary to maintain compatibility with the existing `new()` signature, while avoiding duplicate registrations with Sidecar.
    ///
    /// @author kongweiguang
    pub fn with_oneshot_specs(mut self, specs: Vec<OneshotProcessSpec>) -> AppResult<Self> {
        for spec in specs {
            spec.process.validate()?;
            let id = spec.process.id.clone();
            if self.slots.contains_key(&id) || self.oneshot_slots.contains_key(&id) {
                return Err(AppError::conflict("插件进程配置重复"));
            }
            self.oneshot_slots.insert(
                id,
                Arc::new(OneshotSlot {
                    spec: spec.process,
                    timeout: spec.timeout,
                    semaphore: Arc::new(Semaphore::new(ONESHOT_PER_PLUGIN_CONCURRENCY)),
                }),
            );
        }
        Ok(self)
    }

    /// Only by explicitly retrying can the failed status be cleared; normal calls will not automatically trigger the failed plugins repeatedly.
    pub async fn retry(&self, plugin: &PluginId, deadline: Instant) -> AppResult<u64> {
        if self.oneshot_slots.contains_key(plugin) {
            if self.stopping.load(Ordering::Acquire) {
                return Err(AppError::cancelled("插件服务正在关闭"));
            }
            return Ok(0);
        }
        self.activate_inner(plugin, deadline, true).await
    }

    /// The plugin identity is matched precisely. Static plugins that are not configured for use in processes will not be implicitly launched for other targets.
    fn slot(&self, plugin: &PluginId) -> AppResult<Arc<Slot>> {
        self.slots
            .get(plugin)
            .cloned()
            .ok_or_else(|| AppError::not_found("插件进程"))
    }

    /// It is necessary to distinguish between the slots that are always available in Sidecar, and those that operate on a per-event basis.
    ///
    /// @author kongweiguang
    fn oneshot_slot(&self, plugin: &PluginId) -> Option<Arc<OneshotSlot>> {
        self.oneshot_slots.get(plugin).cloned()
    }

    /// Cancel a single Oneshot plugin call: Subject to a maximum concurrency limit of 4 for each
    /// plugin and 16 for the global level, this operation is protected by timeout/cancel
    /// mechanisms. During the process, bidirectional JSON-RPC Host APIs are supported. After
    /// completion, the child process tree is completely reclaimed according to the specified time,
    /// and a cleanup error is returned.
    ///
    /// @author kongweiguang
    async fn run_oneshot(&self, request: OneshotRunRequest<'_>) -> AppResult<Value> {
        let OneshotRunRequest {
            slot,
            generation,
            method,
            params,
            deadline,
            cancellation,
            observer,
        } = request;
        if generation != 0 {
            return Err(stale());
        }
        if self.stopping.load(Ordering::Acquire) || self.oneshot_shutdown.is_cancelled() {
            return Err(AppError::cancelled("插件服务正在关闭"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件请求已取消"));
        }
        let effective_deadline = slot
            .timeout
            .map_or(deadline, |timeout| deadline.min(Instant::now() + timeout));
        if Instant::now() >= effective_deadline {
            return Err(AppError::timeout("插件请求"));
        }
        let plugin_permit = acquire_oneshot_permit(
            &slot.semaphore,
            effective_deadline,
            &cancellation,
            &self.oneshot_shutdown,
        )
        .await?;
        let global_permit = acquire_oneshot_permit(
            &self.oneshot_global_limit,
            effective_deadline,
            &cancellation,
            &self.oneshot_shutdown,
        )
        .await?;
        if self.stopping.load(Ordering::Acquire) || self.oneshot_shutdown.is_cancelled() {
            return Err(AppError::cancelled("插件服务正在关闭"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件请求已取消"));
        }
        if Instant::now() >= effective_deadline {
            return Err(AppError::timeout("插件请求"));
        }
        let (mut reply_tx, reply_rx) = oneshot::channel();
        let method = method.to_owned();
        let router = Arc::clone(&self.router);
        let shutdown_cancel = self.oneshot_shutdown.clone();
        let shutdown_deadline_slot = Arc::clone(&self.oneshot_shutdown_deadline);
        let pending_cleanups_slot = Arc::clone(&self.pending_oneshot_cleanups);
        let caller_cancel = cancellation.clone();
        self.oneshot_tasks.spawn(async move {
            let _plugin_permit = plugin_permit;
            let _global_permit = global_permit;
            let mut process = match PluginProcess::spawn(&slot.spec, 0, router).await {
                Ok(process) => process,
                Err(mut failure) => {
                    if let Some(mut owner) = failure.owner.take() {
                        let reap_deadline = shutdown_reap_deadline(
                            &shutdown_deadline_slot,
                            Instant::now() + Duration::from_secs(2),
                        );
                        if let Err(error) = owner.force_stop(reap_deadline).await {
                            tracing::warn!(
                                event = "PLUGIN_ONESHOT_SPAWN_REAP_FAILED",
                                plugin = %slot.spec.id,
                                code = error.public_code().as_str(),
                            );
                            push_pending_oneshot_cleanup(&pending_cleanups_slot, owner);
                        }
                    }
                    let _ = reply_tx.send(Err(failure.error));
                    return;
                }
            };
            let exec_cancel = CancellationToken::new();
            let outcome = {
                let rpc_future = process.rpc.request_inner(
                    &method,
                    params,
                    effective_deadline,
                    exec_cancel.clone(),
                    observer,
                );
                tokio::pin!(rpc_future);
                tokio::select! {
                    biased;
                    _ = caller_cancel.cancelled() => {
                        exec_cancel.cancel();
                        Err(AppError::cancelled("插件请求已取消"))
                    }
                    _ = shutdown_cancel.cancelled() => {
                        exec_cancel.cancel();
                        Err(AppError::cancelled("插件服务正在关闭"))
                    }
                    _ = reply_tx.closed() => {
                        exec_cancel.cancel();
                        Err(AppError::cancelled("插件调用方已取消"))
                    }
                    _ = sleep_until(TokioInstant::from_std(effective_deadline)) => {
                        exec_cancel.cancel();
                        Err(AppError::timeout("插件请求"))
                    }
                    result = &mut rpc_future => result,
                }
            };
            let grace_deadline = if outcome.is_ok() {
                effective_deadline
            } else {
                Instant::now()
            };
            let default_reap = if shutdown_cancel.is_cancelled() || outcome.is_err() {
                // When the service is suspended, the caller cancels it, or it fails due to a timeout/cancellation, the reclamation budget will be forcibly reclaimed within 2 seconds. It will never be delayed due to a long effective_deadline.
                Instant::now() + Duration::from_secs(2)
            } else {
                effective_deadline.max(Instant::now() + Duration::from_secs(2))
            };
            let reap_deadline = shutdown_reap_deadline(&shutdown_deadline_slot, default_reap);
            if let Err(error) = process.finish_oneshot(grace_deadline, reap_deadline).await {
                tracing::warn!(
                    event = "PLUGIN_ONESHOT_REAP_FAILED",
                    plugin = %slot.spec.id,
                    code = error.public_code().as_str(),
                );
                push_pending_oneshot_cleanup(
                    &pending_cleanups_slot,
                    FailedProcess::Process(process),
                );
            }
            let _ = reply_tx.send(outcome);
        });
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AppError::cancelled("插件请求已取消")),
            _ = self.oneshot_shutdown.cancelled() => Err(AppError::cancelled("插件服务正在关闭")),
            result = reply_rx => result.map_err(|_| AppError::infrastructure("Oneshot 插件执行异常中止"))?,
        }
    }

    /// The first activation will register a permanent actor on the shared executor. It is not possible to recreate the actor after it has been disabled.
    fn sender(&self, slot: &Arc<Slot>) -> AppResult<mpsc::Sender<Control>> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(AppError::cancelled("插件服务正在关闭"));
        }
        let mut sender = slot
            .sender
            .lock()
            .map_err(|_| AppError::infrastructure("插件监督锁不可用"))?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(AppError::cancelled("插件服务正在关闭"));
        }
        if let Some(existing) = sender.as_ref() {
            return Ok(existing.clone());
        }
        let (created, receiver) = mpsc::channel(64);
        let actor_slot = Arc::clone(slot);
        let actor_sender = created.clone();
        let router = Arc::clone(&self.router);
        let events = self.events.clone();
        let executor = self.executor.clone();
        tokio::spawn(async move {
            let _ = executor
                .run(move |cancellation| async move {
                    actor(
                        actor_slot,
                        receiver,
                        actor_sender,
                        router,
                        events,
                        cancellation,
                    )
                    .await
                })
                .await;
        });
        *sender = Some(created.clone());
        Ok(created)
    }

    /// Both queue submission and result waiting follow the same deadline. The handshake deadline is not extended due to queuing delays.
    async fn activate_inner(
        &self,
        plugin: &PluginId,
        deadline: Instant,
        retry: bool,
    ) -> AppResult<u64> {
        let slot = self.slot(plugin)?;
        let sender = self.sender(&slot)?;
        let (reply, response) = oneshot::channel();
        timeout_at(
            TokioInstant::from_std(deadline),
            sender.send(Control::Activate {
                deadline,
                retry,
                reply,
            }),
        )
        .await
        .map_err(|_| AppError::timeout("插件启动排队"))?
        .map_err(|_| stale())?;
        timeout_at(TokioInstant::from_std(deadline), response)
            .await
            .map_err(|_| AppError::timeout("插件启动"))?
            .map_err(|_| stale())?
    }

    /// The generation of calls must be fixed during the process; after restarting, old calls cannot be transferred to new processes.
    fn connection(&self, plugin: &PluginId, generation: u64) -> AppResult<RpcConnection> {
        let slot = self.slot(plugin)?;
        let connection = slot.connection.lock().map_err(|_| stale())?;
        connection
            .as_ref()
            .filter(|(current, _)| *current == generation)
            .map(|(_, rpc)| rpc.clone())
            .ok_or_else(stale)
    }
}

/// During the startup process, handling closures and concurrent activations continues. Canceling the handshake will not cause any already started processes to be lost.
async fn start_attempt(
    slot: &Slot,
    generation: u64,
    router: RouterSlot,
    deadline: Instant,
    receiver: &mut mpsc::Receiver<Control>,
    cancellation: &CancellationToken,
    waiters: &mut Vec<ActivationWaiter>,
) -> StartOutcome {
    let spawn = PluginProcess::spawn(&slot.spec, generation, router);
    tokio::pin!(spawn);
    let mut process = loop {
        tokio::select! {
            biased;
            control = receiver.recv() => match control {
                Some(Control::Activate { deadline, reply, .. }) => waiters.push((deadline, reply)),
                Some(Control::Shutdown { reply, .. }) => {
                    return StartOutcome::Stopped { owner: None, reply: Some(reply), result: Ok(()) };
                }
                Some(Control::RestartStop { reply, .. }) => { let _ = reply.send(Err(AppError::conflict("插件进程正在启动或回收"))); }
                Some(Control::HeartbeatFailed(_)) => {}
                None => return StartOutcome::Stopped { owner: None, reply: None, result: Ok(()) },
            },
            _ = cancellation.cancelled() => return StartOutcome::Stopped { owner: None, reply: None, result: Ok(()) },
            result = &mut spawn => match result {
                Ok(process) => break process,
                Err(failure) => return StartOutcome::Failed(failure),
            },
        }
    };
    let outcome = {
        let handshake = process.handshake(&slot.spec, generation, deadline);
        tokio::pin!(handshake);
        loop {
            tokio::select! {
                biased;
                control = receiver.recv() => match control {
                    Some(Control::Activate { deadline, reply, .. }) => waiters.push((deadline, reply)),
                    Some(Control::Shutdown { deadline, reply }) => break HandshakeOutcome::Interrupted(deadline, Some(reply)),
                    Some(Control::RestartStop { reply, .. }) => { let _ = reply.send(Err(AppError::conflict("插件进程正在启动或回收"))); }
                    Some(Control::HeartbeatFailed(_)) => {}
                    None => break HandshakeOutcome::Interrupted(Instant::now() + Duration::from_secs(2), None),
                },
                _ = cancellation.cancelled() => break HandshakeOutcome::Interrupted(Instant::now() + Duration::from_secs(2), None),
                result = &mut handshake => break HandshakeOutcome::Finished(result),
            }
        }
    };
    match outcome {
        HandshakeOutcome::Finished(Ok(())) => StartOutcome::Ready(process),
        HandshakeOutcome::Finished(Err(error)) => StartOutcome::Failed(StartFailure {
            error,
            owner: Some(FailedProcess::Process(process)),
        }),
        HandshakeOutcome::Interrupted(deadline, reply) => {
            let mut owner = FailedProcess::Process(process);
            let result = owner.force_stop(deadline).await;
            let success = result.is_ok();
            StartOutcome::Stopped {
                owner: (!success).then_some(owner),
                reply,
                result,
            }
        }
    }
}

/// They can be activated concurrently, sharing the same launch outcome. However, neither of them should exceed their respective deadline.
fn answer_waiters(waiters: Vec<ActivationWaiter>, result: AppResult<u64>) {
    for (deadline, reply) in waiters {
        let value = if Instant::now() >= deadline {
            Err(AppError::timeout("插件启动"))
        } else {
            result.clone()
        };
        let _ = reply.send(value);
    }
}

#[async_trait]
impl PluginProcessPort for ProcessSupervisor {
    /// Routing can only be installed once. Avoid accidentally changing the permission policies while the system is running.
    fn register_host_router(&self, router: Weak<dyn PluginHostRouter>) -> AppResult<()> {
        let mut current = self
            .router
            .lock()
            .map_err(|_| AppError::infrastructure("插件路由锁不可用"))?;
        if current.is_some() {
            return Err(AppError::conflict("插件宿主路由已注册"));
        }
        *current = Some(router);
        Ok(())
    }

    /// Snapshot only reports the actual process state and does not infer readiness based on enabled settings. Oneshot is always considered to be zero-generation ready during operation.
    fn state(&self, plugin: &PluginId) -> AppResult<PluginRuntimeState> {
        if self.oneshot_slots.contains_key(plugin) {
            return Ok(if self.stopping.load(Ordering::Acquire) {
                PluginRuntimeState::Idle
            } else {
                PluginRuntimeState::Ready { generation: 0 }
            });
        }
        let slot = self.slot(plugin)?;
        let state = slot
            .state
            .lock()
            .map_err(|_| AppError::infrastructure("插件状态锁不可用"))?
            .clone();
        Ok(state)
    }

    /// The concurrent activation of the same plugins will result in these activities being combined into a single process within the same actor. Oneshot does not create persistent processes in advance.
    async fn activate(&self, plugin: &PluginId, deadline: Instant) -> AppResult<u64> {
        if self.oneshot_slots.contains_key(plugin) {
            if self.stopping.load(Ordering::Acquire) {
                return Err(AppError::cancelled("插件服务正在关闭"));
            }
            return Ok(0);
        }
        self.activate_inner(plugin, deadline, false).await
    }

    /// Explicitly retries to clear the failed state. The normal activation process remains unsuccessful, preventing unexpected infinite restarts.
    async fn retry(&self, plugin: &PluginId, deadline: Instant) -> AppResult<u64> {
        if self.oneshot_slots.contains_key(plugin) {
            if self.stopping.load(Ordering::Acquire) {
                return Err(AppError::cancelled("插件服务正在关闭"));
            }
            return Ok(0);
        }
        self.activate_inner(plugin, deadline, true).await
    }

    /// For developing heavy-duty applications, the old processes are first reclaimed by the original actor, and then the actor continues to allocate increasing generations. One-shot applications do not require restarting the resident processes.
    async fn restart(&self, plugin: &PluginId, deadline: Instant) -> AppResult<u64> {
        if self.oneshot_slots.contains_key(plugin) {
            if self.stopping.load(Ordering::Acquire) {
                return Err(AppError::cancelled("插件服务正在关闭"));
            }
            return Ok(0);
        }
        let slot = self.slot(plugin)?;
        let sender = self.sender(&slot)?;
        let (reply, response) = oneshot::channel();
        timeout_at(
            TokioInstant::from_std(deadline),
            sender.send(Control::RestartStop { deadline, reply }),
        )
        .await
        .map_err(|_| AppError::timeout("插件重启排队"))?
        .map_err(|_| stale())?;
        timeout_at(TokioInstant::from_std(deadline), response)
            .await
            .map_err(|_| AppError::timeout("插件重启回收"))?
            .map_err(|_| stale())??;
        self.activate_inner(plugin, deadline, true).await
    }

    /// Generation-based request quotas, cancels, timeouts, and isolation from old generations are managed; Oneshot uses a process-channel based on individual requests.
    async fn call(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(AppError::cancelled("插件服务正在关闭"));
        }
        if let Some(slot) = self.oneshot_slot(plugin) {
            return self
                .run_oneshot(OneshotRunRequest {
                    slot,
                    generation,
                    method,
                    params,
                    deadline,
                    cancellation,
                    observer: None,
                })
                .await;
        }
        self.connection(plugin, generation)?
            .request(method, params, deadline, cancellation)
            .await
    }

    /// The reply observer is executed by the RPC reader in the order of the incoming frames. It cannot be resubmitted after being called by the caller.
    async fn call_observed(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        deadline: Instant,
        cancellation: CancellationToken,
        observer: PluginResponseObserver,
    ) -> AppResult<Value> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(AppError::cancelled("插件服务正在关闭"));
        }
        if let Some(slot) = self.oneshot_slot(plugin) {
            return self
                .run_oneshot(OneshotRunRequest {
                    slot,
                    generation,
                    method,
                    params,
                    deadline,
                    cancellation,
                    observer: Some(observer),
                })
                .await;
        }
        self.connection(plugin, generation)?
            .request_observed(method, params, deadline, cancellation, observer)
            .await
    }

    /// Notifications related to old processes cannot be delivered to new connections after a system restart. One-shot connections, which operate on an asynchronous basis, do not receive such notifications.
    async fn notify(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> AppResult<()> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(AppError::cancelled("插件服务正在关闭"));
        }
        if self.oneshot_slots.contains_key(plugin) {
            return Err(AppError::unsupported("Oneshot 插件不支持异步通知"));
        }
        self.connection(plugin, generation)?
            .notify(method, params, deadline)
            .await
    }

    /// The status event includes the original plugin identity and generation. It can be reread when subscriptions become delayed.
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage> {
        self.events.subscribe()
    }

    /// All Sidecar processes and ongoing Oneshot processes receive the same absolute deadline and
    /// wait to be reclaimed. At the same time, within the current `deadline`, attempts are made to
    /// reclaim the `pending_oneshot_cleanups` that have not been fully reclaimed. If all
    /// reclamations are successful, the queue will be cleared and `Ok(())` will be returned. If
    /// there are still items unreclaimed, they will remain in the queue, and errors will be
    /// reported for further attempts.
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.stopping.store(true, Ordering::Release);
        if let Ok(mut guard) = self.oneshot_shutdown_deadline.lock() {
            *guard = Some(deadline);
        }
        self.oneshot_shutdown.cancel();
        self.oneshot_tasks.close();
        let mut pending = Vec::new();
        for slot in self.slots.values() {
            let sender = slot
                .sender
                .lock()
                .map_err(|_| AppError::infrastructure("插件监督锁不可用"))?
                .clone();
            if let Some(sender) = sender {
                pending.push(tokio::spawn(async move {
                    let (reply, response) = oneshot::channel();
                    timeout_at(
                        TokioInstant::from_std(deadline),
                        sender.send(Control::Shutdown { deadline, reply }),
                    )
                    .await
                    .map_err(|_| AppError::timeout("插件关闭排队"))?
                    .map_err(|_| stale())?;
                    timeout_at(TokioInstant::from_std(deadline), response)
                        .await
                        .map_err(|_| AppError::timeout("插件进程回收"))?
                        .map_err(|_| stale())?
                }));
            }
        }
        let mut failure = None;
        for response in pending {
            let result = timeout_at(TokioInstant::from_std(deadline), response)
                .await
                .map_err(|_| AppError::timeout("插件进程回收"))
                .and_then(|result| result.map_err(|_| stale()))
                .and_then(|result| result);
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        if timeout_at(TokioInstant::from_std(deadline), self.oneshot_tasks.wait())
            .await
            .is_err()
        {
            failure.get_or_insert_with(|| AppError::timeout("回收 Oneshot 插件进程"));
        }
        // Retry reclaiming the ownership of OneShot processes that failed to be reclaimed during
        // the running period or in previous service interruptions. If all processes are
        // successfully reclaimed, it will return an OK response. If any process still times out or
        // fails this time, the process will be placed back into the queue, and errors will be
        // reported to support further retries.
        let pending_cleanups = {
            let mut guard = self
                .pending_oneshot_cleanups
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut remaining_cleanups = Vec::new();
        for mut owner in pending_cleanups {
            if let Err(error) = owner.force_stop(deadline).await {
                failure.get_or_insert(error);
                remaining_cleanups.push(owner);
            }
        }
        if !remaining_cleanups.is_empty() {
            let mut guard = self
                .pending_oneshot_cleanups
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.extend(remaining_cleanups);
        }
        failure.map_or(Ok(()), Err)
    }
}

/// The wait lock is also protected against request cancellations, service closures, and absolute deadlines, preventing an excessive accumulation of one-shot requests.
///
/// @author kongweiguang
async fn acquire_oneshot_permit(
    semaphore: &Arc<Semaphore>,
    deadline: Instant,
    caller_cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> AppResult<OwnedSemaphorePermit> {
    if caller_cancel.is_cancelled() {
        return Err(AppError::cancelled("插件请求已取消"));
    }
    if shutdown.is_cancelled() {
        return Err(AppError::cancelled("插件服务正在关闭"));
    }
    if Instant::now() >= deadline {
        return Err(AppError::timeout("插件请求"));
    }
    tokio::select! {
        biased;
        _ = caller_cancel.cancelled() => Err(AppError::cancelled("插件请求已取消")),
        _ = shutdown.cancelled() => Err(AppError::cancelled("插件服务正在关闭")),
        _ = sleep_until(TokioInstant::from_std(deadline)) => Err(AppError::timeout("插件请求")),
        permit = Arc::clone(semaphore).acquire_owned() => {
            permit.map_err(|_| AppError::cancelled("Oneshot 并发信号量已关闭"))
        }
    }
}

/// The ownership of those OneShot processes that failed to be reclaimed within this budget period will be retained in the pending reclamation queue, so that they can continue to be reclaimed during the suspension or retry phase according to the new deadline.
///
/// Consistent with the `cleanup: Option<FailedProcess>` prototype of Sidecar: never silently
/// discard still-living child processes or log/RPC handles, nor permanently poison subsequent
/// normal service stops with a one-time global error.
///
/// @author kongweiguang
fn push_pending_oneshot_cleanup(slot: &Arc<Mutex<Vec<FailedProcess>>>, owner: FailedProcess) {
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.push(owner);
}

/// If the global shutdown has been triggered and a sharing deadline has been set, the reclaim phase must not exceed this global shutdown deadline.
///
/// @author kongweiguang
fn shutdown_reap_deadline(
    shutdown_deadline_slot: &Arc<Mutex<Option<Instant>>>,
    fallback: Instant,
) -> Instant {
    shutdown_deadline_slot
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .map_or(fallback, |shutdown| fallback.min(shutdown))
}

/// The single actor owns the process entirely. Crashing, restarting, or shutting down the process does not cause any children to be terminated concurrently.
async fn actor(
    slot: Arc<Slot>,
    mut receiver: mpsc::Receiver<Control>,
    sender: mpsc::Sender<Control>,
    router: RouterSlot,
    events: broadcast::Sender<PluginProcessMessage>,
    cancellation: CancellationToken,
) -> AppResult<()> {
    let mut process: Option<PluginProcess> = None;
    let mut cleanup: Option<FailedProcess> = None;
    let mut generation = 0_u64;
    let mut crashes = VecDeque::new();
    let mut restart_at: Option<Instant> = None;
    let mut heartbeat = Instant::now() + Duration::from_secs(30);
    let mut failed = false;
    loop {
        if failed && process.is_some() {
            cleanup = process.take().map(FailedProcess::Process);
        }
        if let Some(owner) = cleanup.as_mut() {
            tokio::select! {
                biased;
                control = receiver.recv() => match control {
                    Some(Control::Shutdown { deadline, reply }) => {
                        let result = owner.force_stop(deadline).await;
                        let success = result.is_ok();
                        if success {
                            finish_actor(&slot, &events, generation);
                            let _ = reply.send(result);
                            return Ok(());
                        }
                        let _ = reply.send(result);
                    }
                    Some(Control::Activate { reply, .. }) => { let _ = reply.send(Err(AppError::conflict("插件进程仍在回收"))); }
                    Some(Control::RestartStop { reply, .. }) => { let _ = reply.send(Err(AppError::conflict("插件进程正在启动或回收"))); }
                    Some(Control::HeartbeatFailed(_)) => {}
                    None => {
                        if owner.force_stop(Instant::now() + Duration::from_secs(2)).await.is_ok() { return Ok(()); }
                    }
                },
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    if owner.force_stop(Instant::now() + Duration::from_secs(2)).await.is_ok() { cleanup = None; }
                }
            }
            continue;
        }
        if let Some(active) = process.as_mut() {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    match active.stop(deadline).await {
                        Ok(()) => { finish_actor(&slot, &events, generation); return Ok(()); },
                        Err(_) => { failed = true; }
                    }
                }
                control = receiver.recv() => {
                    match control {
                        Some(Control::Activate { reply, .. }) => { let _ = reply.send(Ok(generation)); }
                        Some(Control::Shutdown { deadline, reply }) => {
                            publish(&slot, &events, PluginRuntimeState::Stopping, generation);
                            clear_connection(&slot);
                            let result = active.stop(deadline).await;
                            let success = result.is_ok();
                            if success {
                                finish_actor(&slot, &events, generation);
                                let _ = reply.send(result);
                                return Ok(());
                            }
                            let _ = reply.send(result);
                            failed = true;
                        }
                        Some(Control::RestartStop { deadline, reply }) => {
                            publish(&slot, &events, PluginRuntimeState::Stopping, generation);
                            clear_connection(&slot);
                            let result = active.stop(deadline).await;
                            if result.is_ok() {
                                process = None;
                                failed = false;
                                restart_at = None;
                                crashes.clear();
                                publish(&slot, &events, PluginRuntimeState::Idle, generation);
                            } else {
                                failed = true;
                            }
                            let _ = reply.send(result);
                        }
                        Some(Control::HeartbeatFailed(failed_generation)) if failed_generation == generation => {
                            active.rpc.close();
                        }
                        Some(Control::HeartbeatFailed(_)) => {}
                        None => return active.stop(Instant::now() + Duration::from_secs(2)).await,
                    }
                }
                _ = active.child.wait() => {
                    active.rpc.close();
                    clear_connection(&slot);
                    publish(&slot, &events, PluginRuntimeState::Crashed { generation }, generation);
                    if active.force_stop(Instant::now() + Duration::from_secs(3)).await.is_ok() {
                        process = None;
                        restart_at = schedule_restart(&mut crashes);
                        failed = restart_at.is_none();
                    } else { failed = true; }
                    if failed { publish(&slot, &events, PluginRuntimeState::Failed, generation); }
                }
                _ = active.rpc.closed() => {
                    clear_connection(&slot);
                    publish(&slot, &events, PluginRuntimeState::Crashed { generation }, generation);
                    if active.force_stop(Instant::now() + Duration::from_secs(3)).await.is_ok() {
                        process = None;
                        restart_at = schedule_restart(&mut crashes);
                        failed = restart_at.is_none();
                    } else { failed = true; }
                    if failed { publish(&slot, &events, PluginRuntimeState::Failed, generation); }
                }
                _ = sleep_until(TokioInstant::from_std(heartbeat)) => {
                    heartbeat = Instant::now() + Duration::from_secs(30);
                    let rpc = active.rpc.clone();
                    let sender = sender.clone();
                    let ping_generation = generation;
                    tokio::spawn(async move {
                        if rpc.request("$/ping", json!({}), Instant::now() + Duration::from_secs(5), CancellationToken::new()).await.is_err() {
                            let _ = sender.send(Control::HeartbeatFailed(ping_generation)).await;
                        }
                    });
                }
            }
            continue;
        }
        let wake = restart_at.unwrap_or_else(|| Instant::now() + Duration::from_secs(86400));
        tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            _ = sleep_until(TokioInstant::from_std(wake)), if restart_at.is_some() => {
                restart_at = None;
                generation = generation.checked_add(1).ok_or_else(stale)?;
                publish(&slot, &events, PluginRuntimeState::Starting, generation);
                let mut waiters = Vec::new();
                match start_attempt(&slot, generation, Arc::clone(&router), Instant::now() + Duration::from_secs(10), &mut receiver, &cancellation, &mut waiters).await {
                    StartOutcome::Ready(started) => {
                        set_connection(&slot, generation, started.rpc.clone())?;
                        process = Some(started);
                        heartbeat = Instant::now() + Duration::from_secs(30);
                        if let Ok(mut current) = slot.state.lock() { *current = PluginRuntimeState::Ready { generation }; }
                        if let Some(active) = process.as_ref() {
                            let initialized = active.rpc.notify("initialized", json!({}), Instant::now() + Duration::from_secs(5)).await;
                            if initialized.is_err() {
                                active.rpc.close();
                            } else { publish(&slot, &events, PluginRuntimeState::Ready { generation }, generation); }
                            answer_waiters(waiters, initialized.map(|_| generation));
                        }
                    }
                    StartOutcome::Failed(failure) => {
                        answer_waiters(waiters, Err(failure.error));
                        cleanup = failure.owner;
                        restart_at = schedule_restart(&mut crashes);
                        failed = restart_at.is_none();
                        if failed { publish(&slot, &events, PluginRuntimeState::Failed, generation); }
                    }
                    StartOutcome::Stopped { owner, reply, result } => {
                        answer_waiters(waiters, Err(AppError::cancelled("插件服务正在关闭")));
                        let pending = owner.is_some();
                        if let Some(owner) = owner { cleanup = Some(owner); failed = true; }
                        else { finish_actor(&slot, &events, generation); }
                        if let Some(reply) = reply { let _ = reply.send(result); }
                        if !pending { return Ok(()); }
                    }
                }
            }
            control = receiver.recv() => match control {
                Some(Control::Activate { deadline, retry, reply }) => {
                    if failed && !retry {
                        let _ = reply.send(Err(AppError::conflict("插件已失败，请手动重试")));
                        continue;
                    }
                    if restart_at.is_some() && !retry {
                        let _ = reply.send(Err(stale()));
                        continue;
                    }
                    if retry { crashes.clear(); restart_at = None; failed = false; }
                    generation = generation.checked_add(1).ok_or_else(stale)?;
                    publish(&slot, &events, PluginRuntimeState::Starting, generation);
                    let mut waiters = vec![(deadline, reply)];
                    match start_attempt(&slot, generation, Arc::clone(&router), deadline, &mut receiver, &cancellation, &mut waiters).await {
                        StartOutcome::Ready(started) => {
                            set_connection(&slot, generation, started.rpc.clone())?;
                            process = Some(started);
                            heartbeat = Instant::now() + Duration::from_secs(30);
                            if let Ok(mut current) = slot.state.lock() { *current = PluginRuntimeState::Ready { generation }; }
                            let initialized = if let Some(active) = process.as_ref() {
                                active.rpc.notify("initialized", json!({}), deadline).await
                            } else { Err(stale()) };
                            if initialized.is_err() {
                                if let Some(active) = process.as_ref() { active.rpc.close(); }
                            } else {
                                publish(&slot, &events, PluginRuntimeState::Ready { generation }, generation);
                            }
                            answer_waiters(waiters, initialized.map(|_| generation));
                        }
                        StartOutcome::Failed(failure) => {
                            answer_waiters(waiters, Err(failure.error));
                            cleanup = failure.owner;
                            failed = true;
                            publish(&slot, &events, PluginRuntimeState::Failed, generation);
                        }
                        StartOutcome::Stopped { owner, reply, result } => {
                            answer_waiters(waiters, Err(AppError::cancelled("插件服务正在关闭")));
                            let pending = owner.is_some();
                            if let Some(owner) = owner { cleanup = Some(owner); failed = true; }
                            else { finish_actor(&slot, &events, generation); }
                            if let Some(reply) = reply { let _ = reply.send(result); }
                            if !pending { return Ok(()); }
                        }
                    }
                }
                Some(Control::Shutdown { reply, .. }) => {
                    finish_actor(&slot, &events, generation);
                    let _ = reply.send(Ok(()));
                    return Ok(());
                }
                Some(Control::RestartStop { reply, .. }) => { let _ = reply.send(Ok(())); }
                Some(Control::HeartbeatFailed(_)) => {}
                None => return Ok(()),
            }
        }
    }
}

/// Only crashes that occurred within the last 60 seconds are considered. A backoff of 1, 4, and 16 seconds is applied respectively during such crashes.
fn schedule_restart(crashes: &mut VecDeque<Instant>) -> Option<Instant> {
    let now = Instant::now();
    while crashes
        .front()
        .is_some_and(|when| now.duration_since(*when) >= Duration::from_secs(60))
    {
        crashes.pop_front();
    }
    crashes.push_back(now);
    [1, 4, 16]
        .get(crashes.len().saturating_sub(1))
        .map(|seconds| now + Duration::from_secs(*seconds))
}

/// Update the snapshot first, then broadcast it. This ensures that subscribers will not see an older version of the data when they try to read it later.
fn publish(
    slot: &Slot,
    events: &broadcast::Sender<PluginProcessMessage>,
    state: PluginRuntimeState,
    generation: u64,
) {
    let label = match &state {
        PluginRuntimeState::Idle => "idle",
        PluginRuntimeState::Starting => "starting",
        PluginRuntimeState::Ready { .. } => "ready",
        PluginRuntimeState::Crashed { .. } => "crashed",
        PluginRuntimeState::Failed => "failed",
        PluginRuntimeState::Stopping => "stopping",
    };
    if let Ok(mut current) = slot.state.lock() {
        *current = state;
    }
    let _ = events.send(PluginProcessMessage {
        plugin: slot.spec.id.clone(),
        generation,
        method: "$/process-state".into(),
        params: json!({"state":label}),
    });
}

/// Only connections that have successfully established a handshake can be provided to the outside world. Generation and handle are submitted under the same lock.
fn set_connection(slot: &Slot, generation: u64, rpc: RpcConnection) -> AppResult<()> {
    *slot
        .connection
        .lock()
        .map_err(|_| AppError::infrastructure("插件连接锁不可用"))? = Some((generation, rpc));
    Ok(())
}

/// First, remove the old connections before releasing them during a crash, to prevent callbacks from affecting the new generation.
fn clear_connection(slot: &Slot) {
    if let Ok(mut current) = slot.connection.lock() {
        *current = None;
    }
}

/// After the cleanup is completed, the control channel is revoked, allowing repeated closures to be idempotently processed.
fn finish_actor(slot: &Slot, events: &broadcast::Sender<PluginProcessMessage>, generation: u64) {
    clear_connection(slot);
    publish(slot, events, PluginRuntimeState::Idle, generation);
    if let Ok(mut sender) = slot.sender.lock() {
        *sender = None;
    }
}

/// Do not treat failures as any form of success or automatic retries.
fn stale() -> AppError {
    AppError::conflict("插件进程代次已失效")
}
