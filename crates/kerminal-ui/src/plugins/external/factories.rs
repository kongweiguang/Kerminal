//! It serves as a factory for external native tools and tags. Each instance has its own unique identity and operates within its own window.
//!
//! @author kongweiguang

use super::{
    renderer::{NativeRenderer, NativeRendererConfig},
    runtime::AsyncViewRuntime,
};
use crate::{
    PluginUiBridge, PluginUiRegistration,
    plugins::{
        content::{
            ContentCloseFuture, ContentFactory, ContentInstance, ContentInstanceIdentity,
            ContentKind, ContentSavedState, ContentScope,
        },
        tools::{
            ToolCloseFuture, ToolContext, ToolFactory, ToolIcon, ToolInstance, ToolPresentation,
            ToolScope,
        },
    },
};
use gpui_kit::{AnyView, App, Entity, Window, assets::IconName};
use kerminal_application::{
    AppError, AppResult,
    executor::ApplicationTaskExecutor,
    plugin_ports::{PluginViewIdentity, PluginViewSavedState, PreparedPlugin},
};
use kerminal_plugin_protocol::{
    TabContribution, ToolContribution, ToolScope as ProtocolToolScope, native::NativeView,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Instant};

/// The factory only holds access to the shared application ports. Views and drafts are managed by their respective window thread instances.
#[derive(Clone)]
pub struct ExternalViewServices {
    pub runtime: Arc<dyn AsyncViewRuntime>,
    pub executor: ApplicationTaskExecutor,
    pub locale: String,
    pub ui_bridge: Option<Arc<PluginUiBridge>>,
}

impl ExternalViewServices {
    /// The bridge can be injected later; unregistered instances cannot call the host UI that requires a window to belong to.
    pub fn new(
        runtime: Arc<dyn AsyncViewRuntime>,
        executor: ApplicationTaskExecutor,
        locale: impl Into<String>,
    ) -> Self {
        Self {
            runtime,
            executor,
            locale: locale.into(),
            ui_bridge: None,
        }
    }

    /// The window root provides a single bridge, preventing plugin views from accidentally acquiring the target of other windows.
    pub fn with_ui_bridge(mut self, bridge: Arc<PluginUiBridge>) -> Self {
        self.ui_bridge = Some(bridge);
        self
    }
}

/// Reading the JSON file that gets frozen during startup is not allowed. Additionally, no access to the plugin directory should be granted through the GPUI window thread.
pub(crate) fn native_view(prepared: &PreparedPlugin, id: &str) -> AppResult<Arc<NativeView>> {
    let value = prepared
        .native_views
        .get(id)
        .ok_or_else(|| AppError::unsupported("插件贡献不是可用的原生视图"))?;
    let view: NativeView = serde_json::from_value((**value).clone())
        .map_err(|_| AppError::invalid("插件原生视图无效"))?;
    view.validate()
        .map_err(|_| AppError::invalid("插件原生视图无效"))?;
    Ok(Arc::new(view))
}

/// Formal contributions only accept native views that match the specified declarations and lists.
fn validate_view(prepared: &PreparedPlugin, id: &str) -> AppResult<()> {
    match prepared.package.manifest.views.get(id) {
        Some(kerminal_plugin_protocol::ViewDefinition::Native { .. }) => {
            native_view(prepared, id).map(|_| ())
        }
        None => Err(AppError::not_found("插件视图")),
    }
}

/// The view configuration shares the same factory lifecycle as the native renderer.
struct RendererConfig {
    prepared: Arc<PreparedPlugin>,
    identity: PluginViewIdentity,
    scope: Value,
    saved_state: Option<PluginViewSavedState>,
    runtime: Arc<dyn AsyncViewRuntime>,
    executor: ApplicationTaskExecutor,
    locale: String,
    content_identity: Option<ContentInstanceIdentity>,
}

struct ExternalRenderer(Entity<NativeRenderer>);

impl ExternalRenderer {
    /// The allocation is based on the currently confirmed resource snapshot. After the development and reloading, the new instance will not use the expired views.
    fn mount(config: RendererConfig, window: &mut Window, cx: &mut App) -> AppResult<Self> {
        validate_view(&config.prepared, &config.identity.view)?;
        let view = native_view(&config.prepared, &config.identity.view)?;
        NativeRenderer::mount(
            NativeRendererConfig {
                prepared: config.prepared,
                view,
                identity: config.identity,
                scope: config.scope,
                saved_state: config.saved_state,
                initial_data: None,
                runtime: config.runtime,
                executor: config.executor,
                locale: config.locale,
                content_identity: config.content_identity,
                embedded_form: None,
            },
            window,
            cx,
        )
        .map(Self)
    }

