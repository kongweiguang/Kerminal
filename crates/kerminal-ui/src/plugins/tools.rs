//! Descriptions of tools used for contribution, as well as ownership of instances within factories and windows.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Instant,
};

use gpui_kit::{
    AnyView, App, EntityId, Hsla, SharedString, Styled as _, Window, assets::IconName,
    component::Icon,
};
use kerminal_application::{
    AppError, AppResult, plugins::PluginRegistry, preferences::ToolRailToolId,
    sessions::UiSessionBinding,
};
use kerminal_domain::identity::{HostId, TabId};

#[path = "builtin_tools.rs"]
mod builtin_tools;

/// The built-in sorting mechanism is only used for the default directory. Users can still customize the display order and partition arrangement.
pub(crate) const BUILTIN_TOOLS: [ToolRailToolId; 8] = [
    ToolRailToolId::AgentLauncher,
    ToolRailToolId::Sftp,
    ToolRailToolId::Snippets,
    ToolRailToolId::Tmux,
    ToolRailToolId::Ports,
    ToolRailToolId::System,
    ToolRailToolId::Logs,
    ToolRailToolId::Containers,
];

/// The tool icon can be either a built-in Lucide component, or an validated SVG file included in the plugin package.
///
/// The toolbar and the customizer share the same render entry point, which helps prevent issues
/// where custom SVG elements lose their foreground color when displayed in buttons, or have
/// inconsistent sizes when placed in regular icon slots. The `Arc` is shared among all components,
/// and only references are copied during each frame rendering.
#[derive(Clone)]
pub enum ToolIcon {
    Builtin(IconName),
    Svg(Arc<[u8]>),
}

impl ToolIcon {
    /// The built-in icons maintain the existing convention; thus, callers do not need to explicitly wrap them in a enumeration.
    ///
    /// @author kongweiguang
    pub fn builtin(icon: IconName) -> Self {
        Self::Builtin(icon)
    }

    /// Generate component icons that do not lock the foreground color. These icons should be colored according to normal, hover, selected, or disabled states, and should be handled by controls like `Button` for proper rendering.
    ///
    /// `Icon` will not be set explicitly. When `text_color` is not set, the container text color
    /// will be inherited. The buttons on the right rail must use this color to avoid the foreground
    /// color covering the hover and disabled states of the buttons.
    ///
    /// @author kongweiguang
    pub fn to_icon(&self) -> Icon {
        match self {
            Self::Builtin(icon) => Icon::new(*icon),
            Self::Svg(bytes) => Icon::default().data(bytes.as_ref()),
        }
    }

    /// Generates component icons based on the foreground color of the current context. These icons are used for static icon slots that aren’t part of buttons.
    ///
    /// `Icon::data` only accepts borrowed bytes and copies them to the shared storage internally.
    /// Therefore, `&[u8]` still needs to be passed here. Independent icon slots do not have button
    /// variants that can take over the text color; therefore, it is necessary to explicitly set the
    /// semantic foreground color.
    ///
    /// @author kongweiguang
    pub fn component(&self, color: Hsla) -> Icon {
        self.to_icon().text_color(color)
    }
}

impl From<IconName> for ToolIcon {
    /// Let the built-in tools continue to use `IconName` to directly construct and display descriptions.
    fn from(icon: IconName) -> Self {
        Self::Builtin(icon)
    }
}

/// The name and icon of the tool remain separate from its stable identity. Changes in language do not affect the configuration references.
#[derive(Clone)]
pub struct ToolPresentation {
    label: SharedString,
    description: SharedString,
    icon: ToolIcon,
}

impl ToolPresentation {
    /// The contributor provides an accessible name and a brief description for the icon. The icon can be either a built-in kit icon or a verified SVG file.
    pub fn new(
        label: impl Into<SharedString>,
        description: impl Into<SharedString>,
        icon: impl Into<ToolIcon>,
    ) -> Self {
        Self {
            label: label.into(),
            description: description.into(),
            icon: icon.into(),
        }
    }

    /// Each caller should receive the same name, to avoid confusion between the right rail and the customizer when using different identities.
    pub fn label(&self) -> SharedString {
        self.label.clone()
    }

    /// Note: This information is only used when users select certain tools; it does not participate in any identity comparisons.
    pub fn description(&self) -> SharedString {
        self.description.clone()
    }

    /// Return a reusable icon description; during rendering, the caller generates the component based on the foreground color of the control.
    pub fn icon(&self) -> ToolIcon {
        self.icon.clone()
    }
}

