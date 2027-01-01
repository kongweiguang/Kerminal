//! MCP runtime start/stop state transitions over the single retained listener owner.
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    mcp_runtime::{McpRuntimeControl, McpRuntimeSnapshot},
    preferences::settings::McpSettings,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::McpServer;

use super::{
    ActiveShutdown, McpRuntimeController, McpRuntimeSnapshot as Snapshot, McpRuntimeState as State,
    RuntimeOwner, request_runtime_shutdown, with_running_publication_gate,
};

#[async_trait::async_trait]
impl McpRuntimeControl for McpRuntimeController {
    /// Read the most recently published state immediately, without waiting for the control gate
    /// or persistent workspace sync.
    fn snapshot(&self) -> McpRuntimeSnapshot {
        match self.snapshot.read() {
            Ok(snapshot) => snapshot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Start after reading saved settings serially, avoiding interleaving with port replacement
    /// or stop operations.
    async fn start(&self, cancellation: CancellationToken) -> AppResult<McpRuntimeSnapshot> {
        let _configuration = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("MCP start was cancelled")),
            guard = self.configuration_gate.lock() => guard,
        };
        if self.owner.lock().await.server.is_none()
            && let Some(preferences) = &self.preferences
        {
            let loaded = preferences.load_settings().await?;
            self.set_config(loaded.settings.mcp)?;
        }
        self.start_core(cancellation, None).await
    }

    /// Stop the listener and then clean up the active Agent endpoint; on timeout the controller
    /// still holds the handle for another attempt.
    async fn stop_until(&self, deadline: Instant) -> AppResult<McpRuntimeSnapshot> {
        let _configuration = tokio::time::timeout_at(deadline, self.configuration_gate.lock())
            .await
            .map_err(|_| AppError::timeout("MCP configuration operation"))?;
        self.stop_inner(deadline).await
    }

