//! 跟随终端宿主的容器列表、Compose 项目、容器详情与只读容器信息面板。
//!
//! @author kongweiguang

mod detail;
mod info;
mod list;
mod project;

use gpui_kit::{
    AnyElement, ClickEvent, Context, ElementId, IntoElement, Pixels, SharedString, Window,
    assets::IconName,
    base::Selectable as _,
    component::{
        Disableable,
        button::{Button, ButtonVariants},
        menu::{DropdownMenu as _, PopupMenuItem},
    },
    div,
    prelude::*,
    px,
};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ComposeAction, ComposeProjectTarget, ContainerAction, ContainerRuntime, ContainerStatus,
        ContainerSummary, ContainerTarget,
    },
};

use crate::{theme::ThemeTokens, ui_button::icon_button};

use super::super::{
    ContainerPanelContext, ContainerPanelUnavailableReason, ContainerReadKind, OperationsEvent,
    OperationsView, container_panel::ContainerPanelActionTicket, state::ContainerMutationRequest,
};

#[cfg(test)]
#[allow(unused_imports, reason = "供单元测试模块访问纯投影与格式化辅助函数")]
use detail::{ContainerStatsDisplay, container_stats_display, format_container_stats_raw};
#[cfg(test)]
#[allow(unused_imports, reason = "供单元测试模块访问列表投影与摘要辅助函数")]
use list::{
    compose_project_element_key, container_row_titles, container_summary, filter_compose_projects,
};
#[cfg(test)]
#[allow(unused_imports, reason = "供单元测试模块访问 Compose 元数据投影函数")]
use project::{ComposeProjectDisplayMetadata, compose_project_display_metadata};

/// 容器与 Compose 操作菜单的统一固定宽度。
pub(super) const CONTAINER_MENU_WIDTH: Pixels = px(176.);

/// 下拉/更多菜单与触发按钮之间的光学垂直偏移。
pub(super) const CONTAINER_MENU_OFFSET: Pixels = px(6.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContainerRowActivation {
    Inspect,
    Enter,
}

/// 列表首击和空格进入详情；仅运行中容器的 Enter 沿用直接进入终端的快捷入口。
/// 鼠标双击不另设终端入口：首击切页后第二击会落到新页面，无法稳定命中同一行。
///
/// @author kongweiguang
pub(super) fn container_row_activation(
    project_detail: bool,
    event: &ClickEvent,
    status: ContainerStatus,
) -> ContainerRowActivation {
    if project_detail {
        return ContainerRowActivation::Inspect;
    }
    if matches!(event, ClickEvent::Keyboard(click) if click.button == gpui_kit::KeyboardButton::Enter)
        && status == ContainerStatus::Running
    {
        return ContainerRowActivation::Enter;
    }
    ContainerRowActivation::Inspect
}

impl OperationsView {
    /// includeStopped 是立即生效的列表查询条件；只在值变化后重读，避免重复开请求。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_host_container_include_stopped(
        &mut self,
        include_stopped: bool,
        cx: &mut Context<Self>,
    ) {
        if self.container_host.set_include_stopped(include_stopped) {
            self.load_containers(cx);
        }
    }

    /// 一键清空容器列表搜索词并恢复包含已停止容器，让用户从无匹配空态直接回到完整列表。
    ///
    /// @author kongweiguang
    pub(super) fn clear_container_list_filters(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        if !self.container_search.is_empty() {
            self.container_search.clear();
            changed = true;
        }
        if let Some(inputs) = self.inputs.as_ref() {
            inputs.container_search.update(cx, |input, cx| {
                if !input.value().is_empty() {
                    input.set_value(String::new(), window, cx);
                }
            });
        }
        if !self.container_host.include_stopped() {
            self.set_host_container_include_stopped(true, cx);
            return;
        }
        if changed {
            cx.notify();
        }
    }

    /// 解析容器默认打开目录：优先使用当前目标 inspect 返回的工作目录，缺失时回退根目录。
    ///
    /// @author kongweiguang
    pub(super) fn container_default_files_path(&self, target: &ContainerTarget) -> String {
        self.container_inspect
            .data()
            .filter(|details| &details.target == target)
            .and_then(|details| details.working_dir.as_deref())
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .unwrap_or("/")
            .to_owned()
    }

    /// Pin 转换只由 Root 修改 workspace，当前 ticket 将菜单动作固定到原容器和会话上下文。
    ///
    /// @author kongweiguang
    pub(super) fn request_container_pin(
        &mut self,
        container: ContainerSummary,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        let target = container.target.clone();
        if ticket.target.as_ref() != Some(&target)
            || !self.container_action_ticket_is_current(ticket, Some(&target))
        {
            return;
        }
        match self.container_panel_context.as_ref() {
            Some(
                ContainerPanelContext::Host { .. } | ContainerPanelContext::WorkspaceHost { .. },
            ) => {}
            None if !self.section_selection.is_fixed() => {}
            _ => return,
        }

        self.container_host.select_container_row(target.clone());
        cx.emit(OperationsEvent::ContainerPinRequested {
            context: ticket.context.clone(),
            target,
            container: Box::new(container),
        });
        cx.notify();
    }

    /// Inspector 入口把显式 tab、完整目标与来源项目一起固定，再发起受 Root gate 保护的读取。
    /// 项目容器页签进入时保留来源，返回按钮才能回到项目而不是跳到列表。
    ///
    /// @author kongweiguang
    pub(super) fn open_host_container_inspector(
        &mut self,
        target: ContainerTarget,
        tab: Option<HostContainerTab>,
        project_origin: Option<ComposeProjectTarget>,
        cx: &mut Context<Self>,
    ) {
        let ticket = self.container_action_ticket(Some(target.clone()));
        self.leave_container_page_scroll();
        match project_origin {
            Some(project) => {
                self.container_host
                    .select_container_in_project(target.clone(), project, tab);
            }
            None => {
                self.container_host
                    .select_container_for_inspection(target.clone(), tab);
            }
        }
        let kind = match self.container_host.container_tab() {
            HostContainerTab::Details => ContainerReadKind::Inspect,
            HostContainerTab::Stats => ContainerReadKind::Stats,
        };
        self.request_container_read(target, kind, &ticket, cx);
        cx.notify();
    }
}

