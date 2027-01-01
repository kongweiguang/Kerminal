//! The port forwarding use case coordinates the state of the domain with the resources used by the independent tunnel during operation.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use kerminal_domain::{
    operations::{
        ForwardEndpoint, ForwardKind, ForwardState, PortForward, PortForwardConfig,
        ProxyApplicationOutcome,
    },
    plugins::PluginId,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, watch},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep_until, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::terminal_proxy::FutureProxyPolicyStore;
use crate::{AppError, AppResult, PublicErrorCode};

const STOP_TIMEOUT: Duration = Duration::from_secs(6);

/// The enabled port forwarding interface provides access to both the configuration settings and the actual bound endpoints, along with any stable failure codes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortForwardSnapshot {
    pub forward: PortForward,
    pub actual_bind: ForwardEndpoint,
    pub proxy_url: Option<String>,
    pub proxy_application: ProxyApplicationOutcome,
    pub failure_code: Option<PublicErrorCode>,
}

/// The forwarding definitions saved by users only contain stable IDs and configurations that have been verified by the system. No actual running resources are stored in these definitions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortForwardDefinition {
    pub id: String,
    pub config: PortForwardConfig,
}

impl PortForwardDefinition {
    /// Stabilize the identification of storage boundary checks and domain configurations to prevent illegal definitions from being written through new/edited use cases on disk.
    pub fn validate(&self) -> AppResult<()> {
        validate_definition_id(&self.id)?;
        validate_forward_config(&self.config)
    }
}

/// Define storage settings for storing and forwarding atomic documents. Missing documents can be treated as empty, while damaged documents must be returned as errors.
#[async_trait]
pub trait PortForwardDefinitionRepository: Send + Sync + 'static {
    /// Read all currently defined formats. It is important to ensure that cases where parsing fails are not handled by returning an empty list instead.
    async fn list(&self) -> AppResult<Vec<PortForwardDefinition>>;

    /// It can only be added when the stable ID does not already exist. Duplicate IDs cannot overwrite definitions that have just been saved in other windows.
    async fn create(&self, definition: PortForwardDefinition) -> AppResult<()>;

    /// Only those definitions that are completely identical to the baseline will be replaced or edited. This prevents permanently modified forms from overwriting changes made by others.
    async fn update(
        &self,
        expected: PortForwardDefinition,
        definition: PortForwardDefinition,
    ) -> AppResult<()>;

    /// Deletes the exact ID of the same configuration baseline. If there are any changes to the configuration, the new content will be retained, resulting in a conflict.
    async fn delete(&self, expected: PortForwardDefinition) -> AppResult<bool>;
}

/// The workbench’s forwarding list combines persistent definitions with running instances. The actual listening addresses defined in the stop command remain empty.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedPortForwardSnapshot {
    pub forward: PortForward,
    pub persistent: bool,
    pub actual_bind: Option<ForwardEndpoint>,
    pub proxy_url: Option<String>,
    pub proxy_application: Option<ProxyApplicationOutcome>,
    pub failure_code: Option<PublicErrorCode>,
}

/// The forwarding data resources are exclusively managed by the infrastructure layer. The application layer only monitors failures and requests idempotence to close the process.
#[async_trait]
pub trait PortForwardRuntimeHandle: Send + Sync + 'static {
    /// Returns the listening endpoint confirmed by the operating system or SSH server.
    fn actual_bind(&self) -> ForwardEndpoint;

    /// If there are failures with subscription tunnels, listeners, or shared connections, active instances should be promptly marked as “Failed”.
    fn subscribe_failure(&self) -> watch::Receiver<Option<PublicErrorCode>>;

    /// Release this forwarding listener, active channel, and independent SSH lease according to the specified deadline.
    async fn close_until(&self, deadline: Instant) -> AppResult<()>;
}

/// Data planes are established based on four types of ForwardKind. Port forwarding services do not directly bind to sockets or implement SOCKS5 protocols.
#[async_trait]
pub trait PortForwardRuntime: Send + Sync + 'static {
    /// Create an independent forwarding resource; if it fails, the adapter must reclaim any temporarily assigned listeners that have not been delivered yet.
    async fn start(
        &self,
        id: String,
        config: PortForwardConfig,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn PortForwardRuntimeHandle>>;
}

/// Port forwarding is managed at the generation level. It differentiates between user/MCP and specific plugins and processes, preventing unauthorized disconnection and premature restart of generations.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
enum PortForwardOwner {
    User,
    Plugin { plugin: PluginId, generation: u64 },
}

struct PortForwardRecord {
    owner: PortForwardOwner,
    forward: Mutex<PortForward>,
    runtime: Arc<dyn PortForwardRuntimeHandle>,
    failure_code: Mutex<Option<PublicErrorCode>>,
    stop_lock: Mutex<()>,
    monitor_cancel: CancellationToken,
    monitor_task: StdMutex<Option<JoinHandle<()>>>,
    future_proxy_policy: FutureProxyPolicyStore,
    changes: watch::Sender<u64>,
}

