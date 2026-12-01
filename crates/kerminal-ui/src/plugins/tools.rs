//! 工具贡献的界面描述、工厂与窗口内实例所有权。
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

/// 内置工具顺序只用于缺省目录；用户设置仍拥有显示顺序及分区。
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

/// 工具图标既可以是内置 Lucide，也可以是插件包内已验证的 SVG 字节。
///
/// 工具栏和自定义器共用同一个渲染入口，避免自定义 SVG 在按钮里丢失前景色、
/// 在普通图标槽里尺寸不一致。字节使用共享 `Arc`，每帧绘制只复制引用。
#[derive(Clone)]
pub enum ToolIcon {
    Builtin(IconName),
    Svg(Arc<[u8]>),
}

impl ToolIcon {
    /// 内置图标保持既有构造习惯，调用方无需显式包一层枚举。
    ///
    /// @author kongweiguang
    pub fn builtin(icon: IconName) -> Self {
        Self::Builtin(icon)
    }

    /// 生成不锁定前景色的组件图标，交给 `Button` 等控件按正常/悬停/选中/禁用态着色。
    ///
    /// `Icon` 未显式设置 `text_color` 时会继承容器文本色；右栏按钮必须使用这个
    /// 入口，避免显式前景色盖住按钮的 hover 与 disabled 反馈。
    ///
    /// @author kongweiguang
    pub fn to_icon(&self) -> Icon {
        match self {
            Self::Builtin(icon) => Icon::new(*icon),
            Self::Svg(bytes) => Icon::default().data(bytes.as_ref()),
        }
    }

    /// 按当前上下文的前景色生成组件图标，用于非按钮的静态图标槽位。
    ///
    /// `Icon::data` 只接受借用字节并在内部复制到共享存储，因此这里仍需传
    /// `&[u8]`；独立图标槽没有按钮变体接管文字色，必须显式设置语义前景色。
    ///
    /// @author kongweiguang
    pub fn component(&self, color: Hsla) -> Icon {
        self.to_icon().text_color(color)
    }
}

impl From<IconName> for ToolIcon {
    /// 让内置工具继续用 `IconName` 直接构造展示描述。
    fn from(icon: IconName) -> Self {
        Self::Builtin(icon)
    }
}

/// 工具显示名称和图标与稳定身份分离，语言变化不影响配置引用。
#[derive(Clone)]
pub struct ToolPresentation {
    label: SharedString,
    description: SharedString,
    icon: ToolIcon,
}

impl ToolPresentation {
    /// 由贡献者提供可访问名称与简短说明；图标可以是内置 Kit 图标或已验证 SVG。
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

    /// 每个调用者取得同一名称，避免右栏和自定义器使用不同身份。
    pub fn label(&self) -> SharedString {
        self.label.clone()
    }

    /// 说明只用于用户选择工具，不参与身份比较。
    pub fn description(&self) -> SharedString {
        self.description.clone()
    }

    /// 返回可复用的图标描述；渲染时由调用方按所在控件的前景色生成组件。
    pub fn icon(&self) -> ToolIcon {
        self.icon.clone()
    }
}

/// 每个贡献声明自己的实例归属，防止不同标签意外共享草稿。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolScope {
    Window,
    Tab,
}

/// 适用性只消费宿主已经确认的活动身份，不允许工厂猜测其它标签。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToolContext {
    active_tab: Option<TabId>,
    selected_host: Option<HostId>,
    active_terminal: Option<UiSessionBinding>,
}

impl ToolContext {
    /// 显式传入当前身份；无活动标签时按窗口作用域处理或隐藏标签工具。
    pub fn new(active_tab: Option<TabId>, selected_host: Option<HostId>) -> Self {
        Self {
            active_tab,
            selected_host,
            active_terminal: None,
        }
    }

    /// 工厂只能读取活动标签身份，不能借此修改工作区。
    pub fn active_tab(&self) -> Option<&TabId> {
        self.active_tab.as_ref()
    }

    /// 已选择主机只是适用条件，不代表已建立会话。
    pub fn selected_host(&self) -> Option<&HostId> {
        self.selected_host.as_ref()
    }

    /// 终端绑定由宿主验证后显式提供，与目录选中主机相互独立。
    ///
    /// @author kongweiguang
    pub fn with_active_terminal(mut self, binding: Option<UiSessionBinding>) -> Self {
        self.active_terminal = binding;
        self
    }

