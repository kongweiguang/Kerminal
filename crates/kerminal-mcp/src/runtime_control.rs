//! Single listener owner for the desktop MCP runtime and Agent endpoint sync adapter.
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex as StdMutex, RwLock as StdRwLock,
    atomic::{AtomicBool, Ordering},
};

mod configuration;
mod lifecycle;
mod synchronization;

use kerminal_application::{
    AppError, AppResult,
    agents::AgentService,
    mcp_runtime::{McpRuntimeControl, McpRuntimeSnapshot, McpRuntimeState, McpTokenStore},
    platform::{
        DesktopNotificationEvent, DesktopNotificationService, NotificationImportance,
        WindowVisibility,
    },
    preferences::{
        PreferencesService,
        settings::{McpBindMode, McpSettings},
    },
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, MutexGuard},
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::{McpServerConfig, McpServerHandle, McpServices};
use synchronization::PendingEndpointSync;

/// The listener and any unfinished Agent context sync are both held by this owner and must
/// not slip out of tracking when the UI cancels.
#[derive(Default)]
struct RuntimeOwner {
    server: Option<McpServerHandle>,
    /// Identifies a single listener ownership, so async sync completion does not publish an old
    /// start result to a new owner.
    server_identity: Option<Arc<()>>,
    pending_sync: Option<PendingEndpointSync>,
}

/// Bind the shutdown token to the listener identity that created it, preventing an old-generation
/// token from impersonating the current owner.
pub(super) struct ActiveShutdown {
    pub(super) identity: Arc<()>,
    pub(super) cancellation: CancellationToken,
}

/// Application port adapter for the desktop MCP; does not construct a second set of services
/// or session registry.
pub struct McpRuntimeController {
    runtime: Handle,
    services: McpServices,
    config: StdRwLock<McpServerConfig>,
    settings: StdRwLock<McpSettings>,
    preferences: Option<PreferencesService>,
    token_store: Option<Arc<dyn McpTokenStore>>,
    agent_service: Option<Arc<dyn AgentService>>,
    notifications: DesktopNotificationService,
    unavailable_reason: Option<String>,
    owner: Mutex<RuntimeOwner>,
    operation_gate: Mutex<()>,
    configuration_gate: Mutex<()>,
    snapshot: StdRwLock<McpRuntimeSnapshot>,
    active_shutdown: StdMutex<Option<ActiveShutdown>>,
    shutting_down: AtomicBool,
}

impl McpRuntimeController {
    /// Reuse the services and Tokio runtime already assembled by the desktop; missing services
    /// only make MCP show unavailable and do not block the main window.
    pub fn new(
        runtime: Handle,
        services: McpServices,
        config: McpServerConfig,
        notifications: DesktopNotificationService,
    ) -> Self {
        let unavailable_reason = services
            .validate_complete()
            .err()
            .map(|error| error.to_string());
        let initial = unavailable_reason
            .as_deref()
            .map(McpRuntimeSnapshot::unavailable)
            .unwrap_or_else(McpRuntimeSnapshot::stopped);
        Self {
            runtime,
            agent_service: services.agents.clone(),
            services,
            settings: StdRwLock::new(McpSettings {
                port: config.bind_address().port(),
                bind_mode: if config.bind_address().ip() == std::net::Ipv4Addr::UNSPECIFIED {
                    kerminal_application::preferences::settings::McpBindMode::Lan
                } else {
                    kerminal_application::preferences::settings::McpBindMode::Loopback
                },
                token_ref: None,
                auto_start: false,
            }),
            config: StdRwLock::new(config),
            preferences: None,
            token_store: None,
            notifications,
            unavailable_reason,
            owner: Mutex::new(RuntimeOwner::default()),
            operation_gate: Mutex::new(()),
            configuration_gate: Mutex::new(()),
            snapshot: StdRwLock::new(initial),
            active_shutdown: StdMutex::new(None),
            shutting_down: AtomicBool::new(false),
        }
    }

    /// The desktop injects the same settings repository and vault; local construction neither
    /// reads nor creates a token.
    pub fn with_preferences(
        runtime: Handle,
        services: McpServices,
        preferences: PreferencesService,
        token_store: Arc<dyn McpTokenStore>,
        notifications: DesktopNotificationService,
    ) -> Self {
        let mut controller =
            Self::new(runtime, services, McpServerConfig::default(), notifications);
        controller.preferences = Some(preferences);
        controller.token_store = Some(token_store);
        controller
    }

    /// Inject `PluginRuntimeService` and the current UI locale into the shared service slot after
    /// external plugin wiring completes.
    ///
    /// The desktop HTTP MCP controller is constructed before external plugin wiring; writing to
    /// the shared slot makes them immediately visible to both new and existing request contexts.
    ///
    /// @author kongweiguang
    pub fn set_plugin_runtime(
        &self,
        plugin_runtime: Arc<kerminal_application::plugin_runtime::PluginRuntimeService>,
        locale: impl Into<String>,
    ) {
        self.services.set_plugin_runtime(plugin_runtime, locale);
    }