    /// The mounted entity retains its original type, and the original native acceptance criteria can still be applied to it.
    fn view(&self) -> AnyView {
        self.0.clone().into()
    }

    /// Each renderer independently maintains its visibility state, and the host does not need to be aware of the underlying details.
    fn visibility_changed(&self, visible: bool, active: bool, cx: &mut App) {
        self.0.update(cx, |renderer, cx| {
            renderer.visibility_changed(visible, active, cx)
        });
    }

    /// Directly return the snapshot of the plugin in a confirmed state, with the window thread not waiting for the process.
    /// @author kongweiguang
    fn cached_state(&self, cx: &App) -> AppResult<Option<PluginViewSavedState>> {
        self.0.read(cx).content_saved_state()
    }

    /// Close the transfer with the same absolute deadline. In case of failure, the instance will be continued to be held by the content host for recovery purposes.
    fn close(&self, deadline: Instant, cx: &mut App) -> super::runtime::RuntimeFuture<()> {
        self.0.read(cx).close(deadline)
    }
}

/// The running instances use random identities; the page range and process generation cannot be reused as instance identities.
fn identity(prepared: &PreparedPlugin, view: &str) -> PluginViewIdentity {
    PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: view.to_owned(),
        instance: uuid::Uuid::new_v4().to_string(),
        generation: 1,
    }
}

/// The registered handle is held by the instance. When it is released, the window request routing associated with that identity is automatically revoked.
fn register(
    services: &ExternalViewServices,
    identity: &PluginViewIdentity,
) -> AppResult<Option<PluginUiRegistration>> {
    services
        .ui_bridge
        .as_ref()
        .map(|bridge| bridge.register_instance(identity.clone()))
        .transpose()
}

/// If the key does not match the current language, it will fall back to English; regular titles are not executed as expressions.
fn title(prepared: &PreparedPlugin, locale: &str, text: &str) -> String {
    let Some(key) = text
        .strip_prefix('%')
        .and_then(|text| text.strip_suffix('%'))
    else {
        return text.to_owned();
    };
    prepared
        .localizations
        .get(locale)
        .and_then(|map| map.get(key))
        .or_else(|| {
            prepared
                .localizations
                .get("en")
                .and_then(|map| map.get(key))
        })
        .cloned()
        .unwrap_or_else(|| text.to_owned())
}

/// The list of tools is frozen together with the actual native views. Resources that are missing before registration can be rejected.
pub struct ExternalToolFactory {
    prepared: Arc<PreparedPlugin>,
    contribution: ToolContribution,
    services: ExternalViewServices,
    id: String,
}

impl ExternalToolFactory {
    /// The contributions must come from the same list. It is important to prevent the introduction of views from other plugins.
    pub fn new(
        prepared: Arc<PreparedPlugin>,
        contribution: ToolContribution,
        services: ExternalViewServices,
    ) -> AppResult<Self> {
        if !prepared
            .package
            .manifest
            .contributes
            .tools
            .contains(&contribution)
        {
            return Err(AppError::invalid("插件工具贡献不属于清单"));
        }
        validate_view(&prepared, &contribution.view)?;
        let id = format!("{}/{}", prepared.id.as_str(), contribution.id);
        Ok(Self {
            prepared,
            contribution,
            services,
            id,
        })
    }
}

