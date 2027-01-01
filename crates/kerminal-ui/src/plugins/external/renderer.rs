//! The collection configuration used by external native view entities and the interaction contract with window threads.
//!
//! The collection entity uses `NativeCollection::new(config, window, cx)` to construct and
//! implement `EventEmitter<CollectionEvent>`. The caller updates the cache projection using
//! `apply_page(query: &CollectionQuery, rows: &[PageRow], total: usize, cx)` after completing the
//! new page generation. Subtree queries are maintained based on the parent_key, and only root
//! queries are allowed. When inline data changes occur, it is updated using
//! `apply_data(data: Value, cx)`. Expand events by providing the target state as well.
//! `config.data` represents the unstringed original JSON format. The initial RPC range is set in
//! the next frame request `0..40`.
//!
//! @author kongweiguang

use std::{cmp::Ordering, collections::BTreeMap, ops::Range};

use kerminal_plugin_protocol::{
    native::NativeNode,
    runtime::{ViewFetchSort, ViewSortDirection},
};
use serde_json::Value;

/// The collection entities have exclusive rights to scrolling and selection; both the node structure and data come from the host’s frozen snapshot.
#[derive(Clone, Debug)]
pub struct NativeCollectionConfig {
    pub node_key: String,
    pub node: NativeNode,
    pub data: Value,
    pub translations: BTreeMap<String, String>,
}

/// Each tree node and table sorting entity has its own independent query identity, ensuring that different requests do not share the same pagination cache.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CollectionQuery {
    pub parent_key: Option<String>,
    pub sort: Option<ViewFetchSort>,
}

impl Ord for CollectionQuery {
    /// The location of the cache is determined by combining the parent key, column key, and direction. The protocol type does not need to be exposed for sorting purposes.
    fn cmp(&self, other: &Self) -> Ordering {
        /// The order of sorting is determined by both the columns and the direction. It’s also necessary to distinguish between default sorting and explicit sorting methods.
        fn key(sort: &Option<ViewFetchSort>) -> Option<(&str, bool)> {
            sort.as_ref().map(|sort| {
                (
                    sort.column.as_str(),
                    matches!(sort.direction, ViewSortDirection::Desc),
                )
            })
        }
        self.parent_key
            .cmp(&other.parent_key)
            .then_with(|| key(&self.sort).cmp(&key(&other.sort)))
    }
}

impl PartialOrd for CollectionQuery {
    /// By using common comparison rules with full sequences, we can avoid overlapping between tree-based queries and sorting operations within the ordered cache.
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Page caching uses a unambiguous internal identifier; the node parameter in RPC requests must still be filled with the original node ID.
pub fn collection_cache_key(node: &str, query: &CollectionQuery) -> String {
    /// The optional string includes a length indicator and a presence flag, to prevent collisions caused by delimiters, empty values, or Unicode characters.
    fn append_part(key: &mut String, part: Option<&str>) {
        if let Some(part) = part {
            key.push('1');
            key.push_str(&part.len().to_string());
            key.push(':');
            key.push_str(part);
        } else {
            key.push_str("0:");
        }
    }
    let mut key = String::new();
    append_part(&mut key, Some(node));
    append_part(&mut key, query.parent_key.as_deref());
    append_part(
        &mut key,
        query.sort.as_ref().map(|sort| sort.column.as_str()),
    );
    key.push(match query.sort.as_ref().map(|sort| sort.direction) {
        None => '-',
        Some(ViewSortDirection::Asc) => 'a',
        Some(ViewSortDirection::Desc) => 'd',
    });
    key
}

/// Consume the view entity and arrange the RPC; the drawing and layout callbacks themselves cannot directly initiate requests.
#[derive(Clone, Debug)]
pub enum CollectionEvent {
    Visible {
        node: String,
        range: Range<usize>,
        query: CollectionQuery,
    },
    Sort {
        node: String,
        sort: ViewFetchSort,
    },
    Toggle {
        node: String,
        parent_key: String,
        expanded: bool,
    },
    Activate {
        node: String,
        action: String,
        item_key: String,
    },
}

#[cfg(test)]
#[path = "../../../tests/unit/external_native_renderer.rs"]
mod tests;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyElement, AnyView, App, AppContext as _, Context, Entity, IntoElement, Render, Subscription,
    Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        spinner::Spinner,
    },
    div,
    prelude::*,
};
use kerminal_application::{
    AppError, AppResult,
    executor::ApplicationTaskExecutor,
    plugin_ports::{
        PluginViewIdentity, PluginViewSavedState, PreparedPlugin, plugin_business_error,
    },
};
use kerminal_domain::plugins::PluginRuntimeState;
use kerminal_plugin_protocol::native::NativeView;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{
    collections::NativeCollection,
    inputs::FieldControl,
    runtime::{AsyncViewRuntime, RuntimeEvent, RuntimeReply, RuntimeRequest, RuntimeSubscription},
    state::{ActionTicket, BindingPath},
    view::NativeViewProjection,
};
use crate::plugins::content::{ContentInstanceIdentity, ContentStateChanged};

const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PENDING_UPDATES: usize = 128;

