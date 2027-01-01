//! The real native list acceptance only adjusts the official scrolling handle; the data is still returned through script-driven service pagination.
//! @author kongweiguang

use super::*;
use crate::plugins::{actions::OpenContentTab, external::renderer::NativeRenderer};
use kerminal_application::{AppError, AppResult};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use crate::plugins::{
    content::{
        ContentCloseFuture, ContentFactory, ContentInstance, ContentKind, ContentSavedState,
        ContentScope,
    },
    external::{
        renderer::NativeRendererConfig,
        runtime::{
            AsyncViewRuntime, RuntimeEventFuture, RuntimeFuture, RuntimeReply, RuntimeRequest,
            RuntimeSubscription,
        },
    },
};
use gpui_kit::{AnyView, App};
use kerminal_application::{
    executor::ApplicationTaskExecutor,
    plugin_ports::{PluginViewIdentity, PluginViewSavedState, PreparedPlugin},
};
use kerminal_domain::plugins::{PluginId as ExternalPluginId, PluginVersion};
use kerminal_plugin_protocol::{
    ManifestPolicy, ValidatedPackage,
    native::{NativeView, parse_native_view},
    parse_manifest,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const HOST_LIST_ID: &str = "acceptance.host-list";
const HOST_LIST_TOTAL: usize = 100_000;
const HOST_LIST_GENERATION: u64 = 1;
/// The content of the official RPC list, the source plugins, and the views all belong to the same
/// fixed identity from the same sampling process. The acceptance snapshots and reports are all
/// verified based on this identity. It is not allowed for the host fixture or other plugin lists to
/// impersonate each other in the same manner.
const LIST_PERFORMANCE_CONTENT_ID: &str = "test.list-performance/records";
const LIST_PERFORMANCE_PLUGIN_ID: &str = "test.list-performance";
const LIST_PERFORMANCE_VIEW: &str = "records";

/// The source binding depends only on tags, scopes, registry providers, and content identities. It
/// does not read any window or render entities. Therefore, the judgment that "the active tag is the
/// external content tag for this round" can be verified in windowless tests.
fn list_source_binding(
    expected_tab: &TabId,
    active_tab: Option<&TabId>,
    active_scope: Option<&ContentScope>,
    provider: Option<&str>,
    content_id: &str,
) -> (bool, bool, Option<&'static str>) {
    let active_binding = active_tab == Some(expected_tab)
        && active_scope == Some(&ContentScope::Tab(expected_tab.clone()));
    let registry_external =
        provider == Some(LIST_PERFORMANCE_PLUGIN_ID) && content_id == LIST_PERFORMANCE_CONTENT_ID;
    let binding_error = if !active_binding {
        Some("活动内容标签不是本轮外部插件列表标签")
    } else if !registry_external {
        Some("内容提供方不是 test.list-performance 外部插件")
    } else {
        None
    };
    (active_binding, registry_external, binding_error)
}

impl RootView {
    /// Use the production content factory and tag routing mechanisms. There is no need to use the acceptance renderer surrogate list.
    pub fn plugin_list_performance_open(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AppResult<TabId> {
        self.open_plugin_tab(
            &OpenContentTab {
                content_id: LIST_PERFORMANCE_CONTENT_ID.into(),
                title: "Native list 100000".into(),
                state_version: 1,
                state: json!({}),
            },
            window,
            cx,
        )
    }

    /// The snapshot must be bound to the external content tags returned when it is opened. The
    /// activity tag, content scope, content provider, and renderer identity must all be consistent
    /// for the list to be exposed. Otherwise, a binding error will be reported to avoid capturing
    /// other tags or host fixtures.
    pub fn plugin_list_performance_snapshot_for_tab(
        &self,
        expected_tab: &TabId,
        cx: &Context<Self>,
    ) -> Value {
        let active_tab = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.clone());
        let descriptor = self
            .services
            .plugins
            .content_type(LIST_PERFORMANCE_CONTENT_ID);
        let provider = descriptor.map(|entry| entry.provider.as_str().to_owned());
        // The content registration table ensures that the content is indeed contributed by a
        // legitimate external plugin. The “external” flag associated with the renderer indicates
        // that the content originates from an external plugin factory. Neither of these elements
        // can be used independently as evidence of the same source.
        let (active_binding, registry_external, binding_error) = list_source_binding(
            expected_tab,
            active_tab.as_ref(),
            self.active_content_scope.as_ref(),
            provider.as_deref(),
            descriptor
                .map(|entry| entry.id.as_str())
                .unwrap_or_default(),
        );
        let list = active_binding
            .then(|| {
                self.content_host
                    .view(&ContentScope::Tab(expected_tab.clone()))
                    .and_then(|view| view.downcast::<NativeRenderer>().ok())
                    .map(|view| {
                        view.read(cx)
                            .external_plugin_list_performance_snapshot(LIST_PERFORMANCE_VIEW, cx)
                    })
            })
            .flatten();
        let list_external = list
            .as_ref()
            .and_then(|entry| entry["external"].as_bool())
            .unwrap_or(false);
        // First, retrieve the ownership string to avoid conflicts between the source field being borrowed and the subsequent transfer of the list into the snapshot’s ownership.
        let list_plugin = list
            .as_ref()
            .and_then(|entry| entry["plugin"].as_str())
            .map(str::to_owned);
        let list_view = list
            .as_ref()
            .and_then(|entry| entry["view"].as_str())
            .map(str::to_owned);
        let list_runtime = list
            .as_ref()
            .and_then(|entry| entry["runtime"].as_str())
            .map(str::to_owned);
        json!({
            "workspaceReady": self.workspace_controller.is_some(),
            "settingsReady": self.settings_snapshot.is_some(),
            "bindingError": binding_error,
            "content": {
                "tabId": expected_tab.as_str(),
                "activeTabId": active_tab.map(|tab| tab.as_str().to_owned()),
                "activeBinding": active_binding,
                "id": LIST_PERFORMANCE_CONTENT_ID,
                "provider": provider,
                "plugin": list_plugin,
                "view": list_view,
                "runtime": list_runtime,
                "externalPlugin": registry_external && list_external,
            },
            "list": list,
        })
    }

    /// Only the content items are bound to the tag. If the tag is removed, the operation will fail immediately. No other list instances can be used instead.
    fn plugin_list_performance_renderer(&self) -> AppResult<Entity<NativeRenderer>> {
        self.active_content_scope
            .as_ref()
            .and_then(|scope| self.content_host.view(scope))
            .and_then(|view| view.downcast::<NativeRenderer>().ok())
            .ok_or_else(|| AppError::not_found("原生列表验收实例"))
    }

    /// Sample and read the actual renderable lines. Retain the explicit unready state when the workspace is not yet ready.
    pub fn plugin_list_performance_snapshot(&self, cx: &Context<Self>) -> Value {
        json!({"workspaceReady": self.workspace_controller.is_some(), "settingsReady":self.settings_snapshot.is_some(), "list":self.plugin_list_performance_renderer().ok().map(|view|view.read(cx).external_plugin_list_performance_snapshot("records",cx))})
    }

    /// The index is only passed to the formal virtual list scroll handle, without directly requesting or writing the desired data.
    pub fn plugin_list_performance_scroll(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        self.plugin_list_performance_renderer()?
            .update(cx, |view, cx| {
                view.external_plugin_list_performance_scroll("records", index, cx)
            })
    }

    /// The host's contribution should be separated from the external plugins. Both groups must use the same frozen directory key.
    pub const HOST_LIST_PERFORMANCE_CONTENT_ID: &'static str = HOST_LIST_ID;

    /// The executor used by the factory is a composite root; telemetry only records actual requests, and does not count the host data source as a plugin.
    pub fn host_list_performance_factory(
        executor: ApplicationTaskExecutor,
    ) -> AppResult<(Arc<dyn ContentFactory>, Arc<Mutex<Value>>)> {
        let manifest = json!({
            "schema": 1, "id": "fixture.host-list", "name": {"en":"Host list fixture"},
            "description": {"en":"In-process acceptance fixture"}, "version":"1.0.0",
            "api":"^1.0", "publisher":"fixture", "runtime":{"kind":"none"},
            "views":{"records":{"kind":"native","file":"views/records.json"}}
        });
        let manifest = parse_manifest(
            &serde_json::to_vec(&manifest).map_err(|_| AppError::invalid("宿主列表清单无效"))?,
            ManifestPolicy::ThirdParty,
        )
        .map_err(|_| AppError::invalid("宿主列表清单无效"))?;
        let view = parse_native_view(
            br#"{"schema":1,"root":{"id":"records","type":"list","key":"id","title":"name","source":"rpc"}}"#,
        )
        .map_err(|_| AppError::invalid("宿主列表视图无效"))?;
        let prepared = Arc::new(PreparedPlugin {
            id: ExternalPluginId::parse("fixture.host-list")
                .map_err(|_| AppError::invalid("宿主列表身份无效"))?,
            version: PluginVersion::parse("1.0.0")
                .map_err(|_| AppError::invalid("宿主列表版本无效"))?,
            directory: PathBuf::new(),
            package: Arc::new(ValidatedPackage {
                manifest,
                files: BTreeMap::new(),
                views: BTreeMap::new(),
                configuration_schemas: BTreeMap::new(),
            }),
            native_views: BTreeMap::new(),
            localizations: BTreeMap::new(),
            resources: BTreeMap::new(),
        });
        let telemetry = Arc::new(Mutex::new(json!({
            "fixtureId":"host-list-100000-v1", "source":"host-in-process",
            "externalPlugin":false, "pluginFactoryOrIpc":false,
            "phase":"new", "instance":null, "instanceEpoch":0, "visibility":null, "fetches":[]
        })));
        let factory = HostListFactory {
            prepared,
            view: Arc::new(view),
            executor,
            telemetry: Arc::clone(&telemetry),
        };
        Ok((Arc::new(factory), telemetry))
    }

    /// Only the actual active host acceptance page can be used as a common load. Do not mistakenly include other plugin lists.
    pub fn host_list_performance_snapshot(&self, cx: &Context<Self>) -> Value {
        if self.active_content_scope.as_ref() != Some(&ContentScope::Page(HOST_LIST_ID.into())) {
            return json!({"workspaceReady": self.workspace_controller.is_some(), "settingsReady": self.settings_snapshot.is_some(), "list": null});
        }
        self.plugin_list_performance_snapshot(cx)
    }

    /// The page has been frozen and declared to be open by the content host. It cannot directly set the "ready" status or impersonate an external plugin tag.
    pub fn host_list_performance_open(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        self.open_plugin_page(HOST_LIST_ID, window, cx)
    }
}

/// The placeholder and the rollback share the same telemetry. If the mount fails or concurrent creation occurs, there should be no “created” status that cannot be retried.
struct HostListCreation {
    telemetry: Arc<Mutex<Value>>,
}

impl HostListCreation {
    /// The state after being reset to a new status or after being shut down normally can serve as a
    /// placeholder. Concurrent creation still must be rejected before mounting. The instance
    /// generation assigned as a placeholder is returned: it increases when the system is restarted.
    /// Therefore, the receipts from the old runtime cannot be matched in the creating/created
    /// window, rather than just comparing their identities.
    fn reserve(&self, instance: &str) -> AppResult<u64> {
        let mut telemetry = self
            .telemetry
            .lock()
            .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
        let phase = telemetry["phase"].clone();
        let reopening = phase == "closed";
        if phase != "new" && !reopening {
            return Err(AppError::conflict("宿主列表实例已创建"));
        }
        // The generations will only increase, not decrease: Even if the mount fails and we roll
        // back to the new state, the next placeholder will not reuse the previous generation. This
        // ensures that any outdated runtime requests will not be mistakenly considered as being
        // from the current instance.
        let epoch = telemetry["instanceEpoch"]
            .as_u64()
            .unwrap_or(0)
            .saturating_add(1);
        // After the host performs a rollback, the same page can be reopened. However, the
        // pagination and visibility settings from the old instance cannot be transferred to the new
        // instance. Similarly, the retry mechanism after a placeholder rollback cannot inherit the
        // evidence from the failed mount operation.
        if reopening || phase == "new" {
            telemetry["fetches"] = json!([]);
            telemetry["visibility"] = Value::Null;
        }
        telemetry["instance"] = json!(instance);
        telemetry["instanceEpoch"] = json!(epoch);
        telemetry["phase"] = json!("creating");
        Ok(epoch)
    }

    /// After the mount is successful, the placeholder is moved to the correct position. The request
    /// may arrive before this point, so any confirmation made at this stage is considered valid.
    /// The generation number must match the placeholder to prevent incorrect confirmation of new
    /// instances after the process is restarted.
    fn confirm(&self, instance: &str, epoch: u64) -> AppResult<()> {
        let mut telemetry = self
            .telemetry
            .lock()
            .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
        if telemetry["instance"] != instance || telemetry["instanceEpoch"].as_u64() != Some(epoch) {
            return Err(AppError::conflict("宿主列表创建状态已变化"));
        }
        match telemetry["phase"].as_str() {
            Some("creating") => telemetry["phase"] = json!("created"),
            Some("open") => {}
            _ => return Err(AppError::conflict("宿主列表创建状态已变化")),
        }
        Ok(())
    }

    /// Only the placeholders that are still held by this instance and generation will be rolled back. If the mount fails, it is necessary to restore them to a new state where retrying is possible.
    fn rollback(&self, instance: &str, epoch: u64) -> AppResult<()> {
        let mut telemetry = self
            .telemetry
            .lock()
            .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
        if telemetry["phase"] == "creating"
            && telemetry["instance"] == instance
            && telemetry["instanceEpoch"].as_u64() == Some(epoch)
        {
            telemetry["phase"] = json!("new");
            telemetry["instance"] = Value::Null;
        }
        Ok(())
    }
}

/// Each acceptance window allows only one factory to be registered; resources and status are still held by the content host instance.
struct HostListFactory {
    prepared: Arc<PreparedPlugin>,
    view: Arc<NativeView>,
    executor: ApplicationTaskExecutor,
    telemetry: Arc<Mutex<Value>>,
}

impl ContentFactory for HostListFactory {
    /// This identity is only indicated in the controlled acceptance directory. It cannot override the contributions made by official plugins.
    fn content_id(&self) -> &str {
        HOST_LIST_ID
    }

    /// Do not enter the acceptance page for the persistent tag to avoid contaminating the data recovered from the isolated workspace.
    fn supports(&self, kind: ContentKind) -> bool {
        kind == ContentKind::Page
    }

    /// Each time an instance is created, it generates a unique identity, and the real renderer along with its asynchronous pagination mechanism are utilized.
    fn create(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        if scope != &ContentScope::Page(HOST_LIST_ID.into()) || state.is_some() {
            return Err(AppError::invalid("宿主列表作用域无效"));
        }
        let identity = PluginViewIdentity {
            plugin: self.prepared.id.clone(),
            view: "records".into(),
            instance: uuid::Uuid::new_v4().to_string(),
            generation: 1,
        };
        let creation = HostListCreation {
            telemetry: Arc::clone(&self.telemetry),
        };
        let epoch = creation.reserve(&identity.instance)?;
        let runtime = Arc::new(HostListRuntime {
            identity: identity.clone(),
            epoch,
            telemetry: Arc::clone(&self.telemetry),
        });
        let renderer = match NativeRenderer::mount(
            NativeRendererConfig {
                prepared: Arc::clone(&self.prepared),
                view: Arc::clone(&self.view),
                identity: identity.clone(),
                scope: json!({"kind":"host-acceptance"}),
                saved_state: None,
                initial_data: None,
                runtime,
                executor: self.executor.clone(),
                locale: "en".into(),
                content_identity: None,
                embedded_form: None,
            },
            window,
            cx,
        ) {
            Ok(renderer) => renderer,
            Err(error) => {
                // If the mount fails, restore the placeholder first. Otherwise, subsequent retries will be misinterpreted as an instance already existing.
                if creation.rollback(&identity.instance, epoch).is_err() {
                    return Err(AppError::conflict("宿主列表创建失败且状态无法恢复"));
                }
                return Err(error);
            }
        };
        creation.confirm(&identity.instance, epoch)?;
        Ok(Box::new(HostListInstance { renderer }))
    }
}

struct HostListInstance {
    renderer: Entity<NativeRenderer>,
}

impl ContentInstance for HostListInstance {
    /// Retain the actual entities to ensure that the paging cache and virtual scrolling handle are consistent across redraws.
    fn view(&self) -> AnyView {
        self.renderer.clone().into()
    }

    /// The plugin status for the page is not persisted, but it still requires that the confirmed host instance is available.
    fn snapshot(&self, cx: &App) -> AppResult<ContentSavedState> {
        let state = self
            .renderer
            .read(cx)
            .cached_state()?
            .ok_or_else(|| AppError::conflict("宿主列表尚未打开"))?;
        Ok(ContentSavedState {
            version: state.state_version,
            value: state.state,
        })
    }

    /// Whether to display or hide content is determined by the content host, rather than guessed by the sampling script.
    fn visibility_changed(&mut self, visible: bool, active: bool, cx: &mut App) -> AppResult<()> {
        self.renderer.update(cx, |renderer, cx| {
            renderer.visibility_changed(visible, visible && active, cx)
        });
        Ok(())
    }

    /// Wait for the real closure receipt from the renderer. If it fails, the content host will continue to hold the instance.
    fn begin_close(&mut self, deadline: Instant, cx: &mut App) -> AppResult<ContentCloseFuture> {
        Ok(self.renderer.read(cx).close(deadline))
    }
}

/// This adapter only implements host memory paging; it never creates script processes or registers external plugins.
struct HostListRuntime {
    identity: PluginViewIdentity,
    /// The generation of the shared instance assigned during creation; it works together with the identity to provide protection against old versions of the reply message.
    epoch: u64,
    telemetry: Arc<Mutex<Value>>,
}

impl HostListRuntime {
    /// The shared telemetry data may have been taken over by new instances that have been
    /// re-enabled. When only the current instance’s identity is compared, the operations related to
    /// opening/closing of the old runtime will be processed during the creating/created/open phase
    /// of the new instance. Therefore, every entry must consider both the current instance identity
    /// and its generation number. Any discrepancy between these two values indicates that the
    /// instance is no longer valid.
    fn owns_state(identity: &PluginViewIdentity, epoch: u64, state: &Value) -> bool {
        state["instance"].as_str() == Some(identity.instance.as_str())
            && state["instanceEpoch"].as_u64() == Some(epoch)
    }

    /// Synchronous entries reuse the same criteria for determination; asynchronous entries capture the identity and generation, then invoke `owns_state`.
    fn owns(&self, state: &Value) -> bool {
        Self::owns_state(&self.identity, self.epoch, state)
    }
}

struct HostListSubscription;
impl RuntimeSubscription for HostListSubscription {
    /// The data source does not push data actively; subscriptions are retained until the renderer collaboration is canceled, and disconnection cannot be falsely reported immediately.
    fn recv(&mut self, cancellation: CancellationToken) -> RuntimeEventFuture<'_> {
        Box::pin(async move {
            cancellation.cancelled().await;
            Ok(None)
        })
    }
}