impl ToolFactory for ExternalToolFactory {
    /// The rules for defining identities globally and managing registration directories are the same.
    fn tool_id(&self) -> &str {
        &self.id
    }
    /// Every time the title is read, the current language is checked. The language used does not depend on the static text provided during instance creation.
    fn presentation(&self) -> ToolPresentation {
        let locale = gpui_kit::component::locale();
        let label = title(&self.prepared, &locale, &self.contribution.title);
        // For tool icons, a contribution statement should be used first, followed by the fallback
        // plugin list. When neither option is available or cannot be resolved, "external
        // extensions" should be used instead of reusing tmux's PanelsTopLeft. This way, the right
        // rail will not display two completely different entries as the same icon.
        let icon = self
            .contribution
            .icon
            .as_deref()
            .and_then(|name| prepared_tool_icon(&self.prepared, name))
            .or_else(|| {
                self.prepared
                    .package
                    .manifest
                    .icon
                    .as_deref()
                    .and_then(|name| prepared_tool_icon(&self.prepared, name))
            })
            .unwrap_or(ToolIcon::Builtin(IconName::Puzzle));
        ToolPresentation::new(label.clone(), label, icon)
    }
    /// The tag tool does not share instances and drafts with the window tool.
    fn scope(&self) -> ToolScope {
        match self.contribution.scope {
            ProtocolToolScope::Window => ToolScope::Window,
            ProtocolToolScope::Tab => ToolScope::Tab,
        }
    }
    /// The tag scope requires real-life tags; other sessions cannot be used as substitutes.
    fn is_applicable(&self, context: &ToolContext) -> bool {
        self.scope() == ToolScope::Window || context.active_tab().is_some()
    }
    /// The registration window routing occurs before the opening request. The first call to the host by the plugin can be directed to the correct instance.
    fn create(
        &self,
        context: &ToolContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ToolInstance>> {
        if !self.is_applicable(context) {
            return Err(AppError::invalid("标签工具需要活动标签"));
        }
        let prepared = self
            .services
            .runtime
            .prepared_plugin(&self.prepared.id)?
            .unwrap_or_else(|| self.prepared.clone());
        let identity = identity(&prepared, &self.contribution.view);
        let registration = register(&self.services, &identity)?;
        let scope = json!({"kind":"tool","tool":self.contribution.id,"tab":context.active_tab().map(|tab| tab.as_str()),"host":context.selected_host().map(|host| host.as_str())});
        let renderer = ExternalRenderer::mount(
            RendererConfig {
                prepared,
                identity,
                scope,
                saved_state: None,
                runtime: self.services.runtime.clone(),
                executor: self.services.executor.clone(),
                locale: self.services.locale.clone(),
                content_identity: None,
            },
            window,
            cx,
        )?;
        Ok(Box::new(ExternalToolInstance {
            renderer,
            _registration: registration,
        }))
    }
}

/// Only the packet resources or built-in icon files that are frozen during startup are consumed. The plugin string does not trigger any file or network operations.
///
/// The path within the package directly reuses the shared bytes of `PreparedPlugin.resources`,
/// avoiding the need to render external icons and then copy them each time. The built-in names are
/// precisely matched based on a unified directory, while unknown names are returned as `None` for
/// the caller to fallback to `Puzzle`.
fn prepared_tool_icon(prepared: &PreparedPlugin, name: &str) -> Option<ToolIcon> {
    match super::layout::icon_source(&prepared.resources, name)? {
        super::layout::PluginIconSource::Builtin(icon) => Some(ToolIcon::Builtin(icon)),
        super::layout::PluginIconSource::Package(_) => {
            prepared.resources.get(name).cloned().map(ToolIcon::Svg)
        }
    }
}

struct ExternalToolInstance {
    renderer: ExternalRenderer,
    _registration: Option<PluginUiRegistration>,
}
impl ToolInstance for ExternalToolInstance {
    /// For each frame, the reusable entities are utilized. The sidebar switching does not require re-creating the input and pagination caches.
    fn view(&self) -> AnyView {
        self.renderer.view()
    }
    /// The visibility changes provided by the host are only notified to that tool instance.
    fn visibility_changed(&mut self, visible: bool, active: bool, cx: &mut App) -> AppResult<()> {
        self.renderer
            .visibility_changed(visible, active && visible, cx);
        Ok(())
    }
    /// Disable the use of the same absolute deadline provided by the host.
    fn begin_close(&mut self, deadline: Instant, cx: &mut App) -> AppResult<ToolCloseFuture> {
        Ok(self.renderer.close(deadline, cx))
    }
}

/// The tag factory verifies the status of each tag, and then restores each tag to its individual state.
pub struct ExternalContentFactory {
    prepared: Arc<PreparedPlugin>,
    contribution: TabContribution,
    services: ExternalViewServices,
    id: String,
}
impl ExternalContentFactory {
    /// Rejecting any plugin contributions or static views that cannot be parsed. Do not register any semi-finished products in the factory.
    pub fn new(
        prepared: Arc<PreparedPlugin>,
        contribution: TabContribution,
        services: ExternalViewServices,
    ) -> AppResult<Self> {
        if !prepared
            .package
            .manifest
            .contributes
            .tabs
            .contains(&contribution)
        {
            return Err(AppError::invalid("插件标签贡献不属于清单"));
        }
        validate_view(&prepared, &contribution.view)?;
        let id = format!("{}/{}", prepared.id.as_str(), contribution.id);
        Ok(Self {
            prepared,
            contribution,
            services,
            id,
        })
    }