    /// Configuration reads do not hold a lock across async operations, avoiding blocking
    /// notifications and exit on network or disk I/O.
    fn current_config(&self) -> McpServerConfig {
        *self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Replacing runtime configuration is only called inside the serial gate; saved settings and
    /// the listener's real state are shown separately.
    fn set_config(&self, settings: McpSettings) -> AppResult<()> {
        let ip = match settings.bind_mode {
            kerminal_application::preferences::settings::McpBindMode::Loopback => {
                std::net::Ipv4Addr::LOCALHOST
            }
            kerminal_application::preferences::settings::McpBindMode::Lan => {
                std::net::Ipv4Addr::UNSPECIFIED
            }
        };
        let config = McpServerConfig::new(std::net::SocketAddr::new(ip.into(), settings.port))?;
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
        *self
            .settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
        Ok(())
    }

    /// Publish the state snapshot with a non-blocking lock, so the UI can keep refreshing while
    /// the listener joins or the workspace writes.
    fn publish(&self, snapshot: McpRuntimeSnapshot) {
        match self.snapshot.write() {
            Ok(mut current) => *current = snapshot,
            Err(poisoned) => *poisoned.into_inner() = snapshot,
        }
    }

    /// The listen scope comes from the actual listener configuration; externally edited settings
    /// drafts cannot impersonate runtime state.
    fn current_bind_mode(&self) -> McpBindMode {
        if self.current_config().bind_address().ip() == std::net::Ipv4Addr::UNSPECIFIED {
            McpBindMode::Lan
        } else {
            McpBindMode::Loopback
        }
    }

    /// Put only the application's stable public error message into state, without leaking source
    /// or paths.
    fn snapshot_with_failure(
        &self,
        state: McpRuntimeState,
        endpoint: Option<String>,
        pending: bool,
        error: &AppError,
    ) -> McpRuntimeSnapshot {
        McpRuntimeSnapshot {
            state,
            bind_mode: self.current_bind_mode(),
            endpoint,
            client_json: None,
            endpoint_sync_pending: pending,
            unavailable_reason: None,
            failure_reason: Some(error.public_message().to_owned()),
        }
    }

    /// Generate the MCP client config used by the legacy desktop settings page; the address must
    /// come from the actually bound handle.
    fn client_json(endpoint: &str) -> String {
        serde_json::json!({
            "mcpServers": {
                "kerminal": {
                    "type": "http",
                    "url": endpoint
                }
            }
        })
        .to_string()
    }

    /// Try to send a real bind/start failure event to the desktop notification policy; a
    /// notification failure does not override the original MCP error.
    async fn notify_start_failure(&self, error: &AppError) {
        let visibility = self
            .notifications
            .window_visibility()
            .unwrap_or(WindowVisibility::Foreground);
        if let Err(notification_error) = self
            .notifications
            .notify(
                DesktopNotificationEvent::McpServerFailed {
                    port: Some(self.current_config().bind_address().port()),
                    reason: Some(error.public_message().to_owned()),
                    importance: Some(NotificationImportance::High),
                },
                visibility,
            )
            .await
        {
            tracing::debug!(
                code = notification_error.public_code().as_str(),
                "MCP start failure notification could not be submitted"
            );
        }
    }

    /// Reject start requests missing production tool families, avoiding advertising the whole
    /// catalog while some services are unwired.
    fn ensure_available(&self) -> AppResult<()> {
        if self.unavailable_reason.is_some() {
            Err(AppError::unsupported(
                "MCP runtime services are unavailable",
            ))
        } else if self.shutting_down.load(Ordering::Acquire) {
            Err(AppError::cancelled("MCP runtime is shutting down"))
        } else {
            Ok(())
        }
    }

    /// Acquire the serial control gate; only the wait for the gate is cancellable, and once the
    /// owner is obtained the operation completes on its own or keeps a retry handle.
    async fn acquire_start_gate(
        &self,
        cancellation: &CancellationToken,
    ) -> AppResult<MutexGuard<'_, ()>> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AppError::cancelled("MCP start was cancelled")),
            guard = self.operation_gate.lock() => Ok(guard),
        }
    }

    /// Wait for the control gate until the desktop shared deadline; timeout only aborts the wait
    /// and does not drop the existing listener owner.
    async fn acquire_stop_gate(&self, deadline: Instant) -> AppResult<MutexGuard<'_, ()>> {
        timeout_at(deadline, self.operation_gate.lock())
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source(
                    "MCP runtime operation deadline elapsed",
                    error,
                )
            })
    }

    /// Compute the real state snapshot; client JSON is exposed only when a listener exists and
    /// all Agent contexts are synced.
    fn running_snapshot(&self, endpoint: String) -> McpRuntimeSnapshot {
        McpRuntimeSnapshot {
            client_json: Some(Self::client_json(&endpoint)),
            state: McpRuntimeState::Running,
            bind_mode: self.current_bind_mode(),
            endpoint: Some(endpoint),
            endpoint_sync_pending: false,
            unavailable_reason: None,
            failure_reason: None,
        }
    }

    /// The endpoint in the generated state matches the bound handle; it is not derived from
    /// settings or the requester.
    fn current_endpoint(owner: &RuntimeOwner) -> Option<String> {
        owner
            .server
            .as_ref()
            .map(|server| server.endpoint().to_owned())
    }

    /// Complete stop and endpoint cleanup with the same owner; timeout or CAS conflict keeps the
    /// original sync task for retry.
    async fn stop_inner(&self, deadline: Instant) -> AppResult<McpRuntimeSnapshot> {
        let _gate = self.acquire_stop_gate(deadline).await?;
        let mut owner = timeout_at(deadline, self.owner.lock())
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("MCP runtime owner deadline elapsed", error)
            })?;
        let had_server = owner.server.is_some();

        if !had_server && owner.pending_sync.is_none() {
            let current = self.snapshot();
            // This path is only taken when the owner has no retryable listener or endpoint sync
            // task; if unfinished resources exist, continue to the real shutdown/sync path below
            // and never mask the owner with state cleanup.
            // Failed clears the old failure reason so the next start begins from a clear Stopped state.
            if matches!(
                current.state,
                McpRuntimeState::Starting | McpRuntimeState::Failed
            ) {
                self.publish(McpRuntimeSnapshot::stopped());
                return Ok(self.snapshot());
            }
            return Ok(current);
        }

        let endpoint_sync_pending = owner.pending_sync.is_some();
        if let Some(server) = owner.server.as_mut() {
            let endpoint = server.endpoint().to_owned();
            self.publish(McpRuntimeSnapshot {
                state: McpRuntimeState::Stopping,
                bind_mode: self.current_bind_mode(),
                endpoint: Some(endpoint.clone()),
                client_json: None,
                endpoint_sync_pending,
                unavailable_reason: None,
                failure_reason: None,
            });
            server.begin_shutdown();
            if let Err(error) = server.shutdown_until(deadline).await {
                let snapshot = self.snapshot_with_failure(
                    McpRuntimeState::Stopping,
                    Some(endpoint),
                    endpoint_sync_pending,
                    &error,
                );
                self.publish(snapshot);
                return Err(error);
            }
            owner.server = None;
            owner.server_identity = None;
            let mut shutdown = self
                .active_shutdown
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *shutdown = None;
        }

        let should_sync_clear = owner.pending_sync.is_some() || had_server;
        self.publish(McpRuntimeSnapshot {
            state: McpRuntimeState::Stopped,
            bind_mode: self.current_bind_mode(),
            endpoint: None,
            client_json: None,
            endpoint_sync_pending: should_sync_clear,
            unavailable_reason: None,
            failure_reason: None,
        });
        if !should_sync_clear {
            return Ok(self.snapshot());
        }

        // The post-stop None write is driven only by this stop owner; it is not cancelled again
        // by the desktop shutdown token.
        drop(owner);
        let sync_result = self
            .progress_endpoint_sync(None, None, Some(deadline))
            .await;
        match sync_result {
            Ok(()) => {
                self.publish(McpRuntimeSnapshot::stopped());
                Ok(self.snapshot())
            }
            Err(error) => {
                let snapshot =
                    self.snapshot_with_failure(McpRuntimeState::Stopped, None, true, &error);
                self.publish(snapshot);
                Err(error)
            }
        }
    }
}

/// Serialize close requests and Running snapshot publication under the same short sync lock.
///
/// @author kongweiguang
pub(super) fn with_running_publication_gate(
    active_shutdown: &StdMutex<Option<ActiveShutdown>>,
    shutting_down: &AtomicBool,
    expected_identity: &Arc<()>,
    publish_running: impl FnOnce(),
    publish_stopping: impl FnOnce(),
) -> bool {
    let active_shutdown = active_shutdown
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let may_publish = !shutting_down.load(Ordering::Acquire)
        && active_shutdown.as_ref().is_some_and(|active| {
            Arc::ptr_eq(&active.identity, expected_identity) && !active.cancellation.is_cancelled()
        });
    if may_publish {
        publish_running();
    } else {
        publish_stopping();
    }
    may_publish
}

/// Linearize listener cancellation and the shutdown flag within the Running publication gate.
///
/// @author kongweiguang
pub(super) fn request_runtime_shutdown(
    active_shutdown: &StdMutex<Option<ActiveShutdown>>,
    shutting_down: &AtomicBool,
) {
    let active_shutdown = active_shutdown
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    shutting_down.store(true, Ordering::Release);
    if let Some(active) = active_shutdown.as_ref() {
        active.cancellation.cancel();
    }
}