/// The factory only provides frozen resources, application ports, and unique identities. It does not disclose any windows or root information to plugins.
pub struct NativeRendererConfig {
    pub prepared: Arc<PreparedPlugin>,
    pub view: Arc<NativeView>,
    pub identity: PluginViewIdentity,
    pub scope: Value,
    pub saved_state: Option<PluginViewSavedState>,
    pub initial_data: Option<Value>,
    pub runtime: Arc<dyn AsyncViewRuntime>,
    pub executor: ApplicationTaskExecutor,
    pub locale: String,
    pub content_identity: Option<ContentInstanceIdentity>,
    pub embedded_form: Option<(String, AnyView)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum OpenStatus {
    Opening,
    Ready,
    Recovering,
    Failed(String),
}

/// One entity is responsible for one generation of drafts, controls, and instances. All I/O operations are executed through the shared application executor.
pub struct NativeRenderer {
    pub(super) projection: NativeViewProjection,
    pub(super) prepared: Arc<PreparedPlugin>,
    pub(super) identity: PluginViewIdentity,
    pub(super) runtime: Arc<dyn AsyncViewRuntime>,
    pub(super) executor: ApplicationTaskExecutor,
    pub(super) process_generation: Option<u64>,
    pub(super) forms: BTreeMap<String, Result<super::forms::NativeForm, String>>,
    pub(super) fields: BTreeMap<String, FieldControl>,
    pub(super) code_blocks:
        BTreeMap<String, (Entity<gpui_kit::component::input::EditorState>, String)>,
    pub(super) field_errors: BTreeMap<String, String>,
    pub(super) subscriptions: Vec<Subscription>,
    pub(super) collections: BTreeMap<String, Entity<NativeCollection>>,
    pub(super) collection_queries: BTreeMap<String, (String, CollectionQuery)>,
    pub(super) locale: String,
    pub(super) embedded_form: Option<(String, AnyView)>,
    pub(super) active_tabs: BTreeMap<String, String>,
    pub(super) split_states:
        BTreeMap<String, Entity<gpui_kit::component::resizable::ResizableState>>,
    pub(super) cancellation: CancellationToken,
    pub(super) operation_cancellation: CancellationToken,
    watch_active: bool,
    watch_generation: u64,
    watch_cancellation: CancellationToken,
    reload_sequence: u64,
    pending_reload: Option<Arc<PreparedPlugin>>,
    reopened_generation: Option<u64>,
    retired_generation: Option<u64>,
    scope: Value,
    saved_state: Option<PluginViewSavedState>,
    owner: gpui_kit::AnyWindowHandle,
    content_identity: Option<ContentInstanceIdentity>,
    pub(super) status: OpenStatus,
    open_attempt: u64,
    open_in_flight: bool,
    reopen_in_flight: bool,
    reopen_attempt: u64,
    opened: bool,
    pending_updates: Vec<(u64, Value)>,
    needs_resync: bool,
    visible: bool,
    focused: bool,
    pub(super) error: Option<String>,
}

impl NativeRenderer {
    /// The acceptance process only reads real entities and non-secret inputs; credentials in their raw form will never be entered into the diagnostic snapshot.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn external_plugin_acceptance_snapshot(&self, cx: &App) -> Value {
        let status = match &self.status {
            OpenStatus::Opening => "Opening",
            OpenStatus::Ready => "Ready",
            OpenStatus::Recovering => "Recovering",
            OpenStatus::Failed(_) => "Failed",
        };
        let failure = match &self.status {
            OpenStatus::Failed(message) => Some(message.clone()),
            _ => self.error.clone(),
        };
        let fields: Vec<Value> = self
            .fields
            .iter()
            .map(|(key, control)| {
                let (bind, kind, value) = match control {
                    FieldControl::Input {
                        state,
                        bind,
                        secret,
                        ..
                    } => (
                        bind,
                        if *secret { "secret" } else { "input" },
                        if *secret {
                            Value::Null
                        } else {
                            json!(state.read(cx).value().to_string())
                        },
                    ),
                    FieldControl::Textarea { state, bind, .. } => {
                        (bind, "textarea", json!(state.read(cx).value().to_string()))
                    }
                    FieldControl::Select { state, bind, .. } => {
                        (bind, "select", json!(state.read(cx).selected_value()))
                    }
                };
                let dirty = super::state::BindingPath::parse(bind)
                    .ok()
                    .is_some_and(|path| self.projection.state().is_dirty(&path));
                json!({"path": key, "binding": bind, "kind": kind, "value": value, "dirty": dirty})
            })
            .collect();
        json!({
            "status": status, "error": failure,
            "plugin": self.identity.plugin.as_str(), "view": self.identity.view,
            "instance": self.identity.instance, "instanceGeneration": self.identity.generation,
            "processGeneration": self.process_generation,
            "data": self.projection.state().data(),
            "dirty": self.projection.state().has_drafts(),
            "hasDrafts": self.projection.state().has_drafts(),
            "dirtyPaths": self.projection.state().acceptance_dirty_paths(),
            "fields": fields,
        })
    }