    /// Only accepts the state version declared in the manifest; no longer unpacks the zero version of the native view for restoration to the host.
    /// @author kongweiguang
    fn mount(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        content_identity: Option<ContentInstanceIdentity>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        let ContentScope::Tab(tab) = scope else {
            return Err(AppError::invalid("插件标签需要标签作用域"));
        };
        let prepared = self
            .services
            .runtime
            .prepared_plugin(&self.prepared.id)?
            .unwrap_or_else(|| self.prepared.clone());
        if let Some(state) = state
            && state.version != self.contribution.state_version
        {
            return Err(AppError::unsupported("插件标签状态版本不受支持"));
        }
        let identity = identity(&prepared, &self.contribution.view);
        let registration = register(&self.services, &identity)?;
        let saved_state = state.map(|state| PluginViewSavedState {
            state_version: state.version,
            state: state.value.clone(),
        });
        let renderer = ExternalRenderer::mount(
            RendererConfig {
                prepared,
                identity,
                scope: json!({"kind":"tab","tab":tab.as_str()}),
                saved_state,
                runtime: self.services.runtime.clone(),
                executor: self.services.executor.clone(),
                locale: self.services.locale.clone(),
                content_identity,
            },
            window,
            cx,
        )?;
        Ok(Box::new(ExternalContentInstance {
            renderer,
            _registration: registration,
        }))
    }
}
impl ContentFactory for ExternalContentFactory {
    /// Both saving and restoring operations utilize the stable global contributor identity listed in the list.
    fn content_id(&self) -> &str {
        &self.id
    }
    /// This contribution is only applicable to persistent tags; it does not affect the central page at all.
    fn supports(&self, kind: ContentKind) -> bool {
        kind == ContentKind::Tab
    }
    /// Only plugins whose versions are explicitly listed in the checklist will be accepted. Versions with zero or other incompatible numbers will be rejected.
    /// @author kongweiguang
    fn supports_state_version(&self, version: u32) -> bool {
        version == self.contribution.state_version
    }
    /// It is compatible with direct callers who do not require notification of changes. These callers can still maintain their independent instances.
    fn create(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.mount(scope, state, None, window, cx)
    }
    /// The identity of a generation is used for status change notifications. Old instances cannot be updated with new tags.
    fn create_with_identity(
        &self,
        identity: &ContentInstanceIdentity,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.mount(identity.scope(), state, Some(identity.clone()), window, cx)
    }
}
struct ExternalContentInstance {
    renderer: ExternalRenderer,
    _registration: Option<PluginUiRegistration>,
}
impl ContentInstance for ExternalContentInstance {
    /// Returning the same entity ensures that the draft, focus, and event subscriptions are retained across renders.
    fn view(&self) -> AnyView {
        self.renderer.view()
    }
    /// Only confirmed snapshots are returned; when there is no status, it indicates a failure. Empty JSON cannot be used to represent a persistent state.
    fn snapshot(&self, cx: &App) -> AppResult<ContentSavedState> {
        let state = self
            .renderer
            .cached_state(cx)?
            .ok_or_else(|| AppError::conflict("插件标签尚未提供状态快照"))?;
        Ok(ContentSavedState {
            version: state.state_version,
            value: state.state,
        })
    }
    /// Visibility is determined by the host's navigation and window status, not inferred from the currently focused control.
    fn visibility_changed(&mut self, visible: bool, active: bool, cx: &mut App) -> AppResult<()> {
        self.renderer
            .visibility_changed(visible, visible && active, cx);
        Ok(())
    }
    /// The host retains the instance until the task receipt is closed, to avoid the timeout being considered as the resource has been reclaimed.
    fn begin_close(&mut self, deadline: Instant, cx: &mut App) -> AppResult<ContentCloseFuture> {
        Ok(self.renderer.close(deadline, cx))
    }
}