/// 主机容器列表的分组方式与 main 版工具栏选项保持同一语义。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ContainerHostGroupMode {
    #[default]
    Compose,
    Status,
    Flat,
}

/// Compose 页面只保存导航位置；YAML 预览通过共享文件服务读取，编辑入口另开中央工作区。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ComposeProjectTab {
    #[default]
    Overview,
    Containers,
    Yaml,
}

/// 容器详情 tab 仅切换已支持的 inspect 与 stats 请求。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum HostContainerTab {
    #[default]
    Details,
    Stats,
}

/// 宿主页的目标与当前 tab 同生共死，不能出现无目标的详情页或跨容器残留 tab。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ContainerHostPage {
    #[default]
    List,
    ComposeProject {
        target: ComposeProjectTarget,
    },
    Container {
        target: ContainerTarget,
    },
}

/// 导航以宿主和 runtime 为作用域；同宿主不同 pane 保留页面，请求身份另由 action ticket 校验。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContainerHostScope {
    host_id: Option<HostId>,
    runtime: ContainerRuntime,
}

/// 容器宿主页的纯展示状态；请求、结果与权限门禁继续由 OperationsView/Root 所有。
#[derive(Clone, Debug)]
pub(in crate::features::operations) struct ContainerHostPresentation {
    scope: Option<ContainerHostScope>,
    include_stopped: bool,
    group_mode: ContainerHostGroupMode,
    page: ContainerHostPage,
    project_tab: ComposeProjectTab,
    container_tab: HostContainerTab,
    /// 容器详情从 Compose 项目容器页签进入时保留来源，返回按钮回到该项目的容器页签。
    container_origin: Option<ComposeProjectTarget>,
    selected_project: Option<ComposeProjectTarget>,
    selected_container: Option<ContainerTarget>,
    expanded_projects: Vec<ComposeProjectTarget>,
    /// 监控面板原始 JSON 默认折叠，切换目标或容器时自动收起。
    stats_raw_expanded: bool,
}

impl Default for ContainerHostPresentation {
    /// 初始展示与主版一致：Compose 分组、纳入停止容器，且停留在宿主列表。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            scope: None,
            include_stopped: true,
            group_mode: ContainerHostGroupMode::Compose,
            page: ContainerHostPage::List,
            project_tab: ComposeProjectTab::Overview,
            container_tab: HostContainerTab::Details,
            container_origin: None,
            selected_project: None,
            selected_container: None,
            expanded_projects: Vec::new(),
            stats_raw_expanded: false,
        }
    }
}