    /// Startup restore reads settings only once inside the same configuration gate and starts
    /// directly from that validated snapshot.
    ///
    /// Do not read `autoStart` first and then call the ordinary `start`: between the two reads
    /// auto-start may be disabled or the port changed, causing this start to use a configuration
    /// different from the confirmed value.
    async fn restore_on_startup(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<McpRuntimeSnapshot> {
        let _configuration = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("MCP restore was cancelled")),
            guard = self.configuration_gate.lock() => guard,
        };
        let Some(preferences) = self.preferences.as_ref() else {
            return Ok(self.snapshot());
        };
        let loaded = preferences.load_settings().await?;
        if !loaded.settings.mcp.auto_start {
            return Ok(self.snapshot());
        }
        self.start_from_settings(loaded.settings.mcp, cancellation)
            .await
    }

    /// A manual start first persists the enable intent, then reuses the same owner's start flow.
    ///
    /// Once settings commit has really begun it is no longer discarded by cancellation; start
    /// failures such as port-in-use only affect this start, and the confirmed `autoStart` remains
    /// for the next start or explicit user disable, avoiding "succeeds now, lost on restart".
    async fn start_manually(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<McpRuntimeSnapshot> {
        let _configuration = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("MCP start was cancelled")),
            guard = self.configuration_gate.lock() => guard,
        };
        self.ensure_available()?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("MCP start was cancelled"));
        }
        let confirmed = self
            .persist_auto_start(true, None, Some(&cancellation))
            .await?;
        self.start_from_settings(confirmed.settings.mcp, cancellation)
            .await
    }

    /// A manual stop first confirms the disable intent, then winds down the same owner; if the
    /// intent cannot be confirmed, the listener must not be torn down first.
    ///
    /// A wind-down failure or timeout keeps the original handle for another attempt, while
    /// `autoStart = false` on disk guarantees the next start will not relaunch it; `Failed` with no
    /// listener also clears the failure state here.
    async fn stop_manually_until(&self, deadline: Instant) -> AppResult<McpRuntimeSnapshot> {
        let _configuration = tokio::time::timeout_at(deadline, self.configuration_gate.lock())
            .await
            .map_err(|_| AppError::timeout("MCP configuration operation"))?;
        // Do not start a disk commit that cannot be wound down in this round once the deadline
        // has elapsed; a commit already begun is still awaited to completion, and the future
        // must not be dropped via timeout to fabricate an "unknown disk result".
        if Instant::now() >= deadline {
            return Err(AppError::timeout("MCP configuration operation"));
        }
        self.persist_auto_start(false, Some(deadline), None).await?;
        self.stop_inner(deadline).await
    }

    /// Listening and settings writes reuse the same serial owner, avoiding interleaving with
    /// concurrent start/stop.
    async fn apply_settings(
        &self,
        settings: kerminal_application::preferences::settings::McpSettings,
        expected_revision: Option<kerminal_domain::preferences::ConfigRevision>,
        cancellation: CancellationToken,
    ) -> AppResult<kerminal_application::preferences::settings::VersionedSettings> {
        self.apply_configuration(settings, expected_revision, cancellation)
            .await
    }

    /// List only the interface addresses currently allowed by the listener.
    async fn lan_addresses(&self) -> AppResult<Vec<std::net::Ipv4Addr>> {
        self.current_lan_addresses().await
    }

    /// Sensitive client config is created only on explicit copy and is not written into the
    /// ordinary state snapshot.
    async fn lan_client_config(
        &self,
        address: std::net::Ipv4Addr,
    ) -> AppResult<kerminal_application::mcp_runtime::McpClientConfig> {
        self.create_lan_client_config(address).await
    }

    /// Synchronously close intake and send cancellation to the current listener and starting
    /// Agent context.
    fn begin_shutdown(&self) {
        request_runtime_shutdown(&self.active_shutdown, &self.shutting_down);
        let current = self.snapshot();
        if matches!(
            current.state,
            State::Starting | State::Synchronizing | State::Running
        ) {
            self.publish(Snapshot {
                state: State::Stopping,
                bind_mode: current.bind_mode,
                endpoint: current.endpoint,
                client_json: None,
                endpoint_sync_pending: current.endpoint_sync_pending,
                unavailable_reason: current.unavailable_reason,
                failure_reason: Some("MCP runtime is shutting down".to_owned()),
            });
        }
    }

    /// Stop the runtime with the desktop's shared deadline; on failure keep the handle and
    /// endpoint sync task.
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.begin_shutdown();
        self.stop_until(deadline).await.map(|_| ())
    }
}

impl McpRuntimeController {
    /// Start with settings confirmed inside the configuration gate, without re-reading
    /// preferences; manual start and startup restore share this path.
    ///
    /// Only replace the start draft when there is no existing listener; a running listen address
    /// must follow the actual handle, and a confirmation action must not move the snapshot to an
    /// unbound port.
    async fn start_from_settings(
        &self,
        settings: McpSettings,
        cancellation: CancellationToken,
    ) -> AppResult<McpRuntimeSnapshot> {
        if self.owner.lock().await.server.is_none() {
            self.set_config(settings)?;
        }
        self.start_core(cancellation, None).await
    }