impl AsyncViewRuntime for HostListRuntime {
    /// Open, paginate, and close with strict verification of identity, generation, duration, and status; only generate rows for requests that meet the criteria.
    fn request(&self, request: RuntimeRequest) -> RuntimeFuture<RuntimeReply> {
        let identity = self.identity.clone();
        let epoch = self.epoch;
        let telemetry = Arc::clone(&self.telemetry);
        Box::pin(async move {
            if request.identity != identity {
                return Err(AppError::not_found("宿主列表实例"));
            }
            if request.cancellation.is_cancelled() {
                return Err(AppError::cancelled("宿主列表请求"));
            }
            if Instant::now() >= request.deadline {
                return Err(AppError::timeout("宿主列表请求"));
            }
            let mut state = telemetry
                .lock()
                .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
            // The newly created instances will continue to use the same telemetry mechanism. Even
            // if the identity fields of the old runtime are valid, they still cannot access the
            // current state of the instances. Otherwise, the old instances could potentially
            // corrupt the new instances during the “creating/created” phase.
            if !HostListRuntime::owns_state(&identity, epoch, &state) {
                return Err(AppError::not_found("宿主列表实例"));
            }
            let value = match request.method.as_str() {
                "view.open"
                    if request.process_generation.is_none()
                        && (state["phase"] == "creating" || state["phase"] == "created") =>
                {
                    state["phase"] = json!("open");
                    json!({"data":{}})
                }
                "view.fetch"
                    if request.process_generation == Some(HOST_LIST_GENERATION)
                        && state["phase"] == "open" =>
                {
                    let range = request.params["range"]
                        .as_array()
                        .filter(|range| range.len() == 2)
                        .ok_or_else(|| AppError::invalid("宿主列表分页范围无效"))?;
                    let start = range[0]
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .ok_or_else(|| AppError::invalid("宿主列表分页范围无效"))?;
                    let end = range[1]
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .ok_or_else(|| AppError::invalid("宿主列表分页范围无效"))?;
                    if request.params["node"] != "records"
                        || !request.params["parent_key"].is_null()
                        || !request.params["sort"].is_null()
                        || end <= start
                        || end - start > 500
                    {
                        return Err(AppError::invalid("宿主列表分页请求无效"));
                    }
                    let rows: Vec<Value> = (start..end.min(HOST_LIST_TOTAL)).map(|index| json!({"id":format!("record-{index}"),"name":format!("Record {index}")})).collect();
                    if request.cancellation.is_cancelled() {
                        return Err(AppError::cancelled("宿主列表分页"));
                    }
                    if Instant::now() >= request.deadline {
                        return Err(AppError::timeout("宿主列表分页"));
                    }
                    let fetches = state["fetches"]
                        .as_array_mut()
                        .ok_or_else(|| AppError::conflict("宿主列表遥测无效"))?;
                    if fetches.len() >= 50_000 {
                        return Err(AppError::conflict("宿主列表分页遥测超限"));
                    }
                    fetches.push(json!({"start":start,"end":end,"returned":rows.len()}));
                    json!({"total":HOST_LIST_TOTAL,"rows":rows})
                }
                "view.close"
                    if request.process_generation == Some(HOST_LIST_GENERATION)
                        && state["phase"] == "open" =>
                {
                    state["phase"] = json!("closed");
                    json!({"state_version":1,"state":{}})
                }
                _ => return Err(AppError::conflict("宿主列表请求或实例状态无效")),
            };
            Ok(RuntimeReply {
                process_generation: HOST_LIST_GENERATION,
                value,
            })
        })
    }