impl ContainerHostPresentation {
    /// 仅在实际宿主/runtime 变化时清理导航；main 会保留搜索、分组和停止容器筛选。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn reset_for_target(
        &mut self,
        host_id: Option<&HostId>,
        runtime: ContainerRuntime,
    ) -> bool {
        let next_scope = Some(ContainerHostScope {
            host_id: host_id.cloned(),
            runtime,
        });
        if self.scope == next_scope {
            return false;
        }
        self.page = ContainerHostPage::List;
        self.expanded_projects.clear();
        self.project_tab = ComposeProjectTab::Overview;
        self.container_tab = HostContainerTab::Details;
        self.container_origin = None;
        self.selected_project = None;
        self.selected_container = None;
        self.stats_raw_expanded = false;
        self.scope = next_scope;
        true
    }

    /// 返回主机列表当前显示的停止容器开关值，供 typed list query 使用。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn include_stopped(&self) -> bool {
        self.include_stopped
    }

    /// 更新停止容器筛选并指示调用方是否应重读列表。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_include_stopped(
        &mut self,
        include_stopped: bool,
    ) -> bool {
        let changed = self.include_stopped != include_stopped;
        self.include_stopped = include_stopped;
        changed
    }

    /// 返回分组方式，保证下拉状态与列表投影共享同一来源。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn group_mode(&self) -> ContainerHostGroupMode {
        self.group_mode
    }

    /// 更新分组方式并指示调用方是否需要重建列表投影。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_group_mode(
        &mut self,
        group_mode: ContainerHostGroupMode,
    ) -> bool {
        let changed = self.group_mode != group_mode;
        self.group_mode = group_mode;
        changed
    }

    /// 暴露当前页面的不可变快照，渲染分支不复制或猜测详情目标。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn page(&self) -> &ContainerHostPage {
        &self.page
    }

    /// 返回 Compose 项目是否展开，按完整执行 target 匹配而非展示名称。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn is_project_expanded(
        &self,
        target: &ComposeProjectTarget,
    ) -> bool {
        self.expanded_projects
            .iter()
            .any(|expanded| expanded == target)
    }

    /// 选中项目按完整 target 保留，返回列表时仍能表现原选择。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn is_project_selected(
        &self,
        target: &ComposeProjectTarget,
    ) -> bool {
        self.selected_project.as_ref() == Some(target)
    }

    /// 选中容器按完整 target 保留，列表重排后仍能标出同一对象。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn is_container_selected(
        &self,
        target: &ContainerTarget,
    ) -> bool {
        self.selected_container.as_ref() == Some(target)
    }

    /// 切换 Compose 项目折叠状态，完整 target 防止同名项目相互影响。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn toggle_project_expanded(
        &mut self,
        target: ComposeProjectTarget,
    ) {
        if let Some(index) = self
            .expanded_projects
            .iter()
            .position(|expanded| expanded == &target)
        {
            self.expanded_projects.remove(index);
        } else {
            self.expanded_projects.push(target);
        }
    }

    /// 返回宿主列表时清空容器来源；列表自身的筛选和展开状态保留。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn navigate_to_list(&mut self) {
        self.page = ContainerHostPage::List;
        self.container_origin = None;
        self.stats_raw_expanded = false;
    }

    /// 打开项目详情时回到 Overview，与主版每次从列表选择项目的行为一致。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn select_project(&mut self, target: ComposeProjectTarget) {
        self.selected_project = Some(target.clone());
        self.selected_container = None;
        self.container_origin = None;
        self.project_tab = ComposeProjectTab::Overview;
        self.stats_raw_expanded = false;
        self.page = ContainerHostPage::ComposeProject { target };
    }

    /// 行菜单操作只更新选择，保留当前列表或项目页面；项目页内不丢项目选择。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn select_container_row(
        &mut self,
        target: ContainerTarget,
    ) {
        let on_project_page = matches!(self.page, ContainerHostPage::ComposeProject { .. });
        self.selected_container = Some(target);
        if !on_project_page {
            self.selected_project = None;
        }
    }

    /// 普通列表导航沿用当前 tab；Compose 子页和显式入口可传入 tab 覆盖默认状态。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn select_container_for_inspection(
        &mut self,
        target: ContainerTarget,
        tab: Option<HostContainerTab>,
    ) {
        self.select_container_with_origin(target, None, tab);
    }

    /// 从项目容器页签进入时记录来源项目，返回时恢复该项目容器页签与选中对象。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn select_container_in_project(
        &mut self,
        target: ContainerTarget,
        project: ComposeProjectTarget,
        tab: Option<HostContainerTab>,
    ) {
        self.select_container_with_origin(target, Some(project), tab);
    }

    /// 容器页的来源与 tab 一次写入，避免页面、项目选择和返回目标分属不同步更新。
    ///
    /// @author kongweiguang
    fn select_container_with_origin(
        &mut self,
        target: ContainerTarget,
        origin: Option<ComposeProjectTarget>,
        tab: Option<HostContainerTab>,
    ) {
        if self.selected_container.as_ref() != Some(&target) {
            self.stats_raw_expanded = false;
        }
        self.selected_container = Some(target.clone());
        self.selected_project = origin.clone();
        self.container_origin = origin;
        if self.container_origin.is_some() {
            self.project_tab = ComposeProjectTab::Containers;
        }
        if let Some(tab) = tab {
            self.container_tab = tab;
        }
        self.page = ContainerHostPage::Container { target };
    }

    /// 返回来源项目并保留项目容器页签与容器行选中；来源由调用方确认后才使用。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn return_to_project(
        &mut self,
        project: ComposeProjectTarget,
    ) {
        self.selected_project = Some(project.clone());
        self.container_origin = None;
        self.project_tab = ComposeProjectTab::Containers;
        self.stats_raw_expanded = false;
        self.page = ContainerHostPage::ComposeProject { target: project };
    }

    /// 返回当前容器详情记录的来源项目；列表和其它入口进入的详情为 None。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn container_origin(
        &self,
    ) -> Option<&ComposeProjectTarget> {
        self.container_origin.as_ref()
    }

    /// 更新项目详情 tab，仅对当前项目页有效。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_project_tab(&mut self, next_tab: ComposeProjectTab) {
        self.project_tab = next_tab;
    }

    /// 更新容器详情 tab，仅对当前 inspector 有效。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_container_tab(
        &mut self,
        next_tab: HostContainerTab,
    ) {
        self.container_tab = next_tab;
    }

    /// 返回当前 Compose 页签，列表与其它详情页不改写该值。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn project_tab(&self) -> ComposeProjectTab {
        self.project_tab
    }

    /// 返回当前容器页签，容器目标变化时仍由 target-specific 读取状态隔离内容。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn container_tab(&self) -> HostContainerTab {
        self.container_tab
    }

    /// 返回监控原始 JSON 折叠区的展开状态；默认折叠以免大段 JSON 喧宾夺主。
    ///
    /// @author kongweiguang
    pub(super) fn stats_raw_expanded(&self) -> bool {
        self.stats_raw_expanded
    }

    /// 切换监控原始 JSON 折叠区展开状态。
    ///
    /// @author kongweiguang
    pub(super) fn toggle_stats_raw_expanded(&mut self) {
        self.stats_raw_expanded = !self.stats_raw_expanded;
    }
}