/// Each contributor must declare the instance to which their contribution belongs, afin to prevent unintended sharing of drafts among different tags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolScope {
    Window,
    Tab,
}

/// The applicability only applies to the active identities that the host has confirmed. It does not allow the factory to guess other tags.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToolContext {
    active_tab: Option<TabId>,
    selected_host: Option<HostId>,
    active_terminal: Option<UiSessionBinding>,
}

impl ToolContext {
    /// The current identity is passed in explicitly. If there are no active tags, the tags will be handled according to the window’s scope, or the tags can be hidden using the corresponding tools.
    pub fn new(active_tab: Option<TabId>, selected_host: Option<HostId>) -> Self {
        Self {
            active_tab,
            selected_host,
            active_terminal: None,
        }
    }

    /// The factory can only read the active tag identity, and cannot modify the workspace through it.
    pub fn active_tab(&self) -> Option<&TabId> {
        self.active_tab.as_ref()
    }

    /// The selected host is only a condition of applicability, and does not indicate that a session has been established.
    pub fn selected_host(&self) -> Option<&HostId> {
        self.selected_host.as_ref()
    }

    /// The terminal binding is explicitly provided after verification by the host, and is independent of the host selected in the directory.
    ///
    /// @author kongweiguang
    pub fn with_active_terminal(mut self, binding: Option<UiSessionBinding>) -> Self {
        self.active_terminal = binding;
        self
    }

    /// Obtain the verified current terminal identity; no other targets should be inferred when there are no active panes.
    ///
    /// @author kongweiguang
    pub fn active_terminal(&self) -> Option<&UiSessionBinding> {
        self.active_terminal.as_ref()
    }
}

/// The reclaim task is driven by the shared executor. The UI thread only keeps track of the instance and the deadline.
pub type ToolCloseFuture = Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'static>>;

/// The factory only captures the ports used by necessary applications. Its UI instances are always created on the thread associated with their respective windows.
pub trait ToolFactory: Send + Sync + 'static {
    /// The identity must correspond to the application contribution statement that has been frozen.
    fn tool_id(&self) -> &str;

    /// Each time a read operation is performed, it is possible to generate names based on the current language setting.
    fn presentation(&self) -> ToolPresentation;

    /// The scope remains stable after registration. Instances cannot be moved between windows and tabs.
    fn scope(&self) -> ToolScope;

    /// Tools can be made available or unavailable depending on the active workspace. If not applicable, user configurations will be retained.
    fn is_applicable(&self, _context: &ToolContext) -> bool {
        true
    }

    /// Creation failed. The caller reported an error. It’s not possible to create a successful instance without any actual content.
    fn create(
        &self,
        context: &ToolContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ToolInstance>>;
}

/// The instance retains the reserved view; when the view moves to another host, the draft cannot be recreated or discarded.
pub trait ToolInstance {
    /// Each frame only borrows the same view handle, and no background tasks can be initiated here.
    fn view(&self) -> AnyView;

    /// The context is usually notified when the host identity changes. If the previous notification
    /// fails, the same value will be re-verified. The submitted tasks still need to be bound to the
    /// original targets.
    ///
    /// @author kongweiguang
    fn context_changed(&mut self, _context: &ToolContext, _cx: &mut App) -> AppResult<()> {
        Ok(())
    }

    /// It can be seen that the activation of the window is calculated by the host. When the state changes, notifications are sent. Even if the value returns to its previous state after a previous failure has not been confirmed, the process will still be rerun.
    fn visibility_changed(
        &mut self,
        _visible: bool,
        _window_active: bool,
        _cx: &mut App,
    ) -> AppResult<()> {
        Ok(())
    }

    /// Only explicit navigation actions will trigger the focus change. Regular repaints should not interfere with user input.
    fn focus(&mut self, _window: &mut Window, _cx: &mut App) -> AppResult<()> {
        Ok(())
    }