struct PendingStart {
    cancel: CancellationToken,
    owner: PortForwardOwner,
}

struct ForwardLifecycle {
    accepting: bool,
    starts: HashMap<String, PendingStart>,
    shutdown_deadline: Option<Instant>,
}

/// Running state forwarding directory; handles are closed based on stable IDs, and network failures can be seen through service snapshots.
#[derive(Clone)]
pub struct PortForwardService {
    runtime: Arc<dyn PortForwardRuntime>,
    records: Arc<StdMutex<HashMap<String, Arc<PortForwardRecord>>>>,
    lifecycle: Arc<StdMutex<ForwardLifecycle>>,
    start_count: watch::Sender<usize>,
    changes: watch::Sender<u64>,
    future_proxy_policy: FutureProxyPolicyStore,
    definitions: Option<Arc<dyn PortForwardDefinitionRepository>>,
    definition_lock: Arc<Mutex<()>>,
}

impl PortForwardService {
    /// Inject a single data plane adapter and create a local policy storage. When exiting, any unissued startup attempts and subsequent proxy attempts can be canceled.
    pub fn new(runtime: Arc<dyn PortForwardRuntime>) -> Self {
        let (start_count, _) = watch::channel(0);
        let (changes, _) = watch::channel(0);
        Self {
            runtime,
            records: Arc::new(StdMutex::new(HashMap::new())),
            lifecycle: Arc::new(StdMutex::new(ForwardLifecycle {
                accepting: true,
                starts: HashMap::new(),
                shutdown_deadline: None,
            })),
            start_count,
            changes,
            future_proxy_policy: FutureProxyPolicyStore::new(),
            definitions: None,
            definition_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Data is stored in a dedicated storage facility designed for use on desktops. The MCP can still initiate operations using raw runtime services that do not require any persistent definitions.
    pub fn with_definition_repository(
        mut self,
        repository: Arc<dyn PortForwardDefinitionRepository>,
    ) -> Self {
        self.definitions = Some(repository);
        self
    }

    /// Let the lifecycle and proxy use cases share the same policy storage. Do not create parallel subscriptions or a second policy table.
    pub fn with_future_proxy_policy_store(mut self, store: FutureProxyPolicyStore) -> Self {
        self.future_proxy_policy = store;
        self
    }

    /// Returns the shared policy storage used by this service. Combined roots can inject the same instance into proxy use cases.
    pub fn future_proxy_policy_store(&self) -> FutureProxyPolicyStore {
        self.future_proxy_policy.clone()
    }

    /// Subscribe to the running directory revision; notifications only indicate possible changes in the snapshot. The caller should re-read the full list.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// First register the cancelable startup, then release the successfully created handle to avoid missing concurrent startups when exiting the snapshot.
    pub async fn start(
        &self,
        config: PortForwardConfig,
        cancel: CancellationToken,
    ) -> AppResult<PortForwardSnapshot> {
        let id = uuid::Uuid::new_v4().to_string();
        self.start_with_id(id, config, PortForwardOwner::User, cancel)
            .await
    }

    /// Start the temporary port forwarding as the specified plugin and generation. When writing `records`, perform atomic binding to ensure no race conditions occur, thereby completely eliminating the need for cancellation.
    ///
    /// @author kongweiguang
    pub async fn start_for_owner(
        &self,
        config: PortForwardConfig,
        plugin: PluginId,
        generation: u64,
        cancel: CancellationToken,
    ) -> AppResult<PortForwardSnapshot> {
        let id = uuid::Uuid::new_v4().to_string();
        self.start_with_id(
            id,
            config,
            PortForwardOwner::Plugin { plugin, generation },
            cancel,
        )
        .await
    }

    /// The running definition uses its stable ID as the runtime owner. Therefore, both stop commands, proxy policies, and restarts refer to the same record.
    pub async fn start_definition(
        &self,
        id: &str,
        cancel: CancellationToken,
    ) -> AppResult<PortForwardSnapshot> {
        self.start_definition_with_owner(id, PortForwardOwner::User, cancel)
            .await
    }

    /// Start the persistent forwarding definition as a specified plugin and process generation. Similar to `definitionId`, it can be disabled by the UI and re-established, then automatically switched back to `User`.
    ///
    /// @author kongweiguang
    pub async fn start_definition_for_owner(
        &self,
        id: &str,
        plugin: PluginId,
        generation: u64,
        cancel: CancellationToken,
    ) -> AppResult<PortForwardSnapshot> {
        self.start_definition_with_owner(
            id,
            PortForwardOwner::Plugin { plugin, generation },
            cancel,
        )
        .await
    }

    /// Read the persistent configuration under the defined lock, and initiate the process with the specified atom. This prevents conflicts between read operations and registration processes during runtime.
    ///
    /// @author kongweiguang
    async fn start_definition_with_owner(
        &self,
        id: &str,
        owner: PortForwardOwner,
        cancel: CancellationToken,
    ) -> AppResult<PortForwardSnapshot> {
        let _definition_guard = self.definition_lock.lock().await;
        let definitions = self.definition_repository()?;
        let definition = definitions
            .list()
            .await?
            .into_iter()
            .find(|definition| definition.id == id)
            .ok_or_else(|| AppError::not_found("端口转发定义不存在"))?;
        self.start_with_id(definition.id, definition.config, owner, cancel)
            .await
    }

    /// Create and save a definition; serialize the single application's gate access before writing it, to prevent two instances from creating and overwriting the same document at the same time.
    pub async fn create_definition(
        &self,
        config: PortForwardConfig,
    ) -> AppResult<PortForwardDefinition> {
        let id = uuid::Uuid::new_v4().to_string();
        self.create_definition_with_id(id, config).await
    }

    /// The UI retains a stable ID until the submission is completed. After receiving an acknowledgment for the unknown transaction, only that single transaction needs to be verified, and no additional configuration entries will be created.
    pub async fn create_definition_with_id(
        &self,
        id: String,
        config: PortForwardConfig,
    ) -> AppResult<PortForwardDefinition> {
        let definition = PortForwardDefinition { id, config };
        definition.validate()?;
        let _definition_guard = self.definition_lock.lock().await;
        let repository = self.definition_repository()?;
        repository.create(definition.clone()).await?;
        publish_forward_change(&self.changes);
        Ok(definition)
    }

    /// The unknown submission only reads-back the original ID; it neither replays the written data nor implicitly starts the listener.
    pub async fn get_definition(&self, id: &str) -> AppResult<Option<PortForwardDefinition>> {
        validate_definition_id(id)?;
        let _definition_guard = self.definition_lock.lock().await;
        let definition = self
            .definition_repository()?
            .list()
            .await?
            .into_iter()
            .find(|definition| definition.id == id);
        if let Some(definition) = definition.as_ref() {
            definition.validate()?;
        }
        Ok(definition)
    }

    /// Reject any instances that are currently running before editing, and ensure that the original definitions remain valid. This helps prevent issues where the form’s notifications overwrite other configurations.
    pub async fn update_definition(
        &self,
        expected: PortForwardDefinition,
        config: PortForwardConfig,
    ) -> AppResult<PortForwardDefinition> {
        validate_forward_config(&config)?;
        expected.validate()?;
        if expected.config.host_id != config.host_id {
            return Err(AppError::invalid("编辑转发不能隐式改变 SSH 主机"));
        }
        let _definition_guard = self.definition_lock.lock().await;
        if lock_recover(&self.records).contains_key(&expected.id) {
            return Err(AppError::conflict("运行中的端口转发不能编辑定义"));
        }
        let repository = self.definition_repository()?;
        let definition = PortForwardDefinition {
            id: expected.id.clone(),
            config,
        };
        repository.update(expected, definition.clone()).await?;
        publish_forward_change(&self.changes);
        Ok(definition)
    }

    /// Deletion only removes configurations that have been stopped; running resources must first be confirmed to be reclaimed through the stop command.
    pub async fn delete_definition(&self, expected: PortForwardDefinition) -> AppResult<()> {
        expected.validate()?;
        let _definition_guard = self.definition_lock.lock().await;
        if lock_recover(&self.records).contains_key(&expected.id) {
            return Err(AppError::conflict("请先停止端口转发，再删除定义"));
        }
        let repository = self.definition_repository()?;
        if !repository.delete(expected).await? {
            return Err(AppError::not_found("端口转发定义不存在"));
        }
        publish_forward_change(&self.changes);
        Ok(())
    }

    /// The workbench reads the union of both definitions and active instances. It prevents the creation of fake runtime endpoints.
    pub async fn list_managed(&self) -> AppResult<Vec<ManagedPortForwardSnapshot>> {
        let definitions = self.definition_repository()?.list().await?;
        let mut items = HashMap::with_capacity(definitions.len());
        let mut definition_ids = std::collections::HashSet::with_capacity(definitions.len());
        for definition in definitions {
            definition
                .validate()
                .map_err(|_| AppError::configuration_corrupt("端口转发定义"))?;
            if !definition_ids.insert(definition.id.clone()) {
                return Err(AppError::configuration_corrupt("端口转发定义"));
            }
            let forward = PortForward {
                id: definition.id,
                config: definition.config,
                state: ForwardState::Stopped,
            };
            items.insert(
                forward.id.clone(),
                ManagedPortForwardSnapshot {
                    forward,
                    persistent: true,
                    actual_bind: None,
                    proxy_url: None,
                    proxy_application: None,
                    failure_code: None,
                },
            );
        }
        for snapshot in self.list().await {
            let id = snapshot.forward.id.clone();
            let persistent = items.contains_key(&id);
            items.insert(
                id,
                ManagedPortForwardSnapshot {
                    forward: snapshot.forward,
                    persistent,
                    actual_bind: Some(snapshot.actual_bind),
                    proxy_url: snapshot.proxy_url,
                    proxy_application: Some(snapshot.proxy_application),
                    failure_code: snapshot.failure_code,
                },
            );
        }
        let mut items: Vec<_> = items.into_values().collect();
        items.sort_by(|left, right| {
            left.forward
                .config
                .name
                .cmp(&right.forward.config.name)
                .then_with(|| left.forward.id.cmp(&right.forward.id))
        });
        Ok(items)
    }

    /// Once the handle is executed, the ownership and rights are registered atomically. Canceling or exiting only changes the receipt status. If the cleanup fails, the same ID can still be retried.
    ///
    /// @author kongweiguang
    async fn start_with_id(
        &self,
        id: String,
        config: PortForwardConfig,
        owner: PortForwardOwner,
        cancel: CancellationToken,
    ) -> AppResult<PortForwardSnapshot> {
        validate_definition_id(&id)?;
        validate_forward_config(&config)?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("端口转发启动已取消"));
        }

        let operation_cancel = cancel.child_token();
        {
            let mut lifecycle = lock_recover(&self.lifecycle);
            if !lifecycle.accepting {
                return Err(AppError::cancelled("应用正在退出，已停止接收端口转发"));
            }
            if lifecycle.starts.contains_key(&id) || lock_recover(&self.records).contains_key(&id) {
                return Err(AppError::conflict("同一端口转发定义正在运行或启动"));
            }
            lifecycle.starts.insert(
                id.clone(),
                PendingStart {
                    cancel: operation_cancel.clone(),
                    owner: owner.clone(),
                },
            );
            self.start_count.send_replace(lifecycle.starts.len());
        }
        let _permit = StartPermit {
            id: id.clone(),
            lifecycle: self.lifecycle.clone(),
            start_count: self.start_count.clone(),
        };

        let forward = PortForward::starting(id.clone(), config.clone());
        let runtime = self
            .runtime
            .start(id.clone(), config, operation_cancel.clone())
            .await?;
        let record = Arc::new(PortForwardRecord {
            owner,
            forward: Mutex::new(forward),
            runtime,
            failure_code: Mutex::new(None),
            stop_lock: Mutex::new(()),
            monitor_cancel: CancellationToken::new(),
            monitor_task: StdMutex::new(None),
            future_proxy_policy: self.future_proxy_policy.clone(),
            changes: self.changes.clone(),
        });
        // The same ID is reserved for use from the “intake” stage until it is returned by this function. Only the currently activated instances can be released; those that are stopped will be removed from the system.
        lock_recover(&self.records).insert(id.clone(), record.clone());
        let monitor = spawn_failure_monitor(record.clone());
        *lock_recover(&record.monitor_task) = Some(monitor);
        publish_forward_change(&self.changes);

        let activation = {
            let mut forward = record.forward.lock().await;
            let lifecycle = lock_recover(&self.lifecycle);
            if !lifecycle.accepting || operation_cancel.is_cancelled() {
                Err(AppError::cancelled("端口转发启动已取消"))
            } else {
                forward
                    .activate()
                    .map_err(|_| AppError::conflict("端口转发在启动完成前已停止或失败"))
            }
        };
        if let Err(error) = activation {
            let deadline = lock_recover(&self.lifecycle)
                .shutdown_deadline
                .map_or(Instant::now() + STOP_TIMEOUT, |deadline| {
                    deadline.min(Instant::now() + STOP_TIMEOUT)
                });
            self.stop_record_until(&id, &record, deadline).await?;
            return Err(error);
        }
        publish_forward_change(&self.changes);

        self.get(&id)
            .await
            .ok_or_else(|| AppError::infrastructure("端口转发启动后未能读取状态"))
    }

