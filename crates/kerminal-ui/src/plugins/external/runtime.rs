//! Async boundary between native views and the application runtime service; no I/O on the window thread.
//!
//! @author kongweiguang

use std::{future::Future, pin::Pin, sync::Arc, time::Instant};

use kerminal_application::{
    AppResult,
    plugin_ports::{PluginViewIdentity, PluginViewSavedState, PreparedPlugin},
};
use kerminal_domain::plugins::{PluginId, PluginRuntimeState};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// Submitted async work owns its request data, allowing it to be scheduled on the application-shared executor.
pub type RuntimeFuture<T> = Pin<Box<dyn Future<Output = AppResult<T>> + Send + 'static>>;

/// The subscriber is exclusively owned by a single view entity; receiving futures borrow it to preserve message ordering.
pub type RuntimeEventFuture<'a> =
    Pin<Box<dyn Future<Output = AppResult<Option<RuntimeEvent>>> + Send + 'a>>;

/// All calls bind the host instance and expected process generation; the first open may wait for the service process to start.
/// The params of `view.open` are `{scope, state_version?, state?}`; both state fields must either
/// be present together or omitted together. The adapter converts them into application-layer open parameters instead of forwarding verbatim.
/// `view.action`/`view.fetch` use protocol fields; the adapter pins the instance by identity.
/// `view.snapshot`/`view.close` return `{state_version?, state?}` per the application port;
/// `view.visibility` is a `{visible, focused}` notification and never fakes a request receipt.
pub struct RuntimeRequest {
    pub identity: PluginViewIdentity,
    pub process_generation: Option<u64>,
    pub method: String,
    pub params: Value,
    pub deadline: Instant,
    pub cancellation: CancellationToken,
}

/// Replies must carry the actual process generation so the renderer can reject late results issued before a restart.
#[derive(Clone, Debug)]
pub struct RuntimeReply {
    pub process_generation: u64,
    pub value: Value,
}

/// Native views must distinguish updates, process state, progress and subscription loss; loss is never interpreted as a normal close.
#[derive(Clone, Debug)]
pub enum RuntimeEvent {
    ViewUpdate {
        identity: PluginViewIdentity,
        process_generation: u64,
        patch: Value,
    },
    ViewState {
        identity: PluginViewIdentity,
        state: PluginViewSavedState,
    },
    ProcessState {
        plugin: PluginId,
        state: PluginRuntimeState,
    },
    Progress {
        identity: PluginViewIdentity,
        process_generation: u64,
        token: String,
        message: Option<String>,
        percent: Option<f64>,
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
    ResyncRequired {
        skipped: u64,
    },
}

/// Subscription close and message overflow are expressed separately; consumers must not treat missing updates as complete state.
pub trait RuntimeSubscription: Send + 'static {
    /// Uses the caller's cooperative cancellation, avoiding permanent occupation of the shared executor after window close.
    fn recv(&mut self, cancellation: CancellationToken) -> RuntimeEventFuture<'_>;
}

/// The factory only holds the application adapter; process, disk and transport implementations must not depend on GPUI.
pub trait AsyncViewRuntime: Send + Sync + 'static {
    /// Test adapters may omit dev resources; the desktop runtime returns the most recently confirmed frozen version.
    fn prepared_plugin(&self, _plugin: &PluginId) -> AppResult<Option<Arc<PreparedPlugin>>> {
        Ok(None)
    }

    /// Only reopens already-registered target instances without replaying actions; test ports without this capability return an explicit error.
    fn retry_reopen(
        &self,
        _identity: PluginViewIdentity,
        _deadline: Instant,
        _cancellation: CancellationToken,
    ) -> RuntimeFuture<u64> {
        Box::pin(async {
            Err(kerminal_application::AppError::unsupported(
                "插件视图重试不可用",
            ))
        })
    }

    /// Explicitly retries opening a view whose registration has not yet succeeded: clears the plugin failure state before executing `view.open`.
    /// Falls back to `request` by default, keeping unsupervised test stubs backward compatible.
    ///
    /// @author kongweiguang
    fn retry_open(&self, request: RuntimeRequest) -> RuntimeFuture<RuntimeReply> {
        self.request(request)
    }

    /// Acknowledged requests are never replayed automatically; after timeout or cancellation the user or use case explicitly decides the next step.
    fn request(&self, request: RuntimeRequest) -> RuntimeFuture<RuntimeReply>;

    /// Notifications like visibility never fake request receipts, but still pin generation and an absolute deadline.
    fn notify(&self, request: RuntimeRequest) -> RuntimeFuture<()>;

    /// The subscription must be created before issuing open, preventing the first update from being lost before listening starts.
    fn subscribe(&self, identity: &PluginViewIdentity) -> AppResult<Box<dyn RuntimeSubscription>>;

    /// Restored state comes from the application-layer confirmed cache and must not block the synchronous ContentInstance snapshot.
    fn cached_state(
        &self,
        identity: &PluginViewIdentity,
    ) -> AppResult<Option<PluginViewSavedState>>;

    /// After subscription overflow, read the latest complete data; a missing snapshot must explicitly return None and wait for recovery.
    /// Implementations must atomically advance the instance's subscription cursor before returning a snapshot, filtering events not newer than the snapshot revision;
    /// the caller likewise discards already-delivered but not-yet-applied buffered patches, preventing old messages from overwriting newer snapshots.
    fn cached_data(&self, identity: &PluginViewIdentity) -> AppResult<Option<Value>>;

    /// Credentials go only to the host Vault; returns persistable references without passing plaintext to plugin RPC.
    fn store_secret(
        &self,
        identity: PluginViewIdentity,
        binding: String,
        secret: Zeroizing<String>,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<String>;
}
