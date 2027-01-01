//! Follow the list of containers hosted by the host, Compose projects, container details, and read-only container information panels.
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
use kerminal_core::model::{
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

/// The container and Compose operation menu have a uniform fixed width.
pub(super) const CONTAINER_MENU_WIDTH: Pixels = px(176.);

/// The optical vertical offset between the drop-down menu/more options button and the trigger button.
pub(super) const CONTAINER_MENU_OFFSET: Pixels = px(6.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContainerRowActivation {
    Inspect,
    Enter,
}

/// Clicking on the top of the list or pressing the space key will bring up the details. For
/// containers that are currently running, pressing Enter will directly open the terminal.
/// Double-clicking with the mouse does not create a separate terminal window; the second click will
/// land on a new page, making it impossible to reliably hit the same line twice.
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
    /// “includeStopped” is a list query condition that takes effect immediately. It is only reread after changes occur, thereby avoiding the need to send duplicate requests.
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

    /// One-click clearing of container list search terms, along with restoration of the list including all active containers. This allows users to return to the complete list directly, without any empty results.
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

    /// The default directory is opened when the container is resolved: The working directory returned by the current target's inspect is used first. If it is missing, the root directory will be used instead.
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

    /// The pinning conversion is only performed by the Root to modify the workspace. The current ticket fixes the menu actions within the original container and session context.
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

    /// The Inspector interface fixes the explicit tabs, complete targets, and source items
    /// together, then initiates a read operation protected by the Root gate. When navigating to the
    /// project container tab, the source information remains intact so that the return button
    /// allows users to return to the project instead of being directed to the list.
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

/// The grouping method used in the host container list follows the same semantic rules as the toolbar options in the main version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ContainerHostGroupMode {
    #[default]
    Compose,
    Status,
    Flat,
}

/// The Compose page only saves the navigation positions; the YAML preview is retrieved through the shared file service, and the editing interface is located in a separate central workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ComposeProjectTab {
    #[default]
    Overview,
    Containers,
    Yaml,
}

/// On the Container Details tab, you can switch between the inspect and stats requests that are supported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum HostContainerTab {
    #[default]
    Details,
    Stats,
}

/// The target of the host page should coexist with the current tab. There should be no detailed pages without a target, nor any tabs that remain across containers.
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

/// The navigation is limited to the host and runtime; separate panes for the same host retain their own pages, while the request identity is verified through an action ticket.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContainerHostScope {
    host_id: Option<HostId>,
    runtime: ContainerRuntime,
}

/// The container host page is in a purely display state; requests, results, and permissions are still managed by OperationsView/Root.
#[derive(Clone, Debug)]
pub(in crate::features::operations) struct ContainerHostPresentation {
    scope: Option<ContainerHostScope>,
    include_stopped: bool,
    group_mode: ContainerHostGroupMode,
    page: ContainerHostPage,
    project_tab: ComposeProjectTab,
    container_tab: HostContainerTab,
    /// When accessing the container details from the Compose project tab, the source of the information remains intact. The return button allows users to revert to the container tab of that project.
    container_origin: Option<ComposeProjectTarget>,
    selected_project: Option<ComposeProjectTarget>,
    selected_container: Option<ContainerTarget>,
    expanded_projects: Vec<ComposeProjectTarget>,
    /// The original JSON data in the monitoring panel is folded by default. It will be automatically hidden when the target or container is changed.
    stats_raw_expanded: bool,
}

impl Default for ContainerHostPresentation {
    /// The initial display is consistent with the main page: Compose group is included, stop containers are activated, and it remains in the host list.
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
    /// The navigation is only cleared when the host changes during runtime. The main function retains the ability to search, group, and stop container filtering.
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

