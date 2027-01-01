//! It is a pure data port between the external plugin service and the host adapter.
//! @author kongweiguang

use std::{
    error::Error,
    fmt::{Display, Formatter},
    sync::{Arc, Weak},
    time::Instant,
};

use async_trait::async_trait;
use kerminal_domain::plugins::{PluginId, PluginRuntimeState};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub use crate::external_contributions::PreparedPlugin;
use crate::{AppError, AppResult};

/// The generation of instances is independent of the generation of processes. Even when the view is closed and reopened, the callback for old processes cannot be triggered on new instances.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PluginViewIdentity {
    pub plugin: PluginId,
    pub view: String,
    pub instance: String,
    pub generation: u64,
}

/// The cache only stores the verified states, so that the synchronization of ContentInstance snapshots does not wait for the process to complete.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginViewSavedState {
    pub state_version: u32,
    pub state: Value,
}

/// The cache and revision numbers are read under the same instance lock, allowing subscribers to filter buffer events before the snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginViewDataSnapshot {
    pub revision: u64,
    pub data: Value,
}

/// Business-related errors are caused by specific plugin protocol error codes. The text has been truncated to the appropriate length, and any special characters have been removed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginBusinessError {
    code: i32,
    message: String,
}

impl PluginBusinessError {
    /// Only cases involving business errors are allowed to include additional information about plugins. This helps prevent users from being exposed to information related to protocol issues or system failures.
    pub fn new(code: i32, message: &str) -> Option<Self> {
        use kerminal_plugin_protocol::error_code::{PLUGIN_BUSINESS_MAX, PLUGIN_BUSINESS_MIN};
        if !(PLUGIN_BUSINESS_MIN..=PLUGIN_BUSINESS_MAX).contains(&code) {
            return None;
        }
        let message: String = message.chars().filter_map(|character| {
            if character.is_control() {
                Some(' ')
            } else if matches!(character, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}') {
                None
            } else {
                Some(character)
            }
        }).take(200).collect();
        Some(Self {
            code,
            message: message.trim().to_owned(),
        })
    }

    /// The protocol business category is retained for use by callers, allowing them to provide targeted feedback regarding their plugins.
    pub fn code(&self) -> i32 {
        self.code
    }

    /// The consumer explicitly extracts the controlled text; the general display for AppError remains fixed, with no need for masking.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl Display for PluginBusinessError {
    /// This type of information is only displayed when the caller explicitly unwraps the business error messages. The content has been truncated, and any control characters have been removed.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for PluginBusinessError {}

/// Only those plugin-related errors that have been verified are displayed. Ordinary internal errors cannot be exposed to the interface.
pub fn plugin_business_error(error: &AppError) -> Option<&PluginBusinessError> {
    error.source()?.downcast_ref::<PluginBusinessError>()
}

/// The observer only performs synchronization-related operations such as memory checksum verification and submission. The actual transmission occurs before reading the next frame.
pub type PluginResponseObserver = Box<dyn FnOnce(&Value) -> AppResult<()> + Send + 'static>;

/// The events related to service release always carry the instance identity confirmed by the host. When subscriptions are delayed, the cache needs to be reread.
#[derive(Clone, Debug)]
pub enum PluginRuntimeEvent {
    ProcessState {
        plugin: PluginId,
        state: PluginRuntimeState,
    },
    ViewUpdate {
        identity: PluginViewIdentity,
        process_generation: u64,
        revision: u64,
        patch: Value,
    },
    ViewState {
        identity: PluginViewIdentity,
        state: PluginViewSavedState,
    },
    ViewClosed {
        identity: PluginViewIdentity,
        state: Option<PluginViewSavedState>,
    },
    Progress {
        plugin: PluginId,
        generation: u64,
        params: Value,
    },
    ResourcesReloaded {
        plugin: PluginId,
        prepared: Arc<PreparedPlugin>,
    },
    ViewReopened {
        identity: PluginViewIdentity,
        process_generation: u64,
    },
    ViewReopenFailed {
        identity: PluginViewIdentity,
        process_generation: u64,
        message: String,
    },
    ResourcesReloadFailed {
        plugin: PluginId,
        message: String,
    },
}

/// Only the protocol error code and controlled text are transmitted to avoid exposing the host's error source across processes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginHostError {
    pub code: i32,
    pub message: String,
}

/// The application service is a common permission gate for both external plugin processes' callbacks and the host's ability calls.
#[async_trait]
pub trait PluginHostRouter: Send + Sync + 'static {
    /// View updates can only be modified in memory through synchronization. Readers must call operations in the order of messages received; no I/O operations can be performed here.
    fn ordered_view_update(
        &self,
        _plugin: &PluginId,
        _generation: u64,
        _params: Value,
    ) -> Result<Value, PluginHostError> {
        Err(PluginHostError {
            code: kerminal_plugin_protocol::error_code::METHOD_NOT_FOUND,
            message: "method not found".into(),
        })
    }

    /// The process identity and generation are provided by the supervisor, and the identities reported by plugins cannot be trusted.
    async fn route(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, PluginHostError>;
}

