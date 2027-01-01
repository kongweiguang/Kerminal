//! Application port and UI-safe state projection for MCP runtime control.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_domain::preferences::ConfigRevision;
use std::net::Ipv4Addr;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    AppError, AppResult,
    preferences::settings::{McpBindMode, McpSettings, VersionedSettings},
};

/// Stable Vault identifier dedicated to the service; never borrows any user host identity.
pub const MCP_TOKEN_REFERENCE: &str = "service:kerminal:mcp-token:v1";

/// The token plaintext is held only briefly when establishing the listener or copying the connection configuration.
pub struct McpAccessToken {
    reference: String,
    secret: Zeroizing<String>,
}

impl McpAccessToken {
    /// Accepts only the service-dedicated reference, preventing the UI from using arbitrary Vault entries as network access tokens.
    pub fn new(reference: String, secret: Zeroizing<String>) -> AppResult<Self> {
        if reference != MCP_TOKEN_REFERENCE
            || secret.is_empty()
            || secret.len() > 256
            || !secret.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
            })
        {
            return Err(AppError::invalid("MCP 访问令牌无效"));
        }
        Ok(Self { reference, secret })
    }

    /// The reference may enter settings but cannot substitute for the access token as authentication material.
    pub fn reference(&self) -> &str {
        &self.reference
    }

    /// Only authentication and the explicit copy entry may read the token body.
    pub fn secret(&self) -> &str {
        self.secret.as_str()
    }
}

impl std::fmt::Debug for McpAccessToken {
    /// Connection credentials are never exposed to logs or error receipts.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("McpAccessToken([redacted])")
    }
}

/// Temporary text used when the caller explicitly copies; must never land in runtime snapshots.
pub struct McpClientConfig(Zeroizing<String>);

impl McpClientConfig {
    /// Wrap the token-bearing client configuration at the application boundary to prevent ordinary Debug printing.
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// Readable only by the clipboard entry; the application-held buffer is cleared on release.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for McpClientConfig {
    /// Treat copied content as a sensitive value so error paths never record the full configuration.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("McpClientConfig([redacted])")
    }
}

/// The dedicated Vault port only creates or reads tokens for MCP; it exposes no configuration CRUD tools.
#[async_trait]
pub trait McpTokenStore: Send + Sync {
    /// A missing reference may only be created when LAN access is explicitly enabled; existing references must strictly read the original token.
    async fn load_or_create(&self, reference: Option<&str>) -> AppResult<McpAccessToken>;
}

/// Absolute deadline type shared across application use cases, so UI crates do not depend on Tokio directly.
pub use tokio::time::Instant;

/// Observable phases of the MCP listener; Stopping means cleanup still has an owner and callers may keep retrying stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpRuntimeState {
    Unavailable,
    Stopped,
    Starting,
    Synchronizing,
    Running,
    Stopping,
    Failed,
}

/// MCP runtime snapshot containing no listener, session, or infrastructure handles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpRuntimeSnapshot {
    pub state: McpRuntimeState,
    /// Listening scope of the current listener; falls back to the default local scope when Stopped/Unavailable — does not mean it is still listening.
    pub bind_mode: McpBindMode,
    /// The loopback endpoint the current owner actually bound; retained during stop timeouts for diagnostics.
    pub endpoint: Option<String>,
    /// Copyable configuration is available only in the Running phase, preventing copies of already stopped or closing addresses.
    pub client_json: Option<String>,
    /// True while the listener and Agent workspace endpoint are still syncing, so the UI can offer accurate retry actions.
    pub endpoint_sync_pending: bool,
    /// Unavailable reasons are provided only when the service is not assembled.
    pub unavailable_reason: Option<String>,
    /// Redacted reason for startup failure or incomplete stop, excluding underlying source text.
    pub failure_reason: Option<String>,
}