    /// 获取已验证的当前终端身份；没有活动 pane 时不得推断其他目标。
    ///
    /// @author kongweiguang
    pub fn active_terminal(&self) -> Option<&UiSessionBinding> {
        self.active_terminal.as_ref()
    }
}

/// 回收任务由共享执行器驱动，UI 线程只保留实例和截止时间。
pub type ToolCloseFuture = Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'static>>;

/// 工厂只捕获必要应用端口；其 UI 实例始终在所属窗口线程创建。
pub trait ToolFactory: Send + Sync + 'static {
    /// 身份必须对应已冻结的 application 贡献声明。
    fn tool_id(&self) -> &str;

    /// 每次读取都允许根据当前语言生成名称。
    fn presentation(&self) -> ToolPresentation;

    /// 作用域在注册后稳定，实例不能在窗口与标签之间迁移。
    fn scope(&self) -> ToolScope;

    /// 工具可按活动工作区决定是否可用；不适用时保留用户配置。
    fn is_applicable(&self, _context: &ToolContext) -> bool {
        true
    }

    /// 创建失败由调用方展示错误，不能生成没有实际内容的成功实例。
    fn create(
        &self,
        context: &ToolContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ToolInstance>>;
}

/// 实例持有保留态视图；视图移动宿主时不能重新创建或丢弃草稿。
pub trait ToolInstance {
    /// 每帧只借用同一视图句柄，不能在此启动后台任务。
    fn view(&self) -> AnyView;

    /// 上下文通常在宿主身份变化时通知；上次通知失败时，同值也会重新确认，
    /// 已提交的任务仍须绑定原有目标。
    ///
    /// @author kongweiguang
    fn context_changed(&mut self, _context: &ToolContext, _cx: &mut App) -> AppResult<()> {
        Ok(())
    }

    /// 可见和窗口激活由宿主计算；状态改变时通知，上次失败未确认时即使值回到旧值也会重发。
    fn visibility_changed(
        &mut self,
        _visible: bool,
        _window_active: bool,
        _cx: &mut App,
    ) -> AppResult<()> {
        Ok(())
    }

    /// 只有显式导航才请求焦点，普通重绘不得抢占用户输入。
    fn focus(&mut self, _window: &mut Window, _cx: &mut App) -> AppResult<()> {
        Ok(())
    }

    /// 插件负责在同一绝对截止时间内回收资源，宿主收到回执后才移除实例。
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

/// 关闭回执绑定实例和代次，过期回执不能移除重试中的工具。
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
    /// 只记录最近一次成功确认的可见性；失败不写回，避免把未知宿主状态伪装成已隐藏。
    visibility: Option<(bool, bool)>,
    /// 上下文或可见性回调已发起但尚未成功确认；挂载门禁必须拒绝这类实例。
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

/// 投影值相同不代表已经执行过插件生命周期；ticket 用 generation 区分“已暂存”和“已尝试应用”，
/// 让迟到 effect 在 A→B→A 后按代次失效，而不是靠值相等重新命中旧目标。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProjectionTicket {
    generation: u64,
}

/// 工厂可跨线程共享；实例与生命周期状态只保留在该窗口的 UI 线程。
#[derive(Default)]
pub struct PluginTools {
    factories: BTreeMap<ToolRailToolId, Arc<dyn ToolFactory>>,
    instances: BTreeMap<InstanceKey, HostedTool>,
    next_generation: u64,
    projection: Option<ToolProjection>,
    projection_generation: u64,
    /// 最近一次真正发起插件生命周期的投影代次；同一代重复事件只刷新内置活动状态。
    attempted_projection_generation: Option<u64>,
    /// 记录真实发起过生命周期的代次序列供回归测试核对。
    ///
    /// 生产路径从不读取，但保留为空 Vec 而不是条件编译字段：`src` 中不允许出现
    /// `#[cfg(test)]` 项，常驻一个空集合的代价远小于为测试另建可变观察通道。
    #[cfg_attr(not(test), allow(dead_code))]
    attempted_projection_generations: Vec<u64>,
    /// 可见工具在 render 时落到恢复占位的次数，仅测试或原生验收构建记录并读取。
    /// 普通生产构建不 clone 可见集合、不逐工具 contains，也不写入该计数。
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    unavailable_fallback_renders: usize,
    builtin_views: BTreeMap<ToolRailToolId, Option<EntityId>>,
}

impl PluginTools {
    /// 显式重新打开后允许相同布局重新应用一次，取消旧 effect 与采样票据。
    /// 普通绘制不清除此门禁，避免失败工厂随每一帧自动重试。
    /// attempted 保留旧代次，新代次会自然重新获得一次显式应用机会。
    pub(crate) fn invalidate_projection(&mut self) {
        self.projection = None;
        self.projection_generation = self.projection_generation.wrapping_add(1).max(1);
    }