    /// When there is no persistent storage available, the operation should be explicitly rejected. This prevents the UI from displaying an empty list when the data cannot be saved.
    fn definition_repository(&self) -> AppResult<Arc<dyn PortForwardDefinitionRepository>> {
        self.definitions
            .clone()
            .ok_or_else(|| AppError::unsupported("端口转发定义存储未配置"))
    }

    /// The list shows all the forwarding resources that are still recorded. Any failed instances are retained for users to review and release later if necessary.
    pub async fn list(&self) -> Vec<PortForwardSnapshot> {
        let records: Vec<_> = lock_recover(&self.records).values().cloned().collect();
        let mut snapshots = Vec::with_capacity(records.len());
        for record in records {
            snapshots.push(snapshot_record(&record).await);
        }
        snapshots.sort_by(|left, right| left.forward.id.cmp(&right.forward.id));
        snapshots
    }

    /// Query the specified instance; if the hard failure occurs due to an unknown ID, no fallback to the current or any other forwarding method will be performed.
    pub async fn get(&self, id: &str) -> Option<PortForwardSnapshot> {
        let record = lock_recover(&self.records).get(id).cloned()?;
        Some(snapshot_record(&record).await)
    }

    /// The specified instance has been shut down. Regular cleanup operations are performed to prevent network delays that could prolong users’ interaction times indefinitely.
    pub async fn stop(&self, id: &str) -> AppResult<()> {
        self.stop_until(id, Instant::now() + STOP_TIMEOUT).await
    }