    /// Returns the currently displayed status values for containers that are stopped. This information is used in typed list queries.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn include_stopped(&self) -> bool {
        self.include_stopped
    }

    /// Updates the container filtering criteria, and indicates whether the caller should re-read the list.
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

    /// Return to the grouping method, ensuring that the dropdown list and the list projection share the same source.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn group_mode(&self) -> ContainerHostGroupMode {
        self.group_mode
    }

    /// Update the grouping method, and indicate whether the caller needs to rebuild the list projections.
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

    /// Expose the immutable snapshot of the current page, and do not copy or guess details for the render branch.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn page(&self) -> &ContainerHostPage {
        &self.page
    }

    /// Returns whether the Compose item is expanded. It performs a full match based on the target, rather than just displaying the name of the item.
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

    /// The selected items will be retained as complete targets. When you return to the list, the items will still appear as they were originally selected.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn is_project_selected(
        &self,
        target: &ComposeProjectTarget,
    ) -> bool {
        self.selected_project.as_ref() == Some(target)
    }

    /// If a container is selected, it will be retained as part of the complete target. Even after the list is rearranged, the same object can still be identified.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn is_container_selected(
        &self,
        target: &ContainerTarget,
    ) -> bool {
        self.selected_container.as_ref() == Some(target)
    }

    /// Switch the Compose project's folding state. This ensures that multiple projects with the same name do not interfere with each other.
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

    /// When returning the host list, clear the source of the container; retain the filtering and expansion states of the list itself.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn navigate_to_list(&mut self) {
        self.page = ContainerHostPage::List;
        self.container_origin = None;
        self.stats_raw_expanded = false;
    }

    /// When you open the project details page, you will be redirected to the Overview page. This behavior is similar to how users select projects from the list in the main interface.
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

    /// When performing menu operations, only the selected items are updated. The current list or item page remains unchanged. No items in the list will be lost as a result of this operation.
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

    /// The navigation in the regular list continues to use the current tab. For the Compose sub-page and explicit entries, it’s possible to specify a different tab to override the default behavior.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn select_container_for_inspection(
        &mut self,
        target: ContainerTarget,
        tab: Option<HostContainerTab>,
    ) {
        self.select_container_with_origin(target, None, tab);
    }

    /// When navigating to the “Project Containers” tab, the source project is recorded. Upon returning, the “Project Containers” tab and the selected objects will be restored.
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

    /// The source of the container page is synchronized with the tab’s data, ensuring that changes to pages, items, and targets are updated in tandem. This prevents inconsistencies between different elements on the page.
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

    /// Return to the source project, and keep the “Project Containers” tab and the selected containers intact. The source will only be used after being confirmed by the caller.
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

    /// Returns the source project from which the current container details were obtained. For details related to entries from other sources, the value is “None”.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn container_origin(
        &self,
    ) -> Option<&ComposeProjectTarget> {
        self.container_origin.as_ref()
    }

    /// The Update Project Details tab is only valid for the current project page.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_project_tab(&mut self, next_tab: ComposeProjectTab) {
        self.project_tab = next_tab;
    }

    /// Update the container details page. This operation is only applicable to the current inspector.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_container_tab(
        &mut self,
        next_tab: HostContainerTab,
    ) {
        self.container_tab = next_tab;
    }

    /// Return to the current Compose tab. Do not modify the values in the list or other details pages.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn project_tab(&self) -> ComposeProjectTab {
        self.project_tab
    }

    /// Return to the current container tab. Even when the container’s destination changes, the status information remains retrieved using target-specific methods.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn container_tab(&self) -> HostContainerTab {
        self.container_tab
    }

    /// Returns the expanded state of the original JSON data used for monitoring purposes. By default, the data is collapsed to avoid overwhelming the display with lengthy JSON strings.
    ///
    /// @author kongweiguang
    pub(super) fn stats_raw_expanded(&self) -> bool {
        self.stats_raw_expanded
    }

    /// Switch between the expanded and collapsed states of the original JSON format used for monitoring.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_stats_raw_expanded(&mut self) {
        self.stats_raw_expanded = !self.stats_raw_expanded;
    }
}

/// Based on the typed context provided by Root, the corresponding panel is drawn. It is never possible to infer the container’s target from the host selection state.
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

/// The “unavailable” state is reused, and the empty structure is used for display. The specific reason is provided by Root. No attempt is made to read from the local device or switch to another container.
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

/// The host mode only lists the hosts/runtime bound to the current Root. Reading operations are typically performed directly, while writing operations are concentrated in the menu.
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

/// Standardize the appearance of individual buttons within the Shared Segment Tab slot. Use a gentle selection color, and ensure that `.primary()` does not appear as a tab.
///
/// @author kongweiguang
pub(super) fn segmented_tab_button(
    id: impl Into<ElementId>,
    label: SharedString,
    selected: bool,
    theme: ThemeTokens,
) -> Button {
    // It scales with the density and is paired with the outer spacing of `segmented_tab_bar` to maintain concentric rounded corners and compact layout.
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

/// The icons and buttons in the top bar are uniformly arranged at a baseline level, with `theme.metrics.control_height` and `theme.control_radius` being the specific values used for them.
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

/// Based on the current status, we will reuse the available conditions for the lifecycle of the main component. This helps to avoid including any forced deletion or unsupported states in the menu.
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

/// The lifecycle menu uses the same set of verbs across different sections.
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

/// Use descriptive names for state labels, avoiding reliance on the variable wording provided by Docker to determine their meaning.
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

/// Semantic color mapping for container status indicators; these colors are always used in conjunction with text or tooltips to convey the status clearly.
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

/// The grouped menu remains synchronized with the current interface language, ensuring that only the necessary options change when the language is switched.
///
/// @author kongweiguang
pub(super) fn container_group_mode_label(mode: ContainerHostGroupMode) -> SharedString {
    match mode {
        ContainerHostGroupMode::Compose => "Compose".into(),
        ContainerHostGroupMode::Status => crate::locale::text("状态", "Status"),
        ContainerHostGroupMode::Flat => crate::locale::text("平铺", "Flat"),
    }
}

/// Enumeration of fields used for the runtime name; these fields are not determined based on container status or headers.
///
/// @author kongweiguang
pub(super) fn container_runtime_label(runtime: ContainerRuntime) -> &'static str {
    match runtime {
        ContainerRuntime::Docker => "Docker",
        ContainerRuntime::Podman => "Podman",
    }
}

/// It returns to another supported container runtime, providing a quick way to switch between different environments when there are no data errors.
///
/// @author kongweiguang
pub(super) fn alternate_container_runtime(runtime: ContainerRuntime) -> ContainerRuntime {
    match runtime {
        ContainerRuntime::Docker => ContainerRuntime::Podman,
        ContainerRuntime::Podman => ContainerRuntime::Docker,
    }
}

/// The container row and details page share the same operation menu. Options are organized by category: View/File/Fixed, etc. The details page does not duplicate the same option again.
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

/// The project menu and container menu use the same grouping schemes and color conventions. Accessing these menus does not depend on the availability of write operations.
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

/// Cancel only sends collaboration signals, while the animation remains until the service receives a confirmation. Do not consider the cancel button click as indicating that the remote process has stopped.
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

/// The read-only page error uses incorrect colors for formatting, and explicit line breaks are applied in narrow columns. This prevents the complete error message from being truncated, thereby avoiding the need to retry the operation.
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

/// The copy button is positioned close to the already loaded content, with clear indications of its scope. This ensures that the icon doesn’t obscure the specific object that needs to be copied.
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