    /// 绘制阶段仅记录变化后的只读投影，实际创建和通知留给 effect 周期。
    /// 值为投影身份；相同值重复 stage 不递增，但也不代表插件生命周期已经尝试。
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

    /// 迟到的 effect 不得把工具重定向到已经切换的窗口或标签。
    /// generation 同时覆盖“值回到旧投影”的情况，A→B→A 的旧 A 票据不会重新命中。
    ///
    /// @author kongweiguang
    pub(crate) fn projection_is_current(&self, ticket: ProjectionTicket) -> bool {
        self.projection.is_some() && self.projection_generation == ticket.generation
    }

    /// 插件生命周期只对尚未尝试的投影代次执行；内置活动更新不受此门禁影响。
    pub(crate) fn projection_lifecycle_needs_attempt(&self, ticket: ProjectionTicket) -> bool {
        self.projection_is_current(ticket)
            && self.attempted_projection_generation != Some(ticket.generation)
    }

    /// 在回调发起前标记，回调同步重入时同一代不会再调度一次 ensure/visibility。
    /// 只有 ticket 仍是当前投影时才写，避免迟到的旧 effect 污染新代状态。
    pub(crate) fn mark_projection_lifecycle_attempted(&mut self, ticket: ProjectionTicket) {
        if !self.projection_is_current(ticket) {
            return;
        }
        self.attempted_projection_generation = Some(ticket.generation);
        // 测试需要核对真实发起过生命周期的代次序列；生产不读取该记录。用 `cfg!`
        // 运行期分支代替条件编译属性，避免在 `src` 中留下 test-only 语句。
        if cfg!(test) {
            self.attempted_projection_generations
                .push(ticket.generation);
        }
    }

    /// 可见工具在本帧落到恢复占位时计数；只用于证明窗口激活过渡没有产生恢复面。
    /// 用 `cfg!` 运行期分支代替条件编译语句，普通生产构建不保留计数写入；
    /// `right-rail-acceptance` 构建保留，供原生首帧取证。
    ///
    /// @author kongweiguang
    pub(crate) fn note_unavailable_fallback_render(&mut self) {
        if cfg!(any(test, feature = "right-rail-acceptance")) {
            self.unavailable_fallback_renders = self.unavailable_fallback_renders.saturating_add(1);
        }
    }

    /// 首帧回归取证：重置可见工具落到恢复占位的计数。
    ///
    /// @author kongweiguang
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    pub(crate) fn reset_unavailable_fallback_renders(&mut self) {
        self.unavailable_fallback_renders = 0;
    }

    /// 首帧回归取证：读取可见工具落到恢复占位的次数。
    ///
    /// @author kongweiguang
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    pub(crate) fn unavailable_fallback_render_count(&self) -> usize {
        self.unavailable_fallback_renders
    }

    /// 附属工具的后台采集需要已挂载且窗口激活，终端画布则单独按可见性更新。
    ///
    /// @author kongweiguang
    pub(crate) fn projected_tool_active(&self, tool: ToolRailToolId) -> bool {
        self.projection.as_ref().is_some_and(|projection| {
            projection.window_active && projection.visible.contains(&tool)
        })
    }

    /// 焦点只交给最近一帧实际挂载的工具；窗口激活由调用方独立校验。
    ///
    /// @author kongweiguang
    pub(crate) fn projected_tool_visible(&self, tool: ToolRailToolId) -> bool {
        self.projection
            .as_ref()
            .is_some_and(|projection| projection.visible.contains(&tool))
    }

    /// 终端画布失焦时仍可更新；保留投影代次，拒绝隐藏、换挂或投影变化前的迟到回执。
    ///
    /// @author kongweiguang
    pub(crate) fn visible_projection_generation(&self, tool: ToolRailToolId) -> Option<u64> {
        self.projected_tool_visible(tool)
            .then_some(self.projection_generation)
    }

    /// 工厂必须引用已声明的工具；内置和扩展身份都不得覆盖已有工厂。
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

    /// 内置工厂只接收原所有者提供的视图句柄；替换标签不会重建业务实体。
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

    /// 只返回真正有实现的贡献，尚未安装的合法身份继续留在设置中。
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