/// 根据 Root 提供的类型化上下文绘制对应面板，绝不从主机选择状态推断容器目标。
///
/// @author kongweiguang
pub(super) fn render(
    view: &mut OperationsView,
    context: &ContainerPanelContext,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    match context {
        ContainerPanelContext::Unavailable { reason } => render_unavailable(*reason, theme),
        ContainerPanelContext::Host { .. } | ContainerPanelContext::WorkspaceHost { .. } => {
            render_host(view, theme, cx)
        }
        ContainerPanelContext::ContainerInfo {
            target,
            terminal_running,
            ..
        } => info::render_container_info(view, target, *terminal_running, theme, cx),
    }
}

/// 不可用状态复用共享空态结构展示 Root 给出的具体原因，不尝试读取本机或切换到其它容器。
///
/// @author kongweiguang
fn render_unavailable(reason: ContainerPanelUnavailableReason, theme: ThemeTokens) -> AnyElement {
    let (zh, en) = reason.label();
    super::section_page(
        crate::locale::text("容器", "Containers"),
        crate::ui_surface::panel_empty_state(
            theme,
            IconName::Container,
            crate::locale::text("容器管理不可用", "Containers unavailable"),
            Some(crate::locale::text(zh, en)),
        ),
        theme,
        true,
        true,
    )
    .into_any_element()
}