/// The host capabilities are called only after permission checks have been performed. The specific UI, Vault, and other implementations are injected by the composite root.
#[async_trait]
pub trait PluginHostApi: Send + Sync + 'static {
    /// When the instance is empty, actions such as dialog boxes should not be implicitly associated with the current window.
    async fn invoke(
        &self,
        plugin: &PluginId,
        generation: u64,
        instance: Option<&PluginViewIdentity>,
        method: &str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, PluginHostError>;
}

/// The messages from the original processes are only used as input for the application use cases and are not directly exposed to the interface.
#[derive(Clone, Debug)]
pub struct PluginProcessMessage {
    pub plugin: PluginId,
    pub generation: u64,
    pub method: String,
    pub params: Value,
}

/// Process ownership and I/O remain on the infrastructure; each invocation has a fixed absolute deadline and generation.
// The observers and original invocation parameters must be transmitted to the transport layer in an atomic manner, so that the view state can be submitted sequentially per frame.
#[allow(clippy::too_many_arguments)]
#[async_trait]
pub trait PluginProcessPort: Send + Sync + 'static {
    /// Weak references break the ownership relationship between services and the process supervisor. After it is disabled, the application service will no longer be retained.
    fn register_host_router(&self, router: Weak<dyn PluginHostRouter>) -> AppResult<()>;

    /// Read the actual status of the supervised processes, afin to recheck the balance in case of event loss.
    fn state(&self, plugin: &PluginId) -> AppResult<PluginRuntimeState>;

    /// The same plugin only starts one process at a time; returns the current generation of the process that has completed the handshake.
    async fn activate(&self, plugin: &PluginId, deadline: Instant) -> AppResult<u64>;

    /// Only clear user-retry mechanisms can resolve failure states. If such mechanisms are not implemented, an error must be returned.
    async fn retry(&self, _plugin: &PluginId, _deadline: Instant) -> AppResult<u64> {
        Err(crate::AppError::unsupported("插件进程不支持重试"))
    }

    /// The development of heavy loads requires that the old generation be completely reclaimed before starting again. Process adapters that have not been implemented must explicitly refuse to do so.
    async fn restart(&self, _plugin: &PluginId, _deadline: Instant) -> AppResult<u64> {
        Err(crate::AppError::unsupported("插件进程不支持重启"))
    }

    /// The transport layer is responsible for bounded request tables, cancel messages, and rejection from older generations. It does not automatically replay side effects.
    async fn call(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value>;

    /// The observer must submit its results before reading any subsequent view frames. The default path is only available for serial simulators.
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
        let response = self
            .call(plugin, generation, method, params, deadline, cancellation)
            .await?;
        observer(&response)?;
        Ok(response)
    }

    /// The notification does not wait for business responses, but is still subject to generation, frame division, and sending deadlines.
    async fn notify(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> AppResult<()>;

    /// Subscriptions only reflect the messages actually sent by the supervised processes. Any delays are explicitly handled at the use case level.
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage>;

    /// All plugins share the deadline provided by the caller. If the timeout occurs, it cannot be claimed as if the resources have been reclaimed.
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()>;
}

/// The interface only calls the relevant application services and utilizes the frozen resources available. It does not create processes or read files directly.
#[async_trait]
pub trait PluginRuntime: Send + Sync + 'static {
    /// Obtain the resources that are frozen during startup. It’s possible to construct the native view even before the process starts.
    fn prepared_plugin(&self, id: &PluginId) -> AppResult<Arc<PreparedPlugin>>;

    /// Register the host instance and request to open it; timeout and cancel do not affect the binding of other instances.
    async fn open(
        &self,
        identity: PluginViewIdentity,
        scope: Value,
        state: Option<PluginViewSavedState>,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value>;

    /// The ordinary view calls the current instance identity. The caller is responsible for selecting a timeout based on specific actions.
    async fn invoke(
        &self,
        identity: &PluginViewIdentity,
        method: &str,
        params: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value>;

    /// Read the most recent valid state synchronously; return None if no snapshot is available, without creating an empty state.
    fn cached_state(
        &self,
        identity: &PluginViewIdentity,
    ) -> AppResult<Option<PluginViewSavedState>>;

    /// Request a new asynchronous snapshot and update the cache. The successful event must be associated with the original instance generation.
    async fn snapshot(
        &self,
        identity: &PluginViewIdentity,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<PluginViewSavedState>;

    /// Return the final state in the closed receipt; the host is responsible for persisting this state before removing the instance.
    async fn close(
        &self,
        identity: &PluginViewIdentity,
        deadline: Instant,
    ) -> AppResult<Option<PluginViewSavedState>>;

    /// Receiving status updates, patch notifications, and final shutdown announcements; reading the cache again after a delay.
    fn subscribe(&self) -> broadcast::Receiver<PluginRuntimeEvent>;
}

/// The port is opened by a controlled external browser; only verified `https://` URLs are allowed, for reuse by the host API in windowless scenarios.
///
/// The reason for abstracting this port independently at the application layer is that
/// `shell.openExternal` no longer assumes that a GPUI window context is always present. Both
/// OneShot and background MCP plugins can still access external links through the controlled
/// infrastructure adapter.
///
/// @author kongweiguang
#[async_trait]
pub trait ExternalBrowserPort: Send + Sync + 'static {
    /// The `https://` URL has been verified and can be accessed. The success response indicates that the system launcher has accepted the request.
    async fn open_external(&self, url: &str, cancellation: CancellationToken) -> AppResult<()>;
}