    /// It will only be executed within the given absolute deadline when the target forwarding
    /// belongs to the specified plugin and the generation matches. Any forwarding held by the new
    /// generation after user/MCP, other plugins, or a restart will be rejected, and the proxy
    /// strategy will never be canceled in advance.
    ///
    /// @author kongweiguang
    pub async fn stop_for_owner_until(
        &self,
        id: &str,
        plugin: &PluginId,
        expected_generation: Option<u64>,
        deadline: Instant,
    ) -> AppResult<()> {
        let record = lock_recover(&self.records)
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::not_found("端口转发不存在"))?;
        let owner_matches = match (&record.owner, expected_generation) {
            (
                PortForwardOwner::Plugin {
                    plugin: owner_plugin,
                    generation: owner_gen,
                },
                Some(expected),
            ) => owner_plugin == plugin && *owner_gen == expected,
            (owner, None) => owner_matches_plugin(owner, plugin, None),
            _ => false,
        };
        if !owner_matches {
            return Err(AppError::capability_not_supported(
                "port_forward.owner_mismatch",
            ));
        }
        self.stop_record_until(id, &record, deadline).await
    }

    /// Only execute the shutdown process when the target forwarding service belongs to the specified plugin. This ensures that the convenient option to stop the budget remains available by default.
    ///
    /// @author kongweiguang
    pub async fn stop_for_owner(&self, id: &str, plugin: &PluginId) -> AppResult<()> {
        self.stop_for_owner_until(id, plugin, None, Instant::now() + STOP_TIMEOUT)
            .await
    }

    /// Reclaim port forwarding that meets the generation limit under the unified deadline, including canceling ongoing starts.
    ///
    /// - When `max_generation = Some(gen)` is reached, only the old forwarding mechanisms of the generation are cleared. Never mistakenly remove the new forwarding mechanisms of the generation that have just started to restart;
    /// - During `max_generation = None`, all forwarding actions associated with this plugin are cleared.
    /// - It will never touch `PortForwardOwner::User` or the forwarding functions of other plugins.
    ///
    /// @author kongweiguang
    pub async fn cleanup_plugin_forwards_until(
        &self,
        plugin: &PluginId,
        max_generation: Option<u64>,
        deadline: Instant,
    ) -> AppResult<usize> {
        {
            let lifecycle = lock_recover(&self.lifecycle);
            for pending in lifecycle.starts.values() {
                if owner_matches_plugin(&pending.owner, plugin, max_generation) {
                    pending.cancel.cancel();
                }
            }
        }
        let targets: Vec<(String, Arc<PortForwardRecord>)> = lock_recover(&self.records)
            .iter()
            .filter(|(_, record)| owner_matches_plugin(&record.owner, plugin, max_generation))
            .map(|(id, record)| (id.clone(), Arc::clone(record)))
            .collect();
        self.stop_records_until(targets, deadline).await
    }

    /// Reclaim all port forwarding resources held by plugins within the unified deadline (including canceling the activation of ongoing plugins). This will not affect user/MCP forwarding.
    ///
    /// @author kongweiguang
    pub async fn cleanup_all_plugin_forwards_until(&self, deadline: Instant) -> AppResult<usize> {
        {
            let lifecycle = lock_recover(&self.lifecycle);
            for pending in lifecycle.starts.values() {
                if matches!(pending.owner, PortForwardOwner::Plugin { .. }) {
                    pending.cancel.cancel();
                }
            }
        }
        let targets: Vec<(String, Arc<PortForwardRecord>)> = lock_recover(&self.records)
            .iter()
            .filter(|(_, record)| matches!(record.owner, PortForwardOwner::Plugin { .. }))
            .map(|(id, record)| (id.clone(), Arc::clone(record)))
            .collect();
        self.stop_records_until(targets, deadline).await
    }

    /// All filtered forwarding records will be terminated at the same absolute deadline. The number of successfully released records will be accumulated, and the first occurrence of errors will be retained.
    ///
    /// @author kongweiguang
    async fn stop_records_until(
        &self,
        targets: Vec<(String, Arc<PortForwardRecord>)>,
        deadline: Instant,
    ) -> AppResult<usize> {
        if targets.is_empty() {
            return Ok(0);
        }
        let mut stops = JoinSet::new();
        for (id, record) in targets {
            let service = self.clone();
            stops.spawn(async move { service.stop_record_until(&id, &record, deadline).await });
        }
        let mut closed = 0;
        let mut first_error = None;
        while let Some(result) = stops.join_next().await {
            match result {
                Ok(Ok(())) => closed += 1,
                Ok(Err(error)) => retain_cleanup_error(&mut first_error, error),
                Err(error) => retain_cleanup_error(
                    &mut first_error,
                    AppError::infrastructure_with_source("端口转发清理任务异常结束", error),
                ),
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(closed),
        }
    }

    /// When editing or deleting forms, ensure that any frozen instances are released first. Instances that have already been stopped should not be tried to stop again, as this may lead to errors.
    /// @author kongweiguang
    pub async fn stop_definition_instance(
        &self,
        expected: &PortForwardDefinition,
    ) -> AppResult<()> {
        let record = lock_recover(&self.records).get(&expected.id).cloned();
        let Some(record) = record else {
            return Ok(());
        };
        {
            let forward = record.forward.lock().await;
            if forward.config != expected.config {
                return Err(AppError::conflict("端口转发配置已变化，请刷新后重试"));
            }
        }
        self.stop_record_until(&expected.id, &record, Instant::now() + STOP_TIMEOUT)
            .await
    }

    /// Synchronously shut down the forwarding process, as well as any subsequent proxy policies and unpublished instances. This allows the composite root to be quiesced first, before proceeding with parallel joins.
    pub fn begin_shutdown(&self, deadline: Instant) {
        self.future_proxy_policy.cancel_all();
        let mut lifecycle = lock_recover(&self.lifecycle);
        lifecycle.accepting = false;
        lifecycle.shutdown_deadline = Some(
            lifecycle
                .shutdown_deadline
                .map_or(deadline, |current| current.min(deadline)),
        );
        for pending in lifecycle.starts.values() {
            pending.cancel.cancel();
        }
        self.start_count.send_replace(lifecycle.starts.len());
    }

    /// During the exit process, continuously collect newly released owners. Each owner can only attempt once. It is important not to miss any failed resources that become available after the cancelation process is initiated.
    pub async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.begin_shutdown(deadline);
        let mut starts = self.start_count.subscribe();

        let mut stops = JoinSet::new();
        let mut scheduled: HashSet<String> = HashSet::new();
        let mut first_error = None;
        loop {
            let records: Vec<(String, Arc<PortForwardRecord>)> = lock_recover(&self.records)
                .iter()
                .filter_map(|(id, record)| {
                    if scheduled.insert(id.clone()) {
                        Some((id.clone(), Arc::clone(record)))
                    } else {
                        None
                    }
                })
                .collect();
            for (id, record) in records {
                let service = self.clone();
                stops.spawn(async move { service.stop_record_until(&id, &record, deadline).await });
            }
            let has_starts = *starts.borrow_and_update() > 0;
            if stops.is_empty() && !has_starts {
                // The last “start” may not result in a successful completion until after the current round of collection is finished. After the count reaches zero, another attempt must be made to complete the process.
                if lock_recover(&self.records)
                    .keys()
                    .any(|id| !scheduled.contains(id))
                {
                    continue;
                }
                break;
            }
            if !stops.is_empty() {
                match stops.join_next().await {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(error))) => {
                        retain_cleanup_error(&mut first_error, error);
                    }
                    Some(Err(error)) => {
                        retain_cleanup_error(
                            &mut first_error,
                            AppError::infrastructure_with_source("端口转发清理任务异常结束", error),
                        );
                    }
                    None => {}
                }
                continue;
            }
            tokio::select! {
                _ = sleep_until(deadline) => {
                    return Err(aggregate_cleanup_error(
                        first_error.take(),
                        AppError::timeout("端口转发退出清理"),
                    ));
                }
                changed = starts.changed(), if has_starts => {
                    if changed.is_err() {
                        retain_cleanup_error(
                            &mut first_error,
                            AppError::infrastructure("端口转发启动状态订阅已关闭"),
                        );
                    }
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    /// It is necessary to publicly halt the process by first capturing the exact owner, then proceeding with the bounded shutdown. The operation to stabilize the next-generation ID cannot be interrupted by a delayed stop mechanism.
    async fn stop_until(&self, id: &str, deadline: Instant) -> AppResult<()> {
        self.future_proxy_policy.cancel_by_forward(id);
        let record = lock_recover(&self.records)
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::not_found("端口转发不存在"))?;
        self.stop_record_until(id, &record, deadline).await
    }

    /// Canceling, exiting, and explicitly closing share the same cleanup owner. Both timeout and watcher failures are recorded, and no attempt is made to claim that resources have been released.
    /// @author kongweiguang
    async fn stop_record_until(
        &self,
        id: &str,
        record: &Arc<PortForwardRecord>,
        deadline: Instant,
    ) -> AppResult<()> {
        self.future_proxy_policy.cancel_by_forward(id);
        let _stop_guard = timeout_at(deadline, record.stop_lock.lock())
            .await
            .map_err(|_| AppError::timeout("等待端口转发清理所有权"))?;
        {
            let mut forward = record.forward.lock().await;
            if forward.state == ForwardState::Stopped {
                drop(forward);
                cancel_failure_monitor_until(record, deadline).await?;
                self.remove_record_if_owned(id, record);
                return Ok(());
            }
            if forward.state != ForwardState::Closing {
                forward
                    .begin_close()
                    .map_err(|_| AppError::conflict("端口转发不能进入关闭状态"))?;
            }
        }
        publish_forward_change(&record.changes);

        let close_result = match timeout_at(deadline, record.runtime.close_until(deadline)).await {
            Ok(result) => result,
            Err(_) => Err(AppError::timeout("端口转发资源清理")),
        };
        match close_result {
            Ok(()) => {
                if let Err(error) = cancel_failure_monitor_until(record, deadline).await {
                    mark_forward_failed(record, error.public_code()).await?;
                    return Err(error);
                }
                let mut forward = record.forward.lock().await;
                if forward.state == ForwardState::Failed {
                    forward
                        .begin_close()
                        .map_err(|_| AppError::conflict("失败转发不能进入最终关闭状态"))?;
                }
                forward
                    .stop()
                    .map_err(|_| AppError::conflict("端口转发不能完成关闭"))?;
                drop(forward);
                self.remove_record_if_owned(id, record);
                Ok(())
            }
            Err(error) => {
                let mut cleanup_error = error;
                if let Err(state_error) =
                    mark_forward_failed(record, cleanup_error.public_code()).await
                {
                    cleanup_error = cleanup_error.with_source(state_error);
                }
                if let Err(monitor_error) = cancel_failure_monitor_until(record, deadline).await {
                    cleanup_error = cleanup_error.with_source(monitor_error);
                }
                Err(cleanup_error)
            }
        }
    }

    /// The same stable definition can be activated again. Those who were late and have their connections disabled can only remove the Arc they currently hold, but cannot delete the new generation owners.
    /// @author kongweiguang
    fn remove_record_if_owned(&self, id: &str, record: &Arc<PortForwardRecord>) {
        let mut records = lock_recover(&self.records);
        if records
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, record))
        {
            records.remove(id);
            publish_forward_change(&self.changes);
        }
    }
}