impl McpRuntimeSnapshot {
    /// Explicit state constructed when there is no service capability, so the UI does not display missing dependencies as stopped.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            state: McpRuntimeState::Unavailable,
            bind_mode: McpBindMode::Loopback,
            endpoint: None,
            client_json: None,
            endpoint_sync_pending: false,
            unavailable_reason: Some(reason.into()),
            failure_reason: None,
        }
    }

    /// Stable initial state before the MCP listener has started in this process.
    pub fn stopped() -> Self {
        Self {
            state: McpRuntimeState::Stopped,
            bind_mode: McpBindMode::Loopback,
            endpoint: None,
            client_json: None,
            endpoint_sync_pending: false,
            unavailable_reason: None,
            failure_reason: None,
        }
    }
}

/// The single application boundary of the MCP runtime; concrete listener ownership is managed by the kerminal-mcp adapter.
#[async_trait]
pub trait McpRuntimeControl: Send + Sync {
    /// Read the latest state snapshot without waiting for long operations, so panels keep refreshing during startup or shutdown.
    fn snapshot(&self) -> McpRuntimeSnapshot;

    /// Ensure the unique listener starts; the cancellation token converges immediately after requesting startup at the safety boundary.
    ///
    /// This is the on-demand startup entry (e.g. Agent requests) and does not write `autoStart`; manual user start/stop uses
    /// `start_manually`, so a single on-demand use is never cemented into next-startup behavior.
    async fn start(&self, cancellation: CancellationToken) -> AppResult<McpRuntimeSnapshot>;

    /// Stop the listener within the caller's unified deadline; on failure or timeout the handle must be retained for another attempt.
    async fn stop_until(&self, deadline: Instant) -> AppResult<McpRuntimeSnapshot>;

    /// Restore once from the persisted intent at desktop startup; implementations must read validated settings exactly once inside the configuration gate
    /// and start from that snapshot, avoiding re-interpreting a `true` read against newer external values during normal startup.
    ///
    /// Adapters that do not own persistent configuration keep the current snapshot; the production adapter overrides this method.
    async fn restore_on_startup(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<McpRuntimeSnapshot> {
        Ok(self.snapshot())
    }

    /// Manual user start: first confirm and persist `autoStart = true` via CAS, then reuse the existing startup flow.
    ///
    /// Startup failure (including port conflicts) keeps the confirmed intent and retries next launch; cancellation can only happen before
    /// touching the listener — an in-flight settings commit is never dropped midway.
    async fn start_manually(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<McpRuntimeSnapshot>;

    /// Manual user stop: first confirm and persist `autoStart = false` via CAS, then finalize within the unified deadline.
    ///
    /// The listener must not be shut down before the stop intent is confirmed; cleanup of the failed state is also allowed when `Failed` has no listener.
    async fn stop_manually_until(&self, deadline: Instant) -> AppResult<McpRuntimeSnapshot>;

    /// Apply listening settings within the same owner and save at the given revision; failures must leave an observable recovery state.
    async fn apply_settings(
        &self,
        _settings: McpSettings,
        _expected_revision: Option<ConfigRevision>,
        _cancellation: CancellationToken,
    ) -> AppResult<VersionedSettings> {
        Err(AppError::unsupported("MCP 监听设置不可用"))
    }

    /// Return IPv4 addresses of the current machine usable by LAN clients; 0.0.0.0 is never treated as a target.
    async fn lan_addresses(&self) -> AppResult<Vec<Ipv4Addr>> {
        Err(AppError::unsupported("MCP 局域网地址不可用"))
    }

    /// Token-bearing client configuration is generated only on explicit copy; ordinary snapshots stay secret-free.
    async fn lan_client_config(&self, _address: Ipv4Addr) -> AppResult<McpClientConfig> {
        Err(AppError::unsupported("MCP 局域网客户端配置不可用"))
    }

    /// Synchronously reject subsequent MCP runtime operations and notify active operations to enter exit finalization.
    fn begin_shutdown(&self);

    /// Finalize with the desktop's shared absolute deadline; on timeout implementations must keep holding unfinished resource owners.
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()>;
}