/// 宿主模式只列当前 Root 绑定的 host/runtime；常用读取保持直达，写操作集中在菜单。
///
/// @author kongweiguang
fn render_host(
    view: &mut OperationsView,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    match view.container_host.page().clone() {
        ContainerHostPage::List => list::render_host_list(view, theme, cx),
        ContainerHostPage::ComposeProject { target } => {
            project::render_host_project(view, target, theme, cx)
        }
        ContainerHostPage::Container { target } => {
            detail::render_host_container(view, target, theme, cx)
        }
    }
}

/// 统一构造共享分段页签槽内的单项按钮，采用柔和选中色并杜绝 `.primary()` 冒充页签。
///
/// @author kongweiguang
pub(super) fn segmented_tab_button(
    id: impl Into<ElementId>,
    label: SharedString,
    selected: bool,
    theme: ThemeTokens,
) -> Button {
    // 随密度缩放并与 `segmented_tab_bar` 的外槽内距配对，保持同心圆角与紧凑高度。
    let segment_height = theme.metrics.control_height - theme.metrics.gap * 0.5;
    Button::new(id)
        .compact()
        .ghost()
        .tab_stop(true)
        .selected(selected)
        .flex_1()
        .min_w_0()
        .h(segment_height)
        .rounded(theme.radius_sm)
        .px_2()
        .when(selected, |button| {
            button
                .bg(theme.surface_selected())
                .text_color(theme.selected_foreground)
        })
        .when(!selected, |button| button.text_color(theme.muted))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(theme.text_xs)
                .font_weight(if selected {
                    gpui_kit::FontWeight::MEDIUM
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .child(label),
        )
}

/// 顶栏图标按钮统一采用 `theme.metrics.control_height` 与 `theme.control_radius` 保持基线齐平。
///
/// @author kongweiguang
pub(super) fn header_icon_button(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    theme: ThemeTokens,
) -> Button {
    icon_button(id, icon, label)
        .w(theme.metrics.control_height)
        .h(theme.metrics.control_height)
        .rounded(theme.control_radius)
}

/// 根据当前状态复用 main 的生命周期可用条件，避免把强制删除或不支持状态增加到菜单。
///
/// @author kongweiguang
pub(super) fn can_run_host_container_action(
    status: ContainerStatus,
    action: ContainerAction,
) -> bool {
    match action {
        ContainerAction::Start => !matches!(
            status,
            ContainerStatus::Running | ContainerStatus::Restarting
        ),
        ContainerAction::Stop => matches!(
            status,
            ContainerStatus::Running | ContainerStatus::Paused | ContainerStatus::Restarting
        ),
        ContainerAction::Restart => {
            matches!(status, ContainerStatus::Running | ContainerStatus::Paused)
        }
        ContainerAction::Remove => !matches!(
            status,
            ContainerStatus::Running | ContainerStatus::Restarting
        ),
    }
}

/// 生命周期菜单在不同入口共用同一套动词。
///
/// @author kongweiguang
pub(super) fn container_action_label(action: ContainerAction) -> SharedString {
    match action {
        ContainerAction::Start => crate::locale::text("启动", "Start"),
        ContainerAction::Stop => crate::locale::text("停止", "Stop"),
        ContainerAction::Restart => crate::locale::text("重启", "Restart"),
        ContainerAction::Remove => crate::locale::text("删除", "Remove"),
    }
}

/// 以领域状态命名状态标签，避免根据 Docker 返回的可变 status 文案推断语义。
///
/// @author kongweiguang
pub(super) fn container_status_group_label(status: ContainerStatus) -> SharedString {
    match status {
        ContainerStatus::Running => crate::locale::text("运行中", "Running"),
        ContainerStatus::Exited => crate::locale::text("已停止", "Stopped"),
        ContainerStatus::Paused => crate::locale::text("已暂停", "Paused"),
        ContainerStatus::Restarting => crate::locale::text("重启中", "Restarting"),
        ContainerStatus::Created => crate::locale::text("已创建", "Created"),
        ContainerStatus::Dead => crate::locale::text("异常", "Dead"),
        ContainerStatus::Unknown => crate::locale::text("未知", "Unknown"),
    }
}

/// 容器状态点的语义颜色映射；始终配合文字或 Tooltip 共同表达状态。
///
/// @author kongweiguang
pub(super) fn container_status_color(
    status: ContainerStatus,
    theme: ThemeTokens,
) -> gpui_kit::Hsla {
    match status {
        ContainerStatus::Running => theme.success,
        ContainerStatus::Dead => theme.error,
        ContainerStatus::Paused | ContainerStatus::Restarting => theme.warning,
        ContainerStatus::Exited | ContainerStatus::Created | ContainerStatus::Unknown => {
            theme.muted
        }
    }
}

/// 分组菜单与当前界面语言同步，避免切换语言后只改变部分选项。
///
/// @author kongweiguang
pub(super) fn container_group_mode_label(mode: ContainerHostGroupMode) -> SharedString {
    match mode {
        ContainerHostGroupMode::Compose => "Compose".into(),
        ContainerHostGroupMode::Status => crate::locale::text("状态", "Status"),
        ContainerHostGroupMode::Flat => crate::locale::text("平铺", "Flat"),
    }
}

/// runtime 名称使用领域枚举，不从容器状态或标题解析。
///
/// @author kongweiguang
pub(super) fn container_runtime_label(runtime: ContainerRuntime) -> &'static str {
    match runtime {
        ContainerRuntime::Docker => "Docker",
        ContainerRuntime::Podman => "Podman",
    }
}