    /// The plugin is responsible for reclaiming resources within the same absolute deadline. The host only removes the instance after receiving the confirmation message.
    fn begin_close(&mut self, deadline: Instant, cx: &mut App) -> AppResult<ToolCloseFuture>;
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum InstanceScope {
    Window,
    NoTab,
    Tab(TabId),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct InstanceKey {
    tool: ToolRailToolId,
    scope: InstanceScope,
}

/// Disable the binding of receipts to instances and generations. Receipts that have expired cannot be removed from tools that are still in the retry process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCloseToken {
    key: InstanceKey,
    generation: u64,
    deadline: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolPhase {
    Open,
    Closing,
    CloseFailed,
    Closed,
}

struct HostedTool {
    instance: Box<dyn ToolInstance>,
    context: ToolContext,
    /// Only the visibility of the last successful confirmation is recorded; failures are not written back to avoid disguising unknown host states as hidden.
    visibility: Option<(bool, bool)>,
    /// The context or visibility callback has been initiated but not yet confirmed successfully; the mounted gate must reject such instances.
    context_unconfirmed: bool,
    visibility_unconfirmed: bool,
    phase: ToolPhase,
    closing_generation: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ToolProjection {
    pub(crate) context: ToolContext,
    pub(crate) visible: Vec<ToolRailToolId>,
    pub(crate) window_active: bool,
}

/// Having the same projection values does not mean that the plugin lifecycle has been completed.
/// Tickets are distinguished between “stored” and “attempted to be applied” using generation. This
/// ensures that the delay effect becomes ineffective at generation A→B→A, rather than being
/// re-encountered at the old target due to equal values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProjectionTicket {
    generation: u64,
}

/// Factories can be shared across threads. Instances and their lifecycle states are only preserved in the UI thread of that window.
#[derive(Default)]
pub struct PluginTools {
    factories: BTreeMap<ToolRailToolId, Arc<dyn ToolFactory>>,
    instances: BTreeMap<InstanceKey, HostedTool>,
    next_generation: u64,
    projection: Option<ToolProjection>,
    projection_generation: u64,
    /// The last generation in which the plugin lifecycle was truly initiated; repeated events of the same generation only refresh the built-in activity status.
    attempted_projection_generation: Option<u64>,
    /// Record the sequence of generations that actually initiated the lifecycle for verification during regression testing.
    ///
    /// The production path is never read, but it is reserved as an empty Vec instead of being a
    /// conditional-compiled field: The `#[cfg(test)]` item is not allowed in `src`. The cost of
    /// having an empty collection is much lower than creating a variable observation channel for
    /// testing.
    #[cfg_attr(not(test), allow(dead_code))]
    attempted_projection_generations: Vec<u64>,
    /// It shows the number of times the placeholder falls back into its original position during
    /// rendering. This measurement is only used for testing or native acceptance builds, and the
    /// data is read from those instances. In normal production builds, the visible collection is
    /// not cloned, nor are individual tools checked against this count, and no data is written to
    /// this counter at all.
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    unavailable_fallback_renders: usize,
    builtin_views: BTreeMap<ToolRailToolId, Option<EntityId>>,
}

impl PluginTools {
    /// After explicitly reopening, the same layout can be applied again. The old effect and
    /// sampling tickets are canceled. Regular rendering does not clear this gate, preventing failed
    /// factories from automatically retrying with each frame. The old generation is retained, and
    /// the new generation will naturally get another chance to be explicitly applied.
    pub(crate) fn invalidate_projection(&mut self) {
        self.projection = None;
        self.projection_generation = self.projection_generation.wrapping_add(1).max(1);
    }

    /// During the drawing phase, only the modified read-only projections are recorded. The actual
    /// creation and notification of these projections are left to the effect cycle. The value
    /// represents the projection ID. Duplicate values within the same stage will not be
    /// incremented, but it doesn’t mean that the plugin has already tried to handle those cases.
    ///
    /// @author kongweiguang
    pub(crate) fn stage_projection(&mut self, projection: ToolProjection) -> ProjectionTicket {
        if self.projection.as_ref() != Some(&projection) {
            self.projection = Some(projection);
            self.projection_generation = self.projection_generation.wrapping_add(1).max(1);
        }
        ProjectionTicket {
            generation: self.projection_generation,
        }
    }

    /// The “late-effect” should not cause the tool to be redirected to a window or tab that has
    /// already been switched to. This mechanism also covers cases where “values are restored to
    /// their previous state”. In other words, old A-tickets that were updated from A→B→A will not
    /// be rechecked again.
    ///
    /// @author kongweiguang
    pub(crate) fn projection_is_current(&self, ticket: ProjectionTicket) -> bool {
        self.projection.is_some() && self.projection_generation == ticket.generation
    }

    /// The plugin’s lifecycle only applies to generations that have not yet been attempted; built-in activity updates are not affected by this gate.
    pub(crate) fn projection_lifecycle_needs_attempt(&self, ticket: ProjectionTicket) -> bool {
        self.projection_is_current(ticket)
            && self.attempted_projection_generation != Some(ticket.generation)
    }

    /// Mark before the callback is initiated. During synchronous reentrancy, the same generation
    /// will not be scheduled again for ensure/visibility. Only write this when the ticket is still
    /// in the current projection, to avoid delaying old effects that could contaminate the state of
    /// the new generation.
    pub(crate) fn mark_projection_lifecycle_attempted(&mut self, ticket: ProjectionTicket) {
        if !self.projection_is_current(ticket) {
            return;
        }
        self.attempted_projection_generation = Some(ticket.generation);
        // The testing requires verification of the actual generations that have initiated the
        // lifecycle; production does not read this record. Use `cfg!` to replace conditional
        // compilation attributes in the runtime branch, to avoid leaving test-only statements in
        // `src`.
        if cfg!(test) {
            self.attempted_projection_generations
                .push(ticket.generation);
        }
    }

    /// It can be seen that the tool counts when it falls back to its original position in this
    /// frame; this is only used to prove that there is no recovery surface during window activation
    /// transitions. The conditional compilation statement is replaced with a branch marked as
    /// `cfg!` during runtime. Normal production builds do not retain this count; however,
    /// `right-rail-acceptance` build versions retain it for native first-frame forensics purposes.
    ///
    /// @author kongweiguang
    pub(crate) fn note_unavailable_fallback_render(&mut self) {
        if cfg!(any(test, feature = "right-rail-acceptance")) {
            self.unavailable_fallback_renders = self.unavailable_fallback_renders.saturating_add(1);
        }
    }

    /// First frame regression evidence collection: Resets the count of visible tools that fall back into their original positions.
    ///
    /// @author kongweiguang
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    pub(crate) fn reset_unavailable_fallback_renders(&mut self) {
        self.unavailable_fallback_renders = 0;
    }

    /// First frame regression forensic analysis: Count the number of times the visible tool falls back into its original position.
    ///
    /// @author kongweiguang
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    pub(crate) fn unavailable_fallback_render_count(&self) -> usize {
        self.unavailable_fallback_renders
    }

    /// The background collection of the attached tools requires that the target device be mounted and the window activated. The terminal canvas, on the other hand, is updated independently based on visibility settings.
    ///
    /// @author kongweiguang
    pub(crate) fn projected_tool_active(&self, tool: ToolRailToolId) -> bool {
        self.projection.as_ref().is_some_and(|projection| {
            projection.window_active && projection.visible.contains(&tool)
        })
    }

    /// The focus is only on the tool that is actually mounted in the most recent frame; window activation is independently verified by the caller.
    ///
    /// @author kongweiguang
    pub(crate) fn projected_tool_visible(&self, tool: ToolRailToolId) -> bool {
        self.projection
            .as_ref()
            .is_some_and(|projection| projection.visible.contains(&tool))
    }

    /// The terminal canvas can still be updated when it is blurred. The projection generation is retained, and requests for hiding, swapping, or changes before the projection cannot be rejected.
    ///
    /// @author kongweiguang
    pub(crate) fn visible_projection_generation(&self, tool: ToolRailToolId) -> Option<u64> {
        self.projected_tool_visible(tool)
            .then_some(self.projection_generation)
    }

    /// The factory must use the tools that have been declared. Neither built-in nor extended identities should override the existing factory settings.
    ///
    /// @author kongweiguang
    pub fn register(
        &mut self,
        registry: &PluginRegistry,
        factory: Arc<dyn ToolFactory>,
    ) -> AppResult<()> {
        let id = ToolRailToolId::from_id(factory.tool_id())
            .map_err(|_| AppError::invalid("工具贡献身份无效"))?;
        if registry.tool(id.as_str()).is_none() {
            return Err(AppError::invalid("工具工厂没有对应的插件贡献声明"));
        }
        if self.factories.contains_key(&id) {
            return Err(AppError::conflict("工具工厂身份重复"));
        }
        self.factories.insert(id, factory);
        Ok(())
    }

    /// The built-in factory only accepts the view handle provided by the original owner; replacing the tag does not reconstruct the business entity.
    ///
    /// @author kongweiguang
    pub(crate) fn set_builtin_view(
        &mut self,
        tool: ToolRailToolId,
        scope: ToolScope,
        view: Option<AnyView>,
        context: &ToolContext,
    ) -> AppResult<bool> {
        if !BUILTIN_TOOLS.contains(&tool) {
            return Err(AppError::invalid("不是内置工具身份"));
        }
        if self.factories.contains_key(&tool) && !self.builtin_views.contains_key(&tool) {
            return Err(AppError::conflict("工具工厂身份重复"));
        }
        let key = InstanceKey {
            tool,
            scope: match scope {
                ToolScope::Window => InstanceScope::Window,
                ToolScope::Tab => context
                    .active_tab()
                    .cloned()
                    .map_or(InstanceScope::NoTab, InstanceScope::Tab),
            },
        };
        let view_id = view.as_ref().map(AnyView::entity_id);
        let replaced = self
            .instances
            .get(&key)
            .is_some_and(|entry| Some(entry.instance.view().entity_id()) != view_id);
        if replaced
            && self
                .instances
                .get(&key)
                .is_some_and(|entry| entry.phase != ToolPhase::Open)
        {
            return Err(AppError::conflict("工具实例正在关闭"));
        }
        if self.builtin_views.get(&tool) == Some(&view_id) && !replaced {
            return Ok(false);
        }
        let presentation =
            builtin_presentation(tool).ok_or_else(|| AppError::invalid("内置工具缺少显示声明"))?;
        self.factories.insert(
            tool,
            Arc::new(builtin_tools::BuiltinToolFactory {
                tool,
                scope,
                presentation,
                view: view.as_ref().map(AnyView::downgrade),
            }),
        );
        self.builtin_views.insert(tool, view_id);
        if replaced {
            self.instances.remove(&key);
        }
        Ok(true)
    }

    /// Only those contributions that have actually been implemented will be returned. Any legal identities that haven’t been installed yet will remain set as such.
    pub fn registered_tools(&self) -> Vec<ToolRailToolId> {
        BUILTIN_TOOLS
            .iter()
            .copied()
            .chain(
                self.factories
                    .keys()
                    .filter(|tool| !BUILTIN_TOOLS.contains(tool))
                    .copied(),
            )
            .collect()
    }

    /// Both built-in and additional tools use the same interface to retrieve icons and names. Retired identities will not be displayed in the directory.
    pub fn presentation(&self, tool: ToolRailToolId) -> Option<ToolPresentation> {
        builtin_presentation(tool).or_else(|| {
            self.factories
                .get(&tool)
                .map(|factory| factory.presentation())
        })
    }

    /// The tag scope requires active tags to function properly; the window scope must also meet the business requirements specified by the provider.
    pub fn is_applicable(&self, tool: ToolRailToolId, context: &ToolContext) -> bool {
        if builtin_presentation(tool).is_some() {
            return true;
        }
        self.factories.get(&tool).is_some_and(|factory| {
            (factory.scope() == ToolScope::Window || context.active_tab().is_some())
                && factory.is_applicable(context)
        })
    }

    /// Instances are created when opened for the first time. Repeated openings simply reuse the existing instances.
    pub fn ensure(
        &mut self,
        tool: ToolRailToolId,
        context: &ToolContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<()> {
        let key = self.instance_key(tool, context)?;
        if let Some(entry) = self.instances.get(&key) {
            return if entry.phase == ToolPhase::Open {
                Ok(())
            } else {
                Err(AppError::conflict("工具实例正在关闭"))
            };
        }
        let factory = self
            .factories
            .get(&tool)
            .cloned()
            .ok_or_else(|| AppError::not_found("工具工厂不存在"))?;
        let instance = factory.create(context, window, cx)?;
        self.instances.insert(
            key,
            HostedTool {
                instance,
                context: context.clone(),
                visibility: None,
                context_unconfirmed: false,
                visibility_unconfirmed: false,
                phase: ToolPhase::Open,
                closing_generation: None,
            },
        );
        Ok(())
    }

    /// Only instances with confirmed contexts will be read. If the context callback fails, the view of the old target should not be displayed.
    ///
    /// @author kongweiguang
    pub fn view(&self, tool: ToolRailToolId, context: &ToolContext) -> Option<AnyView> {
        let key = self.instance_key(tool, context).ok()?;
        let entry = self.instances.get(&key)?;
        (entry.phase == ToolPhase::Open && entry.context == *context).then(|| entry.instance.view())
    }

    /// Before mounting, it is necessary to confirm that the notification has been successfully displayed or hidden. If it fails, the instance should be retained for an explicit retry, so as not to expose the old state.
    ///
    /// @author kongweiguang
    pub fn view_for_mount(
        &self,
        tool: ToolRailToolId,
        context: &ToolContext,
        window_active: bool,
    ) -> Option<AnyView> {
        let key = self.instance_key(tool, context).ok()?;
        let entry = self.instances.get(&key)?;
        let view = entry.instance.view();
        (entry.phase == ToolPhase::Open
            && entry.context == *context
            && !entry.context_unconfirmed
            && !entry.visibility_unconfirmed
            && entry.visibility == Some((true, window_active))
            && self
                .builtin_views
                .get(&tool)
                .is_none_or(|current| *current == Some(view.entity_id())))
        .then_some(view)
    }

    /// The instance is only called after any changes in the visible state have occurred. If the attempt fails, the old state is retained so that the attempt can be reattempted later.
    pub fn visibility_changed(
        &mut self,
        tool: ToolRailToolId,
        context: &ToolContext,
        visible: bool,
        window_active: bool,
        cx: &mut App,
    ) -> AppResult<()> {
        let key = self.instance_key(tool, context)?;
        let entry = self
            .instances
            .get_mut(&key)
            .ok_or_else(|| AppError::not_found("工具实例不存在"))?;
        if entry.phase != ToolPhase::Open {
            return Err(AppError::conflict("工具实例正在关闭"));
        }
        let desired = Some((visible, window_active));
        if entry.visibility != desired || entry.visibility_unconfirmed {
            entry.visibility_unconfirmed = true;
            entry
                .instance
                .visibility_changed(visible, window_active, cx)?;
            entry.visibility = desired;
            entry.visibility_unconfirmed = false;
        }
        Ok(())
    }

    /// These are Open tools that have been initiated but not successfully confirmed. They are used for hiding panels, and provide a way to locate and recover from situations where there are no local buttons available.
    pub(crate) fn unconfirmed_tools(&self) -> Vec<ToolRailToolId> {
        self.instances
            .iter()
            .filter(|(_, entry)| {
                entry.phase == ToolPhase::Open
                    && (entry.context_unconfirmed || entry.visibility_unconfirmed)
            })
            .map(|(key, _)| key.tool)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// When the host changes, the instance context and visibility are synchronized. The backend
    /// tags retain their own context. If there is a failure, only the unconfirmed cases are
    /// recorded, and the last successful state is retained. False hidden values are not written
    /// back. The mount gate rejects the old view based on this. New generations or explicit retries
    /// will re-verify the situation. True shutdown does not depend on whether the visibility has
    /// been confirmed.
    ///
    /// @author kongweiguang
    pub fn sync_visibility(
        &mut self,
        context: &ToolContext,
        visible_tools: &[ToolRailToolId],
        window_active: bool,
        cx: &mut App,
    ) -> AppResult<()> {
        let active_keys = visible_tools
            .iter()
            .filter_map(|tool| self.instance_key(*tool, context).ok())
            .collect::<Vec<_>>();
        let mut first_error = None;
        for (key, entry) in &mut self.instances {
            if entry.phase != ToolPhase::Open {
                continue;
            }
            let matches_context = match &key.scope {
                InstanceScope::Window => true,
                InstanceScope::NoTab => context.active_tab().is_none(),
                InstanceScope::Tab(tab) => context.active_tab() == Some(tab),
            };
            let prior_context_unconfirmed = entry.context_unconfirmed;
            let prior_visibility_unconfirmed = entry.visibility_unconfirmed;
            let mut context_ready = true;
            // If the contexts are inconsistent or haven’t been confirmed previously, a retry is required. Only after success will the new context be submitted.
            if matches_context && (entry.context != *context || prior_context_unconfirmed) {
                entry.context_unconfirmed = true;
                match entry.instance.context_changed(context, cx) {
                    Ok(()) => {
                        entry.context = context.clone();
                        entry.context_unconfirmed = false;
                    }
                    Err(error) => {
                        context_ready = false;
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
            let next = (active_keys.contains(key) && context_ready, window_active);
            // Last time, the visibility notification failed and a re-send was necessary. In this
            // case, the target’s visibility was set to “Hidden”. Subsequent notifications will not
            // include the same confirmed “Hidden” value again.
            if entry.visibility != Some(next) || prior_visibility_unconfirmed {
                entry.visibility_unconfirmed = true;
                match entry.instance.visibility_changed(next.0, next.1, cx) {
                    Ok(()) => {
                        entry.visibility = Some(next);
                        entry.visibility_unconfirmed = false;
                    }
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// The tag closing process can wait for each tool to be reclaimed one by one, without including other tags or window-level instances.
    pub fn tools_for_tab(&self, tab_id: &TabId) -> Vec<ToolRailToolId> {
        self.instances
            .keys()
            .filter_map(|key| {
                matches!(&key.scope, InstanceScope::Tab(tab) if tab == tab_id).then_some(key.tool)
            })
            .collect()
    }

    /// It is necessary to distinguish between waiting for a receipt, failure, and closed status when closing and retrying. Unavailable views should not be considered as resources that have been reclaimed.
    ///
    /// @author kongweiguang
    pub fn phase(&self, tool: ToolRailToolId, context: &ToolContext) -> Option<ToolPhase> {
        let key = self.instance_key_unchecked(tool, context).ok()?;
        self.instances.get(&key).map(|entry| entry.phase)
    }

    /// When exiting, all instances are enumerated, including those that are hidden, failed, or already closed but not yet confirmed.
    ///
    /// @author kongweiguang
    pub fn all_instance_contexts(&self) -> Vec<(ToolRailToolId, ToolContext)> {
        self.instances
            .iter()
            .map(|(key, entry)| (key.tool, entry.context.clone()))
            .collect()
    }

    /// Only the focus is transferred to the precise scope. If it cannot be transferred to other tags, then a fallback solution must be used.
    pub fn focus(
        &mut self,
        tool: ToolRailToolId,
        context: &ToolContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<()> {
        let key = self.instance_key(tool, context)?;
        let entry = self
            .instances
            .get_mut(&key)
            .ok_or_else(|| AppError::not_found("工具实例不存在"))?;
        if entry.phase != ToolPhase::Open {
            return Err(AppError::conflict("工具实例正在关闭"));
        }
        entry.instance.focus(window, cx)
    }

    /// If the closure fails, continue holding the instance. Retries will also use a new generation.
    pub fn begin_close(
        &mut self,
        tool: ToolRailToolId,
        context: &ToolContext,
        deadline: Instant,
        cx: &mut App,
    ) -> AppResult<(ToolCloseToken, ToolCloseFuture)> {
        let key = self.instance_key_unchecked(tool, context)?;
        let entry = self
            .instances
            .get_mut(&key)
            .ok_or_else(|| AppError::not_found("工具实例不存在"))?;
        if matches!(entry.phase, ToolPhase::Closing | ToolPhase::Closed) {
            return Err(AppError::conflict("工具实例正在关闭或已关闭"));
        }
        if deadline <= Instant::now() {
            return Err(AppError::Timeout {
                operation: "关闭工具实例",
            });
        }
        let generation = self
            .next_generation
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("工具关闭代次已耗尽"))?;
        let future = match entry.instance.begin_close(deadline, cx) {
            Ok(future) => future,
            Err(error) => {
                entry.phase = ToolPhase::CloseFailed;
                return Err(error);
            }
        };
        self.next_generation = generation;
        entry.phase = ToolPhase::Closing;
        entry.closing_generation = Some(generation);
        Ok((
            ToolCloseToken {
                key,
                generation,
                deadline,
            },
            future,
        ))
    }

    /// Only acknowledgments from the corresponding generation that are completed within the deadline will be accepted. If there are failures, the resources will not be released, regardless of the owner.
    pub fn complete_close(
        &mut self,
        token: ToolCloseToken,
        result: AppResult<()>,
    ) -> AppResult<()> {
        let entry = self
            .instances
            .get_mut(&token.key)
            .ok_or_else(|| AppError::not_found("工具实例不存在"))?;
        if entry.phase != ToolPhase::Closing || entry.closing_generation != Some(token.generation) {
            return Err(AppError::conflict("工具关闭回执已过期"));
        }
        entry.closing_generation = None;
        if result.is_ok() && Instant::now() > token.deadline {
            entry.phase = ToolPhase::CloseFailed;
            return Err(AppError::Timeout {
                operation: "关闭工具实例",
            });
        }
        match result {
            Ok(()) => {
                entry.phase = ToolPhase::Closed;
                Ok(())
            }
            Err(error) => {
                entry.phase = ToolPhase::CloseFailed;
                Err(error)
            }
        }
    }

    /// Submit it separately from the confirmation of closure. The ownership of the instance will not be lost until the external workspace is submitted.
    pub fn finalize_close(&mut self, tool: ToolRailToolId, context: &ToolContext) -> AppResult<()> {
        let key = self.instance_key_unchecked(tool, context)?;
        match self.instances.get(&key).map(|entry| entry.phase) {
            Some(ToolPhase::Closed) => {
                self.instances.remove(&key);
                Ok(())
            }
            Some(_) => Err(AppError::conflict("工具实例尚未完成关闭")),
            None => Err(AppError::not_found("工具实例不存在")),
        }
    }

    /// Create and read data using the same applicable gate, to avoid background tags taking over the current tool.
    fn instance_key(&self, tool: ToolRailToolId, context: &ToolContext) -> AppResult<InstanceKey> {
        if !self.is_applicable(tool, context) {
            return Err(AppError::invalid("工具不适用于当前工作区"));
        }
        self.instance_key_unchecked(tool, context)
    }

    /// Closing these instances eliminates the need to access those instances that are no longer needed. Therefore, there is no need to re-check the current business conditions.
    fn instance_key_unchecked(
        &self,
        tool: ToolRailToolId,
        context: &ToolContext,
    ) -> AppResult<InstanceKey> {
        let factory = self
            .factories
            .get(&tool)
            .ok_or_else(|| AppError::not_found("工具工厂不存在"))?;
        let scope = match factory.scope() {
            ToolScope::Window => InstanceScope::Window,
            ToolScope::Tab => match context.active_tab().cloned() {
                Some(tab) => InstanceScope::Tab(tab),
                None if self.builtin_views.contains_key(&tool) => InstanceScope::NoTab,
                None => return Err(AppError::invalid("标签工具需要活动标签")),
            },
        };
        Ok(InstanceKey { tool, scope })
    }
}

/// The read entry for testing purposes is located at `tests/unit`: Submodules can access private
/// fields of their parent modules. `src` only retains references to submodules that are
/// conditionally compiled, thereby avoiding exposure of production APIs during testing.
#[cfg(test)]
#[path = "../../tests/unit/plugins_tools_test_support.rs"]
mod test_support;

/// It represents the unique directory where built-in tools are located. This directory is shared among layers, tool buttons, and customizers.
pub(crate) fn builtin_presentation(tool: ToolRailToolId) -> Option<ToolPresentation> {
    let (label, description, icon) = match tool {
        ToolRailToolId::AgentLauncher => (
            crate::locale::text("Agent 启动器", "Agent launcher"),
            crate::locale::text(
                "Codex、Claude、自定义 Agent",
                "Codex, Claude, and custom agents",
            ),
            IconName::Bot,
        ),
        ToolRailToolId::Sftp => (
            crate::locale::text("文件", "Files"),
            crate::locale::text(
                "SSH/SFTP 与容器文件浏览",
                "SSH/SFTP and container file browsing",
            ),
            IconName::FolderOpen,
        ),
        ToolRailToolId::Snippets => (
            crate::locale::text("命令片段", "Command snippets"),
            crate::locale::text("可复用脚本索引", "Reusable script index"),
            IconName::FileText,
        ),
        ToolRailToolId::Tmux => (
            crate::locale::text("tmux 会话", "tmux sessions"),
            crate::locale::text(
                "session、window 和 pane 管理",
                "Session, window, and pane management",
            ),
            IconName::PanelsTopLeft,
        ),
        ToolRailToolId::Ports => (
            crate::locale::text("端口转发", "Port forwards"),
            crate::locale::text("SSH 端口转发", "SSH port forwarding"),
            IconName::Network,
        ),
        ToolRailToolId::System => (
            crate::locale::text("服务器信息", "Server information"),
            crate::locale::text(
                "CPU、内存、网络和磁盘状态",
                "CPU, memory, network, and disk status",
            ),
            IconName::Activity,
        ),
        ToolRailToolId::Logs => (
            crate::locale::text("命令历史", "Command history"),
            crate::locale::text("当前终端的最近命令", "Recent commands from this terminal"),
            IconName::RotateCcwClock,
        ),
        ToolRailToolId::Containers => (
            crate::locale::text("容器", "Containers"),
            crate::locale::text(
                "当前 SSH 主机的 Docker、Podman 和 Compose 容器",
                "Docker, Podman, and Compose containers on the current SSH host",
            ),
            IconName::Container,
        ),
        ToolRailToolId::Context | ToolRailToolId::Plugin(_) => return None,
    };
    Some(ToolPresentation::new(label, description, icon))
}