/// Determine whether the port forwarding belongs to the specified plugin or the optional generation limit; `PortForwardOwner::User` never matches.
///
/// @author kongweiguang
fn owner_matches_plugin(
    owner: &PortForwardOwner,
    plugin: &PluginId,
    max_generation: Option<u64>,
) -> bool {
    match owner {
        PortForwardOwner::Plugin {
            plugin: owner_plugin,
            generation,
        } if owner_plugin == plugin => max_generation.is_none_or(|limit| *generation <= limit),
        _ => false,
    }
}

/// The forwarding configuration is verified across the UI, MCP, and disk layers to ensure that persistent paths do not violate operational rules.
fn validate_forward_config(config: &PortForwardConfig) -> AppResult<()> {
    config
        .validate()
        .map_err(|_| AppError::invalid("端口转发配置无效"))?;
    if !is_valid_endpoint(&config.bind)
        || config
            .destination
            .as_ref()
            .is_some_and(|endpoint| !is_valid_endpoint(endpoint))
    {
        return Err(AppError::invalid("端口转发端点无效"));
    }
    Ok(())
}

/// File deserialization does not involve the use of an endpoint constructor. Therefore, it is necessary to ensure that the host is properly normalized at the application boundary.
fn is_valid_endpoint(endpoint: &ForwardEndpoint) -> bool {
    ForwardEndpoint::new(endpoint.host.clone(), endpoint.port.get())
        .is_ok_and(|normalized| normalized == *endpoint)
}