    /// Only notifications related to currently active instances are accepted, to avoid issues caused by outdated information affecting new instances.
    fn notify(&self, request: RuntimeRequest) -> RuntimeFuture<()> {
        let identity = self.identity.clone();
        let epoch = self.epoch;
        let telemetry = Arc::clone(&self.telemetry);
        Box::pin(async move {
            if request.identity != identity
                || request.method != "view.visibility"
                || request.process_generation != Some(HOST_LIST_GENERATION)
            {
                return Err(AppError::invalid("宿主列表通知无效"));
            }
            if request.cancellation.is_cancelled() {
                return Err(AppError::cancelled("宿主列表通知"));
            }
            if Instant::now() >= request.deadline {
                return Err(AppError::timeout("宿主列表通知"));
            }
            let mut state = telemetry
                .lock()
                .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
            // Notifications related to the late arrival of old instances cannot be written to the new instance. Generation verification should occur before stage checks.
            if !HostListRuntime::owns_state(&identity, epoch, &state) {
                return Err(AppError::not_found("宿主列表实例"));
            }
            if state["phase"] != "open" {
                return Err(AppError::conflict("宿主列表未打开"));
            }
            state["visibility"] = request.params;
            Ok(())
        })
    }

    /// Subscriptions must involve verified identities and valid generations. No fake plugin events will be generated.
    fn subscribe(&self, identity: &PluginViewIdentity) -> AppResult<Box<dyn RuntimeSubscription>> {
        if identity != &self.identity {
            return Err(AppError::not_found("宿主列表实例"));
        }
        let state = self
            .telemetry
            .lock()
            .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
        if !self.owns(&state) || state["phase"] == "closed" || state["phase"] == "new" {
            return Err(AppError::not_found("宿主列表实例"));
        }
        Ok(Box::new(HostListSubscription))
    }