    /// 内置和扩展工具通过同一入口读取图标及名称，退役身份不出现在目录。
    pub fn presentation(&self, tool: ToolRailToolId) -> Option<ToolPresentation> {
        builtin_presentation(tool).or_else(|| {
            self.factories
                .get(&tool)
                .map(|factory| factory.presentation())
        })
    }

    /// 标签作用域需要真实活动标签；窗口作用域也必须满足提供者的业务条件。
    pub fn is_applicable(&self, tool: ToolRailToolId, context: &ToolContext) -> bool {
        if builtin_presentation(tool).is_some() {
            return true;
        }
        self.factories.get(&tool).is_some_and(|factory| {
            (factory.scope() == ToolScope::Window || context.active_tab().is_some())
                && factory.is_applicable(context)
        })
    }

    /// 首次显式打开时创建实例；重复打开只复用原实体。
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

    /// 只读取已确认上下文的实例；上下文回调失败时不得显示旧目标的视图。
    ///
    /// @author kongweiguang
    pub fn view(&self, tool: ToolRailToolId, context: &ToolContext) -> Option<AnyView> {
        let key = self.instance_key(tool, context).ok()?;
        let entry = self.instances.get(&key)?;
        (entry.phase == ToolPhase::Open && entry.context == *context).then(|| entry.instance.view())
    }

    /// 挂载前还需确认显隐通知成功，失败时保留实例供显式重试而不暴露旧状态。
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

    /// 只在可见状态变化后调用实例，失败时保留旧状态以便下次重试。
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

    /// 已发起但未成功确认的 Open 工具身份；用于面板隐藏、没有本地按钮时仍给出可定位的恢复提示。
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

    /// 当前宿主变化时同步实例上下文和可见性；后台标签保留自己的上下文。
    /// 失败只记录未确认并保留最后成功状态，不回写伪造的隐藏值，挂载门禁据此拒绝旧视图。
    /// 新代次或显式重试会重新确认；真实关闭不依赖可见性是否已确认。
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
            // 上下文不一致或上次未确认时必须重试；成功才提交新上下文。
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
            // 上次可见性通知失败时必须重发；上下文失败已在当次把目标可见性收敛为隐藏，
            // 后续换代不重复发送同一个已确认的隐藏值。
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

    /// 标签关闭流程可以逐一等待其工具回收，不把其他标签或窗口级实例算进来。
    pub fn tools_for_tab(&self, tab_id: &TabId) -> Vec<ToolRailToolId> {
        self.instances
            .keys()
            .filter_map(|key| {
                matches!(&key.scope, InstanceScope::Tab(tab) if tab == tab_id).then_some(key.tool)
            })
            .collect()
    }

    /// 关闭和重试必须区分等待回执、失败与已关闭，不能把不可用视图当成资源已回收。
    ///
    /// @author kongweiguang
    pub fn phase(&self, tool: ToolRailToolId, context: &ToolContext) -> Option<ToolPhase> {
        let key = self.instance_key_unchecked(tool, context).ok()?;
        self.instances.get(&key).map(|entry| entry.phase)
    }

    /// 退出时枚举所有实例的原作用域，包括隐藏、失败和已关闭但尚未确认的实例。
    ///
    /// @author kongweiguang
    pub fn all_instance_contexts(&self) -> Vec<(ToolRailToolId, ToolContext)> {
        self.instances
            .iter()
            .map(|(key, entry)| (key.tool, entry.context.clone()))
            .collect()
    }

    /// 只向精确作用域交接焦点，找不到时不得回退到其它标签。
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

    /// 关闭失败时继续持有实例，重试也使用新的代次。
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

    /// 只接受对应代次且在截止时间内完成的回执，失败不释放资源 owner。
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

    /// 与关闭确认分开提交，外部工作区未提交前不会丢失实例所有权。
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

    /// 创建与读取遵守相同适用门禁，避免后台标签接管当前工具。
    fn instance_key(&self, tool: ToolRailToolId, context: &ToolContext) -> AppResult<InstanceKey> {
        if !self.is_applicable(tool, context) {
            return Err(AppError::invalid("工具不适用于当前工作区"));
        }
        self.instance_key_unchecked(tool, context)
    }

    /// 关闭仍需访问已不再适用的实例，因此不重复检查当前业务条件。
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

/// 测试专用读取入口放在 `tests/unit`：子模块可以访问父模块私有字段，
/// `src` 只保留条件编译的子模块引用，避免为测试暴露生产 API。
#[cfg(test)]
#[path = "../../tests/unit/plugins_tools_test_support.rs"]
mod test_support;

/// 内置工具的唯一显示目录；呈现层、工具按钮与自定义器共用这些语义。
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