/// 返回另一套受支持的容器运行时，用于无数据错误态提供快捷切换入口。
///
/// @author kongweiguang
pub(super) fn alternate_container_runtime(runtime: ContainerRuntime) -> ContainerRuntime {
    match runtime {
        ContainerRuntime::Docker => ContainerRuntime::Podman,
        ContainerRuntime::Podman => ContainerRuntime::Docker,
    }
}

/// 容器行与详情页共享操作菜单：按查看/文件/固定与生命周期分组，详情页不重复自身入口。
///
/// @author kongweiguang
#[allow(
    clippy::too_many_arguments,
    reason = "共享菜单显式传入来源项目、尺寸与冻结票据以隔离状态"
)]
pub(super) fn container_actions_menu(
    container: &ContainerSummary,
    ticket: &ContainerPanelActionTicket,
    busy: bool,
    pending: bool,
    project_origin: Option<&ComposeProjectTarget>,
    in_header: bool,
    theme: ThemeTokens,
    id: String,
    cx: &mut Context<OperationsView>,
) -> impl IntoElement + 'static {
    let entity = cx.entity().clone();
    let show_details = id != "container-inspector-more";
    let target = container.target.clone();
    let debug_selector = format!("rr-container-more-{}", target.container_id);
    let container_name = container.name.clone();
    let container_snapshot = container.clone();
    let status = container.status;
    let menu_ticket = ticket.clone();
    let origin = project_origin.cloned();
    let trigger = if in_header {
        header_icon_button(
            id,
            IconName::Ellipsis,
            crate::locale::text(
                format!("更多容器操作 {}", container.name),
                format!("More actions for {}", container.name),
            ),
            theme,
        )
    } else {
        icon_button(
            id,
            IconName::Ellipsis,
            crate::locale::text(
                format!("更多容器操作 {}", container.name),
                format!("More actions for {}", container.name),
            ),
        )
        .rounded(theme.radius_sm)
    };
    trigger
        .debug_selector(move || debug_selector)
        .loading(pending)
        .dropdown_menu(move |mut menu, _, _| {
            menu = crate::ui_popup::context_menu(menu, theme, Some(CONTAINER_MENU_WIDTH));
            if show_details {
                menu = menu.item(
                    PopupMenuItem::new(crate::locale::text("查看详情", "View details"))
                        .icon(IconName::Info)
                        .on_click({
                            let target = target.clone();
                            let ticket = menu_ticket.clone();
                            let entity = entity.clone();
                            let origin = origin.clone();
                            move |_, _, app| {
                                entity.update(app, |view, cx| {
                                    if view
                                        .container_action_ticket_is_current(&ticket, Some(&target))
                                    {
                                        view.open_host_container_inspector(
                                            target.clone(),
                                            Some(HostContainerTab::Details),
                                            origin.clone(),
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                );
            }
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("日志", "Logs"))
                    .icon(IconName::ScrollText)
                    .disabled(busy)
                    .on_click({
                        let target = target.clone();
                        let ticket = menu_ticket.clone();
                        let entity = entity.clone();
                        move |_, _, app| {
                            entity.update(app, |view, cx| {
                                if !view.container_action_ticket_is_current(&ticket, Some(&target))
                                {
                                    return;
                                }
                                view.container_host.select_container_row(target.clone());
                                view.request_container_logs(target.clone(), &ticket, cx);
                                cx.notify();
                            });
                        }
                    }),
            );
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("打开文件", "Open files"))
                    .icon(IconName::FolderOpen)
                    .disabled(busy)
                    .on_click({
                        let target = target.clone();
                        let ticket = menu_ticket.clone();
                        let entity = entity.clone();
                        move |_, _, app| {
                            entity.update(app, |view, cx| {
                                if !view.container_action_ticket_is_current(&ticket, Some(&target))
                                {
                                    return;
                                }
                                view.container_host.select_container_row(target.clone());
                                let path = view.container_default_files_path(&target);
                                view.request_open_container_files(target.clone(), path, cx);
                                cx.notify();
                            });
                        }
                    }),
            );
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("固定", "Pin"))
                    .icon(IconName::Pin)
                    .disabled(busy)
                    .on_click({
                        let container = container_snapshot.clone();
                        let ticket = menu_ticket.clone();
                        let entity = entity.clone();
                        move |_, _, app| {
                            entity.update(app, |view, cx| {
                                view.request_container_pin(container.clone(), &ticket, cx);
                            });
                        }
                    }),
            );
            menu = menu.item(PopupMenuItem::separator());
            for action in [
                ContainerAction::Start,
                ContainerAction::Stop,
                ContainerAction::Restart,
                ContainerAction::Remove,
            ] {
                let target = target.clone();
                let name = container_name.clone();
                let ticket = menu_ticket.clone();
                let entity = entity.clone();
                let label = container_action_label(action);
                let icon = match action {
                    ContainerAction::Start => IconName::Play,
                    ContainerAction::Stop => IconName::Square,
                    ContainerAction::Restart => IconName::RotateCw,
                    ContainerAction::Remove => IconName::Trash,
                };
                let enabled = can_run_host_container_action(status, action);
                let is_destructive =
                    matches!(action, ContainerAction::Stop | ContainerAction::Remove);
                let on_click =
                    move |_: &ClickEvent, window: &mut Window, app: &mut gpui_kit::App| {
                        entity.update(app, |view, cx| {
                            if !view.container_action_ticket_is_current(&ticket, Some(&target)) {
                                return;
                            }
                            view.container_host.select_container_row(target.clone());
                            match action {
                                ContainerAction::Start => view.request_container_mutation(
                                    ContainerMutationRequest {
                                        target: target.clone(),
                                        action,
                                        force: false,
                                    },
                                    &ticket,
                                    cx,
                                ),
                                ContainerAction::Stop | ContainerAction::Restart => view
                                    .request_container_lifecycle_confirmation(
                                        target.clone(),
                                        name.clone(),
                                        action,
                                        window,
                                        cx,
                                    ),
                                ContainerAction::Remove => view.request_remove_container(
                                    target.clone(),
                                    name.clone(),
                                    window,
                                    cx,
                                ),
                            }
                            cx.notify();
                        });
                    };
                let item = PopupMenuItem::new(label)
                    .icon(icon)
                    .when(is_destructive, |item| item.danger())
                    .disabled(!enabled || busy)
                    .on_click(on_click);
                menu = menu.item(item);
            }
            menu
        })
        .offset(CONTAINER_MENU_OFFSET)
}