    /// The snapshot is only valid during the current instance’s operation.
    fn cached_state(
        &self,
        identity: &PluginViewIdentity,
    ) -> AppResult<Option<PluginViewSavedState>> {
        if identity != &self.identity {
            return Err(AppError::not_found("宿主列表实例"));
        }
        let state = self
            .telemetry
            .lock()
            .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
        if !self.owns(&state) {
            return Err(AppError::not_found("宿主列表实例"));
        }
        Ok((state["phase"] == "open").then(|| PluginViewSavedState {
            state_version: 1,
            state: json!({}),
        }))
    }

    /// An empty object is a data snapshot of the real host view, and the pagination rows are generated by separate requests.
    fn cached_data(&self, identity: &PluginViewIdentity) -> AppResult<Option<Value>> {
        if identity != &self.identity {
            return Err(AppError::not_found("宿主列表实例"));
        }
        let state = self
            .telemetry
            .lock()
            .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?;
        if !self.owns(&state) {
            return Err(AppError::not_found("宿主列表实例"));
        }
        Ok((state["phase"] == "open").then(|| json!({})))
    }

    /// The list does not support secret writes, and unexpected calls cannot be masked by placeholder operations.
    fn store_secret(
        &self,
        _: PluginViewIdentity,
        _: String,
        _: Zeroizing<String>,
        _: Instant,
        _: CancellationToken,
    ) -> RuntimeFuture<String> {
        Box::pin(async { Err(AppError::unsupported("宿主列表不支持秘密")) })
    }
}

#[cfg(test)]
#[path = "../../unit/plugin_list_performance_acceptance.rs"]
mod tests;