/// The ID is used solely for stable identification within documents. It remains a short, secure identifier to avoid any potential ambiguity across different boundaries.
fn validate_definition_id(id: &str) -> AppResult<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(AppError::invalid("端口转发定义标识无效"));
    }
    Ok(())
}

/// During merging and troubleshooting, only the first reported error category is retained. Subsequent errors are incorporated into the internal diagnostic process.
fn aggregate_cleanup_error(primary: Option<AppError>, next: AppError) -> AppError {
    match primary {
        Some(primary) => primary.with_source(next),
        None => next,
    }
}

/// Collect and clean up the results, ensuring that the shutdown process can proceed smoothly, even in the event of any errors. This helps to prevent the loss of other failure-related evidence due to one error causing the entire process to fail.
fn retain_cleanup_error(errors: &mut Option<AppError>, next: AppError) {
    *errors = Some(aggregate_cleanup_error(errors.take(), next));
}

struct StartPermit {
    id: String,
    lifecycle: Arc<StdMutex<ForwardLifecycle>>,
    start_count: watch::Sender<usize>,
}

/// Increase the version number of the running directory; the watch function only combines notifications, and readers always re-read the complete snapshot.
fn publish_forward_change(changes: &watch::Sender<u64>) {
    changes.send_modify(|revision| *revision = revision.wrapping_add(1));
}