/// 项目菜单与容器菜单使用同一分组和危险色；查看详情不依赖写操作可用性。
///
/// @author kongweiguang
#[allow(
    clippy::too_many_arguments,
    reason = "共享项目菜单显式接收禁用态、加载态与顶栏尺寸标志"
)]
pub(super) fn compose_actions_menu(
    target: &ComposeProjectTarget,
    ticket: &ContainerPanelActionTicket,
    disabled: bool,
    loading: bool,
    in_header: bool,
    theme: ThemeTokens,
    id: String,
    cx: &mut Context<OperationsView>,
) -> impl IntoElement + 'static {
    let entity = cx.entity().clone();
    let show_details = id != "container-project-inspector-more";
    let debug_selector = if id == "container-project-inspector-more" {
        "rr-compose-project-more".to_owned()
    } else {
        format!(
            "rr-compose-project-more-{}",
            list::compose_project_element_key(target)
        )
    };
    let target = target.clone();
    let ticket = ticket.clone();
    let trigger = if in_header {
        header_icon_button(
            id,
            IconName::Ellipsis,
            crate::locale::text(
                format!("更多 Compose 项目操作 {}", target.project),
                format!("More actions for Compose project {}", target.project),
            ),
            theme,
        )
    } else {
        icon_button(
            id,
            IconName::Ellipsis,
            crate::locale::text(
                format!("更多 Compose 项目操作 {}", target.project),
                format!("More actions for Compose project {}", target.project),
            ),
        )
        .rounded(theme.radius_sm)
    };
    trigger
        .loading(loading)
        .debug_selector(move || debug_selector)
        .dropdown_menu(move |mut menu, _, _| {
            menu = crate::ui_popup::context_menu(menu, theme, Some(CONTAINER_MENU_WIDTH));
            if show_details {
                menu = menu.item(
                    PopupMenuItem::new(crate::locale::text("查看详情", "View details"))
                        .icon(IconName::Info)
                        .on_click({
                            let entity = entity.clone();
                            let target = target.clone();
                            let ticket = ticket.clone();
                            move |_, _, app| {
                                entity.update(app, |view, cx| {
                                    if view.container_action_ticket_is_current(&ticket, None) {
                                        view.leave_container_page_scroll();
                                        view.container_host.select_project(target.clone());
                                        cx.notify();
                                    }
                                });
                            }
                        }),
                );
                menu = menu.item(PopupMenuItem::separator());
            }
            for (action, zh, en, icon) in [
                (ComposeAction::Up, "启动", "Start", IconName::Play),
                (ComposeAction::Stop, "停止", "Stop", IconName::Square),
                (
                    ComposeAction::Restart,
                    "重启",
                    "Restart",
                    IconName::RotateCw,
                ),
                (ComposeAction::Down, "拆除", "Remove", IconName::Trash),
            ] {
                let entity = entity.clone();
                let target = target.clone();
                let ticket = ticket.clone();
                let label = crate::locale::text(zh, en);
                let is_destructive = matches!(action, ComposeAction::Stop | ComposeAction::Down);
                let item = PopupMenuItem::new(label)
                    .icon(icon)
                    .when(is_destructive, |item| item.danger())
                    .disabled(disabled)
                    .on_click(move |_, _, app| {
                        entity.update(app, |view, cx| {
                            view.request_compose_mutation(target.clone(), action, &ticket, cx);
                        });
                    });
                menu = menu.item(item);
            }
            menu
        })
        .offset(CONTAINER_MENU_OFFSET)
}