    /// Start the single listener and sync the Agent workspace endpoint; on failure keep the
    /// listener and the retry owner.
    pub(super) async fn start_core(
        &self,
        cancellation: CancellationToken,
        reserved: Option<tokio::net::TcpListener>,
    ) -> AppResult<McpRuntimeSnapshot> {
        self.ensure_available()?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("MCP start was cancelled"));
        }
        let _gate = self.acquire_start_gate(&cancellation).await?;
        self.ensure_available()?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("MCP start was cancelled"));
        }
        let mut owner = self.owner.lock().await;

        if owner.server.is_none()
            && owner
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.desired_endpoint.is_none())
        {
            drop(owner);
            if let Err(error) = self
                .progress_endpoint_sync(None, Some(cancellation.clone()), None)
                .await
            {
                self.publish(self.snapshot_with_failure(State::Stopped, None, true, &error));
                drop(_gate);
                if error.public_code() != PublicErrorCode::Cancelled {
                    self.notify_start_failure(&error).await;
                }
                return Err(error);
            }
            owner = self.owner.lock().await;
        }

        if let Some(server) = owner.server.as_ref()
            && server.shutdown_signal().is_cancelled()
        {
            let endpoint = server.endpoint().to_owned();
            self.publish(Snapshot {
                state: State::Stopping,
                bind_mode: self.current_bind_mode(),
                endpoint: Some(endpoint),
                client_json: None,
                endpoint_sync_pending: owner.pending_sync.is_some(),
                unavailable_reason: None,
                failure_reason: Some("MCP listener shutdown is pending; retry stop".to_owned()),
            });
            return Err(AppError::conflict(
                "MCP listener shutdown is pending; retry stop",
            ));
        }

        if let Some(endpoint) = Self::current_endpoint(&owner)
            && owner.pending_sync.is_none()
        {
            let identity = owner.server_identity.as_ref().ok_or_else(|| {
                AppError::infrastructure("MCP listener owner identity is missing")
            })?;
            return self.publish_running_if_current(&owner, identity, endpoint);
        }

        if owner.server.is_none() {
            self.publish(Snapshot {
                state: State::Starting,
                bind_mode: self.current_bind_mode(),
                endpoint: None,
                client_json: None,
                endpoint_sync_pending: false,
                unavailable_reason: None,
                failure_reason: None,
            });
            let config = self.current_config();
            let settings = self
                .settings
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let server_result = async {
                let token = if settings.bind_mode
                    == kerminal_application::preferences::settings::McpBindMode::Lan
                {
                    let reference = settings
                        .token_ref
                        .as_deref()
                        .ok_or_else(|| AppError::invalid("局域网 MCP 缺少访问令牌引用"))?;
                    let store = self
                        .token_store
                        .as_ref()
                        .ok_or_else(|| AppError::unsupported("MCP 令牌服务不可用"))?;
                    Some(store.load_or_create(Some(reference)).await?)
                } else {
                    None
                };
                // Every listener start reuses the controller's single settings repository; Agent
                // command routing reads the committed value at request time, so start/stop or
                // restart does not produce a second snapshot.
                let mut services = self.services.clone();
                if services.preferences.is_none() {
                    services.preferences = self.preferences.clone();
                }
                McpServer::start_authorized(&self.runtime, services, config, token, reserved).await
            }
            .await;
            let server = match server_result {
                Ok(server) => server,
                Err(error) => {
                    self.publish(self.snapshot_with_failure(State::Failed, None, false, &error));
                    drop(owner);
                    drop(_gate);
                    self.notify_start_failure(&error).await;
                    return Err(error);
                }
            };
            let endpoint = server.endpoint().to_owned();
            let shutdown_signal = server.shutdown_signal();
            let server_identity = std::sync::Arc::new(());
            owner.server = Some(server);
            owner.server_identity = Some(server_identity.clone());
            owner.pending_sync = Some(super::synchronization::PendingEndpointSync {
                desired_endpoint: Some(endpoint.clone()),
                task_endpoint: None,
                cancellation: None,
                task: None,
            });
            let mut active_shutdown = self
                .active_shutdown
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *active_shutdown = Some(ActiveShutdown {
                identity: server_identity,
                cancellation: shutdown_signal.clone(),
            });
            if self.shutting_down.load(Ordering::Acquire) {
                shutdown_signal.cancel();
            }
            drop(active_shutdown);
            if self.shutting_down.load(Ordering::Acquire) {
                if let Some(shutdown) = owner.server.as_ref() {
                    shutdown.begin_shutdown();
                }
                self.publish(Snapshot {
                    state: State::Stopping,
                    bind_mode: self.current_bind_mode(),
                    endpoint: Some(endpoint),
                    client_json: None,
                    endpoint_sync_pending: true,
                    unavailable_reason: None,
                    failure_reason: Some("MCP runtime is shutting down".to_owned()),
                });
                return Err(AppError::cancelled("MCP runtime is shutting down"));
            }
        }

        let endpoint = Self::current_endpoint(&owner)
            .ok_or_else(|| AppError::infrastructure("MCP listener owner disappeared"))?;
        let identity = owner
            .server_identity
            .clone()
            .ok_or_else(|| AppError::infrastructure("MCP listener owner identity is missing"))?;
        self.publish(Snapshot {
            state: State::Synchronizing,
            bind_mode: self.current_bind_mode(),
            endpoint: Some(endpoint.clone()),
            client_json: None,
            endpoint_sync_pending: true,
            unavailable_reason: None,
            failure_reason: None,
        });
        drop(owner);
        if let Err(error) = self
            .progress_endpoint_sync(Some(endpoint.clone()), Some(cancellation), None)
            .await
        {
            self.publish(self.snapshot_with_failure(
                State::Synchronizing,
                Some(endpoint),
                true,
                &error,
            ));
            drop(_gate);
            if error.public_code() != PublicErrorCode::Cancelled {
                self.notify_start_failure(&error).await;
            }
            return Err(error);
        }

        let owner = self.owner.lock().await;
        self.publish_running_if_current(&owner, &identity, endpoint)
    }

    /// Publish Running only when the current listener, endpoint sync, and shutdown token still
    /// belong to the same generation of owner.
    fn publish_running_if_current(
        &self,
        owner: &RuntimeOwner,
        expected_identity: &std::sync::Arc<()>,
        endpoint: String,
    ) -> AppResult<Snapshot> {
        let owner_matches = owner.server.as_ref().is_some_and(|server| {
            server.endpoint() == endpoint
                && owner
                    .server_identity
                    .as_ref()
                    .is_some_and(|identity| std::sync::Arc::ptr_eq(identity, expected_identity))
        });
        if !owner_matches || owner.pending_sync.is_some() {
            let shutdown_requested = self.shutting_down.load(Ordering::Acquire)
                || owner
                    .server
                    .as_ref()
                    .is_some_and(|server| server.shutdown_signal().is_cancelled());
            let state = if shutdown_requested {
                State::Stopping
            } else if owner.server.is_some() {
                State::Synchronizing
            } else {
                State::Stopped
            };
            self.publish(Snapshot {
                state,
                bind_mode: self.current_bind_mode(),
                endpoint: Self::current_endpoint(owner),
                client_json: None,
                endpoint_sync_pending: owner.pending_sync.is_some(),
                unavailable_reason: None,
                failure_reason: Some(if shutdown_requested {
                    "MCP runtime is shutting down".to_owned()
                } else {
                    "MCP listener owner changed before startup completed".to_owned()
                }),
            });
            return Err(if shutdown_requested {
                AppError::cancelled("MCP runtime is shutting down")
            } else {
                AppError::conflict("MCP listener owner changed before startup completed")
            });
        }

        let running = self.running_snapshot(endpoint.clone());
        let stopping = Snapshot {
            state: State::Stopping,
            bind_mode: self.current_bind_mode(),
            endpoint: Some(endpoint),
            client_json: None,
            endpoint_sync_pending: false,
            unavailable_reason: None,
            failure_reason: Some("MCP runtime is shutting down".to_owned()),
        };
        let mut published = false;
        let mut rejected = false;
        with_running_publication_gate(
            &self.active_shutdown,
            &self.shutting_down,
            expected_identity,
            || {
                self.publish(running.clone());
                published = true;
            },
            || {
                self.publish(stopping);
                rejected = true;
            },
        );
        if rejected {
            return Err(AppError::cancelled("MCP runtime is shutting down"));
        }
        if !published {
            return Err(AppError::infrastructure(
                "MCP running state publication did not complete",
            ));
        }
        Ok(running)
    }
}