impl Drop for StartPermit {
    /// Exit the startup call and update the count, ensuring that all startups have been completed or rolled back before the application closes.
    fn drop(&mut self) {
        let mut lifecycle = lock_recover(&self.lifecycle);
        lifecycle.starts.remove(&self.id);
        self.start_count.send_replace(lifecycle.starts.len());
    }
}

/// Failed to monitor the data plane, and the domain status has been updated accordingly. Resource closure will still be attempted through stop/shutdown operations.
fn spawn_failure_monitor(record: Arc<PortForwardRecord>) -> JoinHandle<()> {
    let mut failures = record.runtime.subscribe_failure();
    let cancel = record.monitor_cancel.clone();
    tokio::spawn(async move {
        loop {
            let failure = *failures.borrow_and_update();
            if let Some(code) = failure {
                observe_failure_and_close(&record, code).await;
                return;
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                changed = failures.changed() => {
                    if changed.is_err() {
                        observe_failure_and_close(&record, PublicErrorCode::Infrastructure).await;
                        return;
                    }
                }
            }
        }
    })
}

/// Cancel the subsequent proxy attempts for the failed conversion synchronization; the failed attempts can still be seen, and explicit stop retries are allowed.
async fn observe_failure_and_close(record: &PortForwardRecord, failure_code: PublicErrorCode) {
    if let Err(error) = mark_forward_failed(record, failure_code).await {
        *record.failure_code.lock().await = Some(error.public_code());
    }
    if let Err(error) = record
        .runtime
        .close_until(Instant::now() + STOP_TIMEOUT)
        .await
    {
        *record.failure_code.lock().await = Some(error.public_code());
        publish_forward_change(&record.changes);
    }
}