    /// Subscriptions occur before the opening of requests; the recovery status of plugins is kept opaque, and no version zero host envelopes are unpacked anymore.
    /// @author kongweiguang
    pub fn mount(
        config: NativeRendererConfig,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Entity<Self>> {
        let subscription = config.runtime.subscribe(&config.identity)?;
        let mut projection = NativeViewProjection::new(Arc::clone(&config.view), 1)
            .with_translations(
                Arc::new(config.prepared.localizations.clone()),
                config.locale.clone(),
            );
        if let Some(data) = config.initial_data {
            projection
                .state_mut()
                .replace_remote(data)
                .map_err(|_| AppError::invalid("插件视图初始数据无效"))?;
        }
        let saved_state = config.saved_state;
        let entity = cx.new(|cx| {
            let cancellation = CancellationToken::new();
            let watch_cancellation = cancellation.child_token();
            let mut renderer = Self {
                projection,
                prepared: config.prepared,
                identity: config.identity,
                runtime: config.runtime,
                executor: config.executor,
                process_generation: None,
                forms: BTreeMap::new(),
                fields: BTreeMap::new(),
                code_blocks: BTreeMap::new(),
                field_errors: BTreeMap::new(),
                subscriptions: Vec::new(),
                collections: BTreeMap::new(),
                collection_queries: BTreeMap::new(),
                locale: config.locale,
                embedded_form: config.embedded_form,
                active_tabs: BTreeMap::new(),
                split_states: BTreeMap::new(),
                cancellation,
                operation_cancellation: CancellationToken::new(),
                watch_active: false,
                watch_generation: 0,
                watch_cancellation,
                reload_sequence: 1,
                pending_reload: None,
                reopened_generation: None,
                retired_generation: None,
                scope: config.scope,
                saved_state,
                owner: window.window_handle(),
                content_identity: config.content_identity,
                status: OpenStatus::Opening,
                open_attempt: 0,
                open_in_flight: false,
                reopen_in_flight: false,
                reopen_attempt: 0,
                opened: false,
                pending_updates: Vec::new(),
                needs_resync: false,
                visible: false,
                focused: false,
                error: None,
            };
            renderer.prepare_controls(window, cx);
            renderer.prepare_collections(window, cx);
            renderer.watch(subscription, cx);
            renderer.open(cx);
            renderer
        });
        Ok(entity)
    }

    /// The snapshot only reads the cache that has been confirmed by the application. It retains the existing plugin recovery materials during failed operations or crash recovery periods.
    pub fn cached_state(&self) -> AppResult<Option<PluginViewSavedState>> {
        match self.runtime.cached_state(&self.identity) {
            Ok(Some(state)) => Ok(Some(state)),
            Ok(None) => Ok(self.saved_state.clone()),
            Err(error)
                if matches!(
                    self.status,
                    OpenStatus::Opening | OpenStatus::Recovering | OpenStatus::Failed(_)
                ) =>
            {
                if self.saved_state.is_some() {
                    Ok(self.saved_state.clone())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Directly return the snapshot of the plugin’s confirmed state, without packaging the version zero host draft envelope anymore.
    /// @author kongweiguang
    pub(crate) fn content_saved_state(&self) -> AppResult<Option<PluginViewSavedState>> {
        self.cached_state()
    }

    /// Local valid edits only notify the existing workspace to adjust the save path, without requiring a plugin snapshot for each key press.
    pub(super) fn notify_content_state_changed(&self, cx: &mut Context<Self>) {
        if let Some(identity) = self.content_identity.clone() {
            let owner = self.owner;
            cx.defer(move |cx| {
                let _ = owner.update(cx, |_, window, cx| {
                    window.dispatch_action(Box::new(ContentStateChanged { identity }), cx);
                });
            });
        }
    }

    /// Any secret writes that are performed during transit must be accompanied by a receipt. This ensures that the write operations aren’t lost if the system crashes or if the operation is aborted during execution.
    pub(crate) fn secret_write_pending(&self) -> bool {
        self.fields.values().any(|field| {
            matches!(field, FieldControl::Input { secret_write: Some(write), .. } if write.is_pending())
        })
    }

    /// The secrets of the custom settings view and illegal inputs do not enter the data model. They must also be involved in disabling the draft gate.
    pub(crate) fn has_uncommitted_inputs(&self, cx: &App) -> bool {
        self.projection.state().has_drafts() || !self.field_errors.is_empty()
            || self.fields.values().any(|field| matches!(field, FieldControl::Input { state, secret: true, .. } if !state.read(cx).value().is_empty()))
    }

    /// Wait for the receipt to be opened before closing it, to avoid leaking resources due to late
    /// opening requests caused by closing before the instance is registered. When closing using
    /// `future`, the absolute deadline set by the caller will still apply; if there is a failure,
    /// the host will still hold the entity in case retrying is necessary.
    pub fn close(&self, deadline: Instant) -> super::runtime::RuntimeFuture<()> {
        if self.open_in_flight || self.reopen_in_flight {
            return Box::pin(async {
                Err(AppError::conflict("插件视图仍在打开，请稍后关闭"))
            });
        }
        if self.secret_write_pending() {
            return Box::pin(async {
                Err(AppError::conflict("插件秘密仍在保存，请稍后关闭"))
            });
        }
        let request = RuntimeRequest {
            identity: self.identity.clone(),
            process_generation: self.process_generation,
            method: "view.close".into(),
            params: json!({}),
            deadline,
            cancellation: CancellationToken::new(),
        };
        let runtime = Arc::clone(&self.runtime);
        Box::pin(async move { runtime.request(request).await.map(|_| ()) })
    }

    /// The display and hiding will be notified after the host completes the navigation. During the opening process, the latest value will be saved, and all notifications will be sent together when the receipt arrives.
    pub fn visibility_changed(&mut self, visible: bool, focused: bool, cx: &mut Context<Self>) {
        if self.visible == visible && self.focused == focused {
            return;
        }
        self.visible = visible;
        self.focused = focused;
        if matches!(self.status, OpenStatus::Ready) {
            self.send_visibility(cx);
        }
    }

    /// Retries are only applicable to cases where the opening process fails explicitly. Actions that fail will not be automatically retried in this way.
    pub(super) fn open(&mut self, cx: &mut Context<Self>) {
        self.open_inner(false, cx);
    }

    /// For the first time, automatic activation now avoids bypassing the supervisor’s interceptions. Only when the user explicitly clicks “Retry” will `retry = true` be transmitted to clear any failed attempts.
    ///
    /// @author kongweiguang
    fn open_inner(&mut self, retry: bool, cx: &mut Context<Self>) {
        if self.open_in_flight {
            return;
        }
        let Some(attempt) = self.open_attempt.checked_add(1) else {
            self.status = OpenStatus::Failed(
                crate::locale::text("视图重试次数已耗尽", "Plugin view retry limit exceeded")
                    .to_string(),
            );
            cx.notify();
            return;
        };
        self.open_attempt = attempt;
        self.open_in_flight = true;
        self.status = OpenStatus::Opening;
        self.error = None;
        let identity = self.identity.clone();
        let params = match &self.saved_state {
            Some(state) => {
                json!({"scope": self.scope, "state_version": state.state_version, "state": state.state})
            }
            None => json!({"scope": self.scope}),
        };
        let runtime = Arc::clone(&self.runtime);
        let executor = self.executor.clone();
        let cancellation = self.cancellation.child_token();
        let deadline = Instant::now() + OPEN_TIMEOUT;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |token| async move {
                    let request = RuntimeRequest {
                        identity,
                        process_generation: None,
                        method: "view.open".into(),
                        params,
                        deadline,
                        cancellation: token,
                    };
                    if retry {
                        runtime.retry_open(request).await
                    } else {
                        runtime.request(request).await
                    }
                })
                .await;
            let _ = this.update_in(cx, |renderer, window, cx| {
                renderer.finish_open(attempt, result, window, cx)
            });
        })
        .detach();
    }

    /// Re-establish the runtime subscription after a disconnection or event flow exit, to avoid `retry()` only restoring the snapshot but permanently losing subsequent events.
    ///
    /// @author kongweiguang
    fn ensure_watch(&mut self, cx: &mut Context<Self>) -> bool {
        if self.watch_active {
            return true;
        }
        match self.runtime.subscribe(&self.identity) {
            Ok(subscription) => {
                self.watch(subscription, cx);
                true
            }
            Err(error) => {
                self.status = OpenStatus::Failed(error.public_message().to_owned());
                cx.notify();
                false
            }
        }
    }

    /// Registered instances can only be restored from application-level snapshots. Re-sending the
    /// “open” request will conflict with existing instances. If the event flow was interrupted
    /// previously, it is necessary to rebuild the `watch()` subscription before restoring the
    /// snapshot, to prevent false restorations from causing loss of subsequent events.
    ///
    /// @author kongweiguang
    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ensure_watch(cx) {
            return;
        }
        if self.pending_reload.is_some() {
            self.finish_development_reload(window, cx);
            if self.pending_reload.is_some() || self.process_generation.is_some() {
                return;
            }
            self.retry_reopen(cx);
            return;
        }
        if !self.opened {
            self.open_inner(true, cx);
            return;
        }
        if self.process_generation.is_none() {
            self.retry_reopen(cx);
            return;
        }
        self.pending_updates.clear();
        if self.resync() {
            self.status = OpenStatus::Ready;
            self.error = None;
            self.sync_controls(window, cx);
            self.sync_collections(cx);
            self.send_visibility(cx);
            self.flush_collections(cx);
            if self.content_identity.is_some() {
                self.request_snapshot(cx);
            }
        } else {
            self.error = None;
            self.status = OpenStatus::Failed(
                crate::locale::text(
                    "插件视图数据仍无法恢复",
                    "Plugin view data is still unavailable",
                )
                .to_string(),
            );
        }
        cx.notify();
    }

    /// Single-instance retries only restore the state of `view.open`. Repeated requests are prohibited during the waiting period for the actual receipt.
    fn retry_reopen(&mut self, cx: &mut Context<Self>) {
        if self.reopen_in_flight {
            return;
        }
        let Some(attempt) = self.reopen_attempt.checked_add(1) else {
            self.status = OpenStatus::Failed(
                crate::locale::text(
                    "插件视图重试代次已耗尽",
                    "Plugin view retry generation exhausted",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        self.reopen_attempt = attempt;
        self.reopen_in_flight = true;
        self.status = OpenStatus::Recovering;
        self.error = None;
        let identity = self.identity.clone();
        let runtime = self.runtime.clone();
        let executor = self.executor.clone();
        let cancellation = self.cancellation.child_token();
        let deadline = Instant::now() + OPEN_TIMEOUT;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |token| {
                    runtime.retry_reopen(identity, deadline, token)
                })
                .await;
            let _ = this.update_in(cx, |renderer, window, cx| {
                if !renderer.reopen_in_flight || renderer.reopen_attempt != attempt {
                    return;
                }
                renderer.reopen_in_flight = false;
                match result {
                    Ok(process_generation) => {
                        renderer.finish_reopened(process_generation, window, cx)
                    }
                    Err(error) => {
                        renderer.status = OpenStatus::Failed(error.public_message().to_owned());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Whether the issue arises from automatic recovery events or explicit retry requests, the system will first check the cache before proceeding with any further actions.
    fn finish_reopened(
        &mut self,
        process_generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reopen_in_flight = false;
        self.reopened_generation = Some(process_generation);
        if self.pending_reload.is_some() {
            self.finish_development_reload(window, cx);
        } else {
            self.process_generation = Some(process_generation);
            self.opened = true;
            self.reopened_generation = None;
            if self.resync() {
                self.status = OpenStatus::Ready;
                self.error = None;
                self.sync_controls(window, cx);
                self.sync_collections(cx);
                self.send_visibility(cx);
                self.flush_collections(cx);
            } else {
                self.status = OpenStatus::Failed(
                    crate::locale::text(
                        "插件视图数据无法恢复，请重试",
                        "Plugin view data could not be recovered; please retry",
                    )
                    .to_string(),
                );
            }
        }
        cx.notify();
    }

    /// The initial data is cached during the opening process, prior to the actual application being launched. Both versions retain the fields that the user has already started editing.
    fn finish_open(
        &mut self,
        attempt: u64,
        result: AppResult<RuntimeReply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if attempt != self.open_attempt {
            return;
        }
        self.open_in_flight = false;
        if !matches!(self.status, OpenStatus::Opening) {
            // The process state may change before the acknowledgment is sent. Even if the
            // registration is successful, the instance identity still needs to be retained, and the
            // “open” request cannot be sent again. If the process previously reached the failed
            // state only due to “ProcessState::Failed”, replace the vague description with a
            // specific reason for the failure.
            match result {
                Ok(_) => {
                    self.opened = true;
                    self.process_generation = None;
                }
                Err(error) if !self.opened && matches!(self.status, OpenStatus::Failed(_)) => {
                    self.status = OpenStatus::Failed(error.public_message().to_owned());
                }
                Err(_) => {}
            }
            cx.notify();
            return;
        }
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                self.status = OpenStatus::Failed(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        self.process_generation = Some(reply.process_generation);
        self.opened = true;
        // When the adapter reads the snapshot, it synchronously advances the subscription revision cursor. Therefore, older buffer patches are no longer replayed.
        self.pending_updates.clear();
        if !self.resync() {
            self.status = OpenStatus::Failed(
                crate::locale::text(
                    "插件视图数据无法恢复，请重试",
                    "Plugin view data could not be recovered; please retry",
                )
                .to_string(),
            );
        } else {
            self.status = OpenStatus::Ready;
            self.send_visibility(cx);
            self.flush_collections(cx);
            if self.content_identity.is_some() {
                self.request_snapshot(cx);
            }
        }
        self.sync_controls(window, cx);
        self.sync_collections(cx);
        cx.notify();
    }

    /// The full snapshot replaces the remote baseline, while keeping the draft version intact. Errors that cannot be recovered remain visible.
    fn resync(&mut self) -> bool {
        match self.runtime.cached_data(&self.identity) {
            Ok(Some(data))
                if self
                    .projection
                    .state_mut()
                    .replace_remote(data.clone())
                    .is_ok() =>
            {
                self.needs_resync = false;
                true
            }
            _ => false,
        }
    }

    /// Before rebuilding the control, it’s necessary to retain any secrets or invalid inputs that cannot be written into the data model. This helps prevent issues caused by overloaded development processes, which could lead to loss of user input.
    fn finish_development_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prepared) = self.pending_reload.clone() else {
            return;
        };
        if self.secret_write_pending() || !self.field_errors.is_empty() || self.fields.values().any(|field| matches!(field, FieldControl::Input { state, secret: true, .. } if !state.read(cx).value().is_empty())) {
            self.status = OpenStatus::Failed(
                crate::locale::text(
                    "请先处理未保存的秘密或无效输入，再重试加载",
                    "Resolve unsaved secrets or invalid inputs before reloading",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let view = match super::factories::native_view(&prepared, &self.identity.view) {
            Ok(view) => view,
            Err(error) => {
                self.status = OpenStatus::Failed(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        self.projection
            .replace_view(view, Arc::new(prepared.localizations.clone()));
        self.prepared = prepared;
        self.forms.clear();
        self.fields.clear();
        self.code_blocks.clear();
        self.collections.clear();
        self.collection_queries.clear();
        self.split_states.clear();
        self.active_tabs.clear();
        self.subscriptions.clear();
        self.prepare_controls(window, cx);
        self.prepare_collections(window, cx);
        self.pending_reload = None;
        if let Some(generation) = self.reopened_generation.take() {
            self.process_generation = Some(generation);
            self.opened = true;
            if self.resync() {
                self.status = OpenStatus::Ready;
                self.error = None;
                self.sync_controls(window, cx);
                self.sync_collections(cx);
                self.send_visibility(cx);
                self.flush_collections(cx);
            } else {
                self.status = OpenStatus::Failed(
                    crate::locale::text(
                        "插件视图数据无法恢复，请重试",
                        "Plugin view data could not be recovered; please retry",
                    )
                    .to_string(),
                );
            }
        } else {
            self.status = OpenStatus::Recovering;
        }
        cx.notify();
    }

    /// The received events always verify the identity of the complete instance; overflows and channel closures are not interpreted as normal conditions.
    ///
    /// Before starting a new subscription, the previous subscription token will be canceled and
    /// `watch_generation` will be advanced. When exiting, `watch_active = false` will be marked to
    /// ensure that `retry()` can detect disconnection and re-subscribe.
    ///
    /// @author kongweiguang
    fn watch(&mut self, mut subscription: Box<dyn RuntimeSubscription>, cx: &mut Context<Self>) {
        self.watch_cancellation.cancel();
        self.watch_cancellation = self.cancellation.child_token();
        self.watch_generation = self.watch_generation.wrapping_add(1);
        self.watch_active = true;
        let generation = self.watch_generation;
        let cancellation = self.watch_cancellation.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let event = subscription.recv(cancellation.clone()).await;
                match event {
                    Ok(Some(event)) => {
                        let keep_watching = this
                            .update_in(cx, |renderer, window, cx| {
                                if renderer.watch_generation == generation {
                                    renderer.event(event, window, cx);
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if !keep_watching {
                            break;
                        }
                    }
                    Ok(None) if cancellation.is_cancelled() => break,
                    Ok(None) | Err(_) => {
                        let _ = this.update(cx, |renderer, cx| {
                            if renderer.watch_generation == generation {
                                renderer.watch_active = false;
                                renderer.status = OpenStatus::Failed(
                                    crate::locale::text(
                                        "插件视图事件连接已中断",
                                        "Plugin view event connection interrupted",
                                    )
                                    .to_string(),
                                );
                                cx.notify();
                            }
                        });
                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// The pushing of old processes and updates from other instances are completely ignored. User drafts are not lost when the processes are restarted.
    fn event(&mut self, event: RuntimeEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            RuntimeEvent::ViewUpdate {
                identity,
                process_generation,
                patch,
            } if identity == self.identity => {
                if self.process_generation == Some(process_generation) {
                    if self.projection.apply_patch(&patch).is_err() {
                        self.needs_resync = true;
                    }
                    if self.needs_resync && !self.resync() {
                        self.status = OpenStatus::Failed(
                            crate::locale::text(
                                "插件视图更新不完整",
                                "Plugin view update was incomplete",
                            )
                            .to_string(),
                        );
                    } else if matches!(self.status, OpenStatus::Recovering) {
                        self.status = OpenStatus::Ready;
                        self.send_visibility(cx);
                    }
                    self.sync_controls(window, cx);
                    self.sync_collections(cx);
                } else if matches!(self.status, OpenStatus::Opening) {
                    if self.pending_updates.len() < MAX_PENDING_UPDATES {
                        self.pending_updates.push((process_generation, patch));
                    } else {
                        self.pending_updates.clear();
                        self.needs_resync = true;
                    }
                }
            }
            RuntimeEvent::ViewState { identity, state } if identity == self.identity => {
                self.saved_state = Some(state);
                if let Some(identity) = &self.content_identity {
                    window.dispatch_action(
                        Box::new(ContentStateChanged {
                            identity: identity.clone(),
                        }),
                        cx,
                    );
                }
            }
            RuntimeEvent::ProcessState { plugin, state } if plugin == self.identity.plugin => {
                match state {
                    PluginRuntimeState::Crashed { generation }
                        if self.process_generation == Some(generation) =>
                    {
                        self.status = OpenStatus::Recovering;
                        self.process_generation = None;
                        self.retired_generation = Some(generation);
                        self.operation_cancellation.cancel();
                        self.operation_cancellation = CancellationToken::new();
                        self.pending_updates.clear();
                        if let Some(next) = self.reload_sequence.checked_add(1) {
                            self.reload_sequence = next;
                            if self
                                .projection
                                .state_mut()
                                .advance_generation(next)
                                .is_err()
                            {
                                self.status = OpenStatus::Failed(
                                    crate::locale::text(
                                        "插件视图恢复代次失效",
                                        "Plugin view recovery generation invalid",
                                    )
                                    .to_string(),
                                );
                            }
                        } else {
                            self.status = OpenStatus::Failed(
                                crate::locale::text(
                                    "插件视图恢复代次已耗尽",
                                    "Plugin view recovery generation exhausted",
                                )
                                .to_string(),
                            );
                        }
                    }
                    // The readiness of a process does not mean that the corresponding view has been reopened. It is necessary to wait for the instance-level receipts to be processed again.
                    PluginRuntimeState::Ready { .. }
                        if matches!(self.status, OpenStatus::Recovering) => {}
                    PluginRuntimeState::Failed => {
                        if let Some(generation) = self.process_generation.take() {
                            self.retired_generation = Some(generation);
                        }
                        self.reopen_in_flight = false;
                        self.operation_cancellation.cancel();
                        self.operation_cancellation = CancellationToken::new();
                        self.pending_updates.clear();
                        self.status = OpenStatus::Failed(
                            crate::locale::text("插件进程不可用", "Plugin process unavailable")
                                .to_string(),
                        );
                    }
                    _ => {}
                }
            }
            RuntimeEvent::ResourcesReloaded { plugin, prepared }
                if plugin == self.identity.plugin =>
            {
                self.operation_cancellation.cancel();
                self.operation_cancellation = CancellationToken::new();
                self.process_generation = None;
                self.pending_updates.clear();
                self.reopened_generation = None;
                self.pending_reload = Some(prepared);
                self.reload_sequence = self.reload_sequence.saturating_add(1);
                if self
                    .projection
                    .state_mut()
                    .advance_generation(self.reload_sequence)
                    .is_err()
                {
                    self.status = OpenStatus::Failed(
                        crate::locale::text(
                            "插件视图重载代次失效",
                            "Plugin view reload generation invalid",
                        )
                        .to_string(),
                    );
                } else {
                    self.finish_development_reload(window, cx);
                }
            }
            RuntimeEvent::ViewReopened {
                identity,
                process_generation,
            } if identity == self.identity
                && self
                    .retired_generation
                    .is_none_or(|retired| process_generation > retired)
                && self
                    .process_generation
                    .is_none_or(|current| process_generation >= current) =>
            {
                self.finish_reopened(process_generation, window, cx);
            }
            RuntimeEvent::ViewReopenFailed {
                identity,
                process_generation,
                message,
            } if identity == self.identity
                && self.process_generation.is_none()
                && self
                    .retired_generation
                    .is_none_or(|retired| process_generation > retired) =>
            {
                self.reopen_in_flight = false;
                self.status = OpenStatus::Failed(message);
            }
            RuntimeEvent::ResourcesReloadFailed { plugin, message }
                if plugin == self.identity.plugin =>
            {
                self.status = OpenStatus::Failed(message);
            }
            RuntimeEvent::ResyncRequired { .. } => {
                self.pending_updates.clear();
                self.needs_resync = true;
                if self.resync() {
                    self.sync_controls(window, cx);
                    self.sync_collections(cx);
                } else {
                    self.status = OpenStatus::Failed(
                        crate::locale::text(
                            "插件视图事件丢失，无法恢复数据",
                            "Plugin view events were lost and data could not be recovered",
                        )
                        .to_string(),
                    );
                }
            }
            _ => {}
        }
        cx.notify();
    }

    /// Non-blocking sending of visible/ invisible notifications; only reports exceptions when the current generation still matches and the cancel operation is not canceled, without creating false success receipts.
    ///
    /// @author kongweiguang
    fn send_visibility(&mut self, cx: &mut Context<Self>) {
        let generation = self.process_generation;
        let request = RuntimeRequest {
            identity: self.identity.clone(),
            process_generation: generation,
            method: "view.visibility".into(),
            params: json!({"visible":self.visible,"focused":self.focused}),
            deadline: Instant::now() + OPEN_TIMEOUT,
            cancellation: self.cancellation.child_token(),
        };
        let runtime = Arc::clone(&self.runtime);
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(request.cancellation.clone(), move |token| async move {
                    runtime
                        .notify(RuntimeRequest {
                            cancellation: token,
                            ..request
                        })
                        .await
                })
                .await;
            if let Err(error) = result {
                if error.public_code() == kerminal_application::PublicErrorCode::Cancelled {
                    return;
                }
                let _ = this.update(cx, |renderer, cx| {
                    if renderer.process_generation != generation {
                        return;
                    }
                    renderer.error = Some(error.public_message().to_owned());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The action snapshot is bound to the current instance and process generation. After a legitimate retry starts, the old errors will no longer override the current results.
    pub(super) fn action(
        &mut self,
        node: String,
        action: String,
        item_key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.status, OpenStatus::Ready)
            || !self.field_errors.is_empty()
            || self.secret_write_pending()
        {
            return;
        }
        let form_snapshots = match self.visible_form_snapshots() {
            Ok(snapshots) => snapshots,
            Err(error) => {
                self.error = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        let Ok(ticket) = self.projection.state_mut().begin_action(&node) else {
            return;
        };
        self.error = None;
        let generation = self.process_generation;
        let request = RuntimeRequest {
            identity: self.identity.clone(),
            process_generation: generation,
            method: "view.action".into(),
            params: json!({"action":action,"item_key":item_key,"data":self.action_data()}),
            deadline: Instant::now() + ACTION_TIMEOUT,
            cancellation: self.operation_cancellation.child_token(),
        };
        let runtime = Arc::clone(&self.runtime);
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(request.cancellation.clone(), move |token| async move {
                    for (schema, data) in form_snapshots {
                        schema
                            .validate(&data)
                            .map_err(|_| AppError::invalid("插件表单不符合声明的 schema"))?;
                    }
                    runtime
                        .request(RuntimeRequest {
                            cancellation: token,
                            ..request
                        })
                        .await
                })
                .await;
            let _ = this.update_in(cx, |renderer, window, cx| {
                renderer.finish_action(ticket, generation, result, window, cx)
            });
        })
        .detach();
    }

    /// Only the results of actions that match the original generation are applied. If there is a failure, the draft remains intact with an explicit warning, and no automatic retries are performed for side effects.
    fn finish_action(
        &mut self,
        ticket: ActionTicket,
        generation: Option<u64>,
        result: AppResult<RuntimeReply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.process_generation != generation
            || self.projection.state_mut().finish_action(&ticket).is_err()
        {
            return;
        }
        match result {
            Ok(reply) if Some(reply.process_generation) == generation => {
                // The application layer has already submitted and broadcasted the patches in the order specified by the process messages. Therefore, it is not possible to replay older acknowledgment messages again.
                self.sync_controls(window, cx);
                self.sync_collections(cx);
                if self.content_identity.is_some() {
                    self.request_snapshot(cx);
                }
            }
            Ok(_) => {}
            Err(error) => {
                self.error = (!self.action_error_is_inline(&error, window, cx))
                    .then(|| error.public_message().to_owned());
            }
        }
        cx.notify();
    }

    /// When the business confirmation and internal notifications are consistent, only one notification is displayed. Application caching is used to eliminate any discrepancies between interface subscriptions and actual confirmations.
    fn action_error_is_inline(
        &mut self,
        error: &AppError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(path) = inline_action_error_path(&self.projection.view().root) else {
            return false;
        };
        if plugin_business_error(error).is_none() || !self.resync() {
            return false;
        }
        self.sync_controls(window, cx);
        self.sync_collections(cx);
        let inline = self.projection.state().remote_value(&path);
        matches_inline_action_error(inline, error)
    }

    /// Snapshots are cached by asynchronous application services; synchronized workpaces only store results that have been confirmed to be valid.
    ///
    /// Returning `NotFound`/`InvalidInput`/`MethodNotFound` for a declarative plugin or a backend
    /// view without persistent state is a normal, stateless behavior. Canceling or encountering
    /// generation delays does not affect the current error banner.
    ///
    /// @author kongweiguang
    fn request_snapshot(&mut self, cx: &mut Context<Self>) {
        let generation = self.process_generation;
        let request = RuntimeRequest {
            identity: self.identity.clone(),
            process_generation: generation,
            method: "view.snapshot".into(),
            params: json!({}),
            deadline: Instant::now() + OPEN_TIMEOUT,
            cancellation: self.cancellation.child_token(),
        };
        let runtime = Arc::clone(&self.runtime);
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(request.cancellation.clone(), move |token| async move {
                    runtime
                        .request(RuntimeRequest {
                            cancellation: token,
                            ..request
                        })
                        .await
                        .map(|_| ())
                })
                .await;
            if let Err(error) = result {
                if matches!(
                    error.public_code(),
                    kerminal_application::PublicErrorCode::Cancelled
                        | kerminal_application::PublicErrorCode::NotFound
                        | kerminal_application::PublicErrorCode::Invalid
                        | kerminal_application::PublicErrorCode::CapabilityNotSupported
                ) {
                    return;
                }
                let _ = this.update(cx, |renderer, cx| {
                    if renderer.process_generation != generation {
                        return;
                    }
                    renderer.error = Some(error.public_message().to_owned());
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

/// Only those typed `action_error` bindings explicitly declared in the root scrolling area are accepted. This prevents any errors in the display of existing panels due to incorrect bindings being applied.
/// @author kongweiguang
fn inline_action_error_path(root: &NativeNode) -> Option<BindingPath> {
    let kerminal_plugin_protocol::native::NativeNodeKind::Scroll { action_error, .. } = &root.kind
    else {
        return None;
    };
    let binding = action_error.as_deref()?;
    BindingPath::parse(binding.strip_prefix('$')?).ok()
}

/// Only the text in the current business receipt is considered valid. Old inline fields cannot override host errors such as permissions issues or timeouts.
fn matches_inline_action_error(inline: Option<&Value>, error: &AppError) -> bool {
    plugin_business_error(error).is_some_and(|business| {
        !business.message().is_empty() && inline.and_then(Value::as_str) == Some(business.message())
    })
}

impl Drop for NativeRenderer {
    /// When the entity ends, the collaboration subscription and requests are canceled. The explicit closure of the receipt is still handled by the host lifecycle.
    fn drop(&mut self) {
        self.watch_cancellation.cancel();
        self.cancellation.cancel();
        self.operation_cancellation.cancel();
    }
}

impl NativeRenderer {
    /// Unify the semantic error banners for rendering, reuse the theme color palette, borders, and spacing. Provide retry or close actions as needed.
    ///
    /// @author kongweiguang
    fn render_error_banner(
        id: &'static str,
        message: String,
        action: AnyElement,
        theme: crate::theme::ThemeTokens,
    ) -> AnyElement {
        div()
            .id(id)
            .w_full()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .rounded(theme.control_radius)
            .border_1()
            .border_color(theme.error.opacity(0.3))
            .bg(theme.error.opacity(0.08))
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .min_w_0()
                    .flex_1()
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .small()
                            .text_color(theme.error)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(theme.text_sm)
                            .text_color(theme.error)
                            .whitespace_normal()
                            .child(message),
                    ),
            )
            .child(action)
            .into_any_element()
    }
}

impl Render for NativeRenderer {
    /// Local errors, loading indications, and retries are fixed within the view; the original controls continue to retain their drafts and layouts.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = gpui_kit::component::locale().to_string();
        if self.locale != locale {
            self.locale = locale.clone();
            self.projection.set_locale(locale);
            self.refresh_locale(window, cx);
        }
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let root = self.projection.view().root.clone();
        let content = self.render_node(&root, "root".to_owned(), window, cx);
        let mut container = div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .gap(theme.metrics.gap);
        if let OpenStatus::Failed(message) = &self.status {
            let retry = Button::new("external-view-retry")
                .small()
                .label(crate::locale::text("重试", "Retry"))
                .ghost()
                .flex_shrink_0()
                .on_click(cx.listener(|renderer, _, window, cx| renderer.retry(window, cx)))
                .into_any_element();
            container = container.child(Self::render_error_banner(
                "external-view-failed-banner",
                message.clone(),
                retry,
                theme,
            ));
        }
        if let Some(error) = &self.error {
            let dismiss = crate::ui_button::icon_button(
                "external-view-error-dismiss",
                IconName::Close,
                crate::locale::text("关闭错误提示", "Dismiss error"),
            )
            .tooltip(crate::locale::text("关闭", "Dismiss"))
            .on_click(cx.listener(|renderer, _, _, cx| {
                renderer.error = None;
                cx.notify();
            }))
            .into_any_element();
            container = container.child(Self::render_error_banner(
                "external-view-error-banner",
                error.clone(),
                dismiss,
                theme,
            ));
        }
        let mut body = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(content);
        if matches!(self.status, OpenStatus::Opening | OpenStatus::Recovering) {
            let status_label = match self.status {
                OpenStatus::Opening => crate::locale::text("正在启动…", "Starting…"),
                OpenStatus::Recovering => crate::locale::text("正在恢复…", "Recovering…"),
                _ => unreachable!(),
            };
            body = body.child(
                div()
                    .id("external-view-loading")
                    .absolute()
                    .bottom(theme.metrics.gap)
                    .right(theme.metrics.panel_padding)
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap / 2.)
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.floating_surface)
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .text_size(theme.text_sm)
                    .text_color(theme.muted)
                    .child(Spinner::new().small().color(theme.muted))
                    .child(status_label),
            );
        }
        container.child(body)
    }
}

#[cfg(feature = "right-rail-acceptance")]
impl NativeRenderer {
    /// The acceptance process only reads the rendering range of real entities, without using cached
    /// data to simulate the business rows seen by users. At the same time, the sources of external
    /// plugins are fixed: plugin identity, view, list types, and rendering errors all come from
    /// real entities. The sampler does not need to trust the strings passed by the driver to reject
    /// the host’s fixture or proxy path.
    pub fn external_plugin_list_performance_snapshot(&self, node: &str, cx: &App) -> Value {
        let runtime = serde_json::to_value(&self.prepared.package.manifest.runtime)
            .ok()
            .and_then(|value| value["kind"].as_str().map(str::to_owned))
            .unwrap_or_default();
        json!({"instance":self.identity.instance,"generation":self.process_generation,"visible":self.visible,"status":format!("{:?}",self.status),"error":self.error,"plugin":self.identity.plugin.as_str(),"view":self.identity.view,"runtime":runtime,"external":true,"collection":self.collections.get(node).map(|collection|collection.read(cx).external_plugin_acceptance_snapshot())})
    }

    /// Index adjustment is implemented using the virtual scrolling handle of the collection itself. If it fails, the target remains missing, and no alternative collection is created.
    pub fn external_plugin_list_performance_scroll(
        &mut self,
        node: &str,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        let collection = self
            .collections
            .get(node)
            .ok_or_else(|| AppError::not_found("列表集合"))?;
        let scrolled = collection.update(cx, |collection, cx| {
            collection.external_plugin_acceptance_scroll_to(index, cx)
        });
        if !scrolled {
            return Err(AppError::invalid("列表滚动索引无效"));
        }
        Ok(())
    }
}