/// 取消只发送协作信号，动画保留到服务回执；不能把取消点击当作远端已停止。
///
/// @author kongweiguang
pub(super) fn container_cancel_button(
    view: &OperationsView,
    loading: bool,
    in_header: bool,
    theme: ThemeTokens,
    id: String,
    cx: &mut Context<OperationsView>,
) -> Option<AnyElement> {
    let cancellation = view.mutation_cancellation.as_ref().filter(|_| loading)?;
    let button = if in_header {
        header_icon_button(
            id,
            IconName::X,
            crate::locale::text("取消容器操作", "Cancel container operation"),
            theme,
        )
    } else {
        icon_button(
            id,
            IconName::X,
            crate::locale::text("取消容器操作", "Cancel container operation"),
        )
        .rounded(theme.radius_sm)
    };
    Some(
        button
            .disabled(cancellation.is_cancelled())
            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.cancel_operation_mutation(cx)))
            .into_any_element(),
    )
}

/// 只读页错误使用主题错误色并在窄栏显式折行，避免完整原因被裁切后无法判断如何重试。
///
/// @author kongweiguang
pub(super) fn container_read_error_row(message: &str, theme: ThemeTokens) -> impl IntoElement {
    let display_message = super::add_container_detail_soft_breaks(message);
    div()
        .w_full()
        .min_w_0()
        .p_2()
        .rounded(theme.radius_sm)
        .bg(theme.error.opacity(0.08))
        .text_size(theme.text_xs)
        .text_color(theme.error)
        .child(display_message)
}

/// 复制按钮贴近已加载内容并标明其范围，避免图标隐藏具体复制对象。
///
/// @author kongweiguang
pub(super) fn copy_button(
    value: String,
    id: &str,
    accessible_label: SharedString,
) -> impl IntoElement {
    icon_button(id.to_owned(), IconName::Copy, accessible_label.clone())
        .tooltip(accessible_label)
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(value.clone()));
        })
}

#[cfg(test)]
#[path = "../../../../../tests/unit/operations_render_container.rs"]
mod container_render_tests;