/// Mark the failures of resources that are still in operation, save the masking error codes, and simultaneously cancel any subsequent proxy attempts associated with these resources.
async fn mark_forward_failed(record: &PortForwardRecord, code: PublicErrorCode) -> AppResult<()> {
    let mut forward = record.forward.lock().await;
    if matches!(
        forward.state,
        ForwardState::Starting | ForwardState::Active | ForwardState::Closing
    ) {
        forward
            .fail()
            .map_err(|_| AppError::conflict("端口转发失败后的状态转换无效"))?;
    }
    *record.failure_code.lock().await = Some(code);
    record.future_proxy_policy.cancel_by_forward(&forward.id);
    drop(forward);
    publish_forward_change(&record.changes);
    Ok(())
}

/// Cancel and join the fault observation task to avoid leaving any unmanaged watchers after the application exits.
async fn cancel_failure_monitor_until(
    record: &PortForwardRecord,
    deadline: Instant,
) -> AppResult<()> {
    record.monitor_cancel.cancel();
    let mut task = match lock_recover(&record.monitor_task).take() {
        Some(task) => task,
        None => return Ok(()),
    };
    match timeout_at(deadline, &mut task).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(AppError::infrastructure_with_source(
            "端口转发故障监控未能退出",
            error,
        )),
        Err(error) => {
            task.abort();
            let _ = task.await;
            Err(AppError::infrastructure_with_source(
                "端口转发故障监控退出超时",
                error,
            ))
        }
    }
}

/// Create a state copy without any side effects, to avoid requiring the caller to hold a lock or modify the aggregate directly.
async fn snapshot_record(record: &PortForwardRecord) -> PortForwardSnapshot {
    let forward = record.forward.lock().await.clone();
    let actual_bind = record.runtime.actual_bind();
    let proxy_url = proxy_url(&forward.config.kind, &actual_bind);
    let proxy_application =
        ProxyApplicationOutcome::not_applied(forward.config.proxy_apply_scope, proxy_url.is_some());
    PortForwardSnapshot {
        forward,
        actual_bind,
        proxy_url,
        proxy_application,
        failure_code: *record.failure_code.lock().await,
    }
}

/// The binding operation, which is confirmed during runtime, can be performed using the caller’s SOCKS5 URL. No proxy servers are involved in this process, ensuring that no external environment is affected.
fn proxy_url(kind: &ForwardKind, actual_bind: &ForwardEndpoint) -> Option<String> {
    if !matches!(kind, ForwardKind::Dynamic | ForwardKind::RemoteDynamic) {
        return None;
    }
    let host = match actual_bind.host.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        host => host,
    };
    let endpoint = ForwardEndpoint::new(host, actual_bind.port.get()).ok()?;
    Some(format!("socks5h://{endpoint}"))
}

/// After lock poisoning, the existing running directory is retained to prevent resources from becoming unreachable due to panics caused by one-time observations.
fn lock_recover<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
