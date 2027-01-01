//! This is a read-only verification tool designed solely for the fixed right rail during the initial acceptance process.
//!
//! @author kongweiguang

#[path = "right_rail_acceptance_tmux_attach.rs"]
mod tmux_attach;

use kerminal_core::model::{
    identity::HostId,
    operations::{ComposeProjectTarget, ContainerStatus, ServerInfoTarget},
};

use super::{
    ContainerOutputData, ContainerOutputKind, ContainerOutputTarget, ContainerPanelContext,
    ContainerReadKind, DetailReadPhase, OperationsSection, OperationsView, ToolRailOperationTarget,
    render::{
        container_panel::{ContainerHostPage, HostContainerTab},
        server::{ServerNetworkFilter, ServerProcessSort},
    },
    state::ServerInfoPanel,
    state::{SectionPhase, SectionState},
};

impl OperationsView {
    /// The layout acceptance allows for normal periodic sampling, but it is required to retain the same target snapshot and monitoring generation to prevent misinterpreting re-binding or restart as normal operations.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_server_lifecycle(
        &self,
        host_id: &HostId,
    ) -> Result<(u64, u64, u64), String> {
        self.validate_acceptance_target(OperationsSection::ServerInfo, host_id)?;
        let expected = ServerInfoTarget::Ssh {
            host_id: host_id.clone(),
        };
        let retained = self.active
            && self.server_info_target == expected
            && self.server.error().is_none()
            && matches!(
                self.server.phase(),
                SectionPhase::Ready | SectionPhase::Loading
            )
            && self.server.data().is_some_and(|snapshot| {
                snapshot.target == expected && snapshot.sample_times.fast_at_unix_ms.is_some()
            });
        if !retained {
            return Err("布局变化期间服务器采样目标或已有快照丢失".to_owned());
        }
        Ok((
            self.target_generation,
            self.server_generation,
            self.server_monitor_revision,
        ))
    }

    /// Only the current fixed SSH panel returns a completed status to avoid accepting the dashboard or old target snapshots as results of the right rail.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_ready(
        &self,
        section: OperationsSection,
        host_id: &HostId,
    ) -> Result<bool, String> {
        self.validate_acceptance_target(section, host_id)?;
        if !self.active {
            return Ok(false);
        }

        match section {
            OperationsSection::ServerInfo => {
                let Some(snapshot) = acceptance_snapshot(&self.server, "服务器信息")? else {
                    return Ok(false);
                };
                if snapshot.target
                    != (ServerInfoTarget::Ssh {
                        host_id: host_id.clone(),
                    })
                {
                    return Err("服务器信息快照与验收 SSH 主机不一致".to_owned());
                }
                Ok(snapshot.sample_times.fast_at_unix_ms.is_some())
            }
            OperationsSection::Containers => {
                self.validate_container_host_context(host_id)?;
                let Some(rows) = acceptance_snapshot(&self.containers, "容器列表")? else {
                    return Ok(false);
                };
                if rows.iter().any(|row| {
                    row.target.host_id.as_ref() != Some(host_id)
                        || row.target.runtime != self.runtime
                }) {
                    return Err("容器列表快照与验收 SSH 主机或运行时不一致".to_owned());
                }
                Ok(true)
            }
            OperationsSection::Tmux => {
                let target = self.tmux_target();
                if !self.tmux_target_available()
                    || target.validate().is_err()
                    || target.host_id.as_ref() != Some(host_id)
                {
                    return Err("tmux 查询目标与验收 SSH 主机不一致".to_owned());
                }
                // TmuxSnapshot does not save the target repeatedly; the fixed view will be cleared when the target generation changes.
                let Some(_snapshot) = acceptance_snapshot(&self.tmux, "tmux 会话")? else {
                    return Ok(false);
                };
                Ok(true)
            }
            OperationsSection::PortForwards => {
                // ManagedPortForwardSnapshot is a global list that can legally contain forwarding definitions for other hosts.
                let Some(_snapshot) = acceptance_snapshot(&self.forwards, "SSH 隧道")? else {
                    return Ok(false);
                };
                Ok(true)
            }
        }
    }

    /// Page switching relies only on fixed SSH targets and the active panel. Switching is still allowed when the target sampling is in the loading phase. Screenshots are still determined by the Ready snapshot gate.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_select_server_page(
        &mut self,
        page: &str,
        host_id: &HostId,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), String> {
        self.validate_acceptance_target(OperationsSection::ServerInfo, host_id)?;
        if !self.active {
            return Err("服务器信息验收面板当前未激活".to_owned());
        }
        if self.server_info_target
            != (ServerInfoTarget::Ssh {
                host_id: host_id.clone(),
            })
        {
            return Err("服务器信息查询目标与验收 SSH 主机不一致".to_owned());
        }
        let next = match page {
            "resources" => ServerInfoPanel::Resources,
            "processes" => ServerInfoPanel::Processes,
            _ => return Err("验收只支持 System 资源或进程页面".to_owned()),
        };
        if self.server_info_panel != next {
            match self.server_info_panel {
                ServerInfoPanel::Overview => {}
                ServerInfoPanel::Resources => {
                    self.server_network_filter = ServerNetworkFilter::Primary;
                }
                ServerInfoPanel::Processes => {
                    self.server_process_sort = ServerProcessSort::Cpu;
                }
            }
            self.server_info_panel = next;
        }
        cx.notify();
        Ok(())
    }

    /// The page screenshot becomes available only after the same SSH host is still displayed, and the current production page has been successfully switched to.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_server_page_ready(
        &self,
        page: &str,
        host_id: &HostId,
    ) -> Result<bool, String> {
        let expected = match page {
            "resources" => ServerInfoPanel::Resources,
            "processes" => ServerInfoPanel::Processes,
            _ => return Err("验收只支持 System 资源或进程页面".to_owned()),
        };
        if self.server_info_panel != expected
            || !self.right_rail_acceptance_ready(OperationsSection::ServerInfo, host_id)?
        {
            return Ok(false);
        }
        let Some(snapshot) = acceptance_snapshot(&self.server, "服务器信息")? else {
            return Ok(false);
        };
        Ok(snapshot.sample_times.slow_at_unix_ms.is_some())
    }

    /// Select the actual running container based on the fixed fixture name from the current host/runtime snapshot, to avoid any interference with other containers.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_container_target_id(
        &self,
        host_id: &HostId,
        fixture_container_name: &str,
    ) -> Result<Option<String>, String> {
        if !self.right_rail_acceptance_ready(OperationsSection::Containers, host_id)? {
            return Ok(None);
        }
        self.validate_container_host_context(host_id)?;
        Ok(self.containers.data().and_then(|rows| {
            rows.iter()
                .find(|row| {
                    row.target.host_id.as_ref() == Some(host_id)
                        && row.target.runtime == self.runtime
                        && row.name == fixture_container_name
                        && row.status == ContainerStatus::Running
                })
                .map(|row| row.target.container_id.clone())
        }))
    }

    /// Only return to the production container list page when the fixed SSH panel of the container is still bound to the fixture host.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_return_to_container_list(
        &mut self,
        host_id: &HostId,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), String> {
        self.validate_acceptance_target(OperationsSection::Containers, host_id)?;
        if !self.active {
            return Err("容器验收面板当前未激活".to_owned());
        }
        self.validate_container_host_context(host_id)?;
        self.back_to_container_list();
        cx.notify();
        Ok(())
    }

    /// Open the real inspector of the specified container and load details or monitor snapshots through the existing Root read request events.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_open_container_page(
        &mut self,
        host_id: &HostId,
        container_id: &str,
        page: &str,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), String> {
        if !self.right_rail_acceptance_ready(OperationsSection::Containers, host_id)? {
            return Err("容器列表尚未绑定验收 SSH 主机".to_owned());
        }
        self.validate_container_host_context(host_id)?;
        let target = self
            .containers
            .data()
            .and_then(|rows| {
                rows.iter().find(|row| {
                    row.target.container_id == container_id
                        && row.target.host_id.as_ref() == Some(host_id)
                        && row.target.runtime == self.runtime
                        && row.status == ContainerStatus::Running
                })
            })
            .map(|row| row.target.clone())
            .ok_or_else(|| "验收容器已不在当前 SSH host 的运行容器列表中".to_owned())?;
        let (tab, kind) = match page {
            "details" => (HostContainerTab::Details, ContainerReadKind::Inspect),
            "stats" => (HostContainerTab::Stats, ContainerReadKind::Stats),
            _ => return Err("验收只支持容器详情或监控页面".to_owned()),
        };
        self.leave_container_page_scroll();
        self.container_host
            .select_container_for_inspection(target.clone(), None);
        self.container_host.set_container_tab(tab);
        self.container_info_tab = kind;
        let ticket = self.container_action_ticket(Some(target.clone()));
        self.request_container_read(target, kind, &ticket, cx);
        cx.notify();
        Ok(())
    }

    /// The inspection officer only accepts targets that still belong to the original SSH host/runtime, and those for which the confirmation form has been completed. Old details cannot be used as new results.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_container_page_ready(
        &self,
        host_id: &HostId,
        container_id: &str,
        page: &str,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_ready(OperationsSection::Containers, host_id)? {
            return Ok(false);
        }
        self.validate_container_host_context(host_id)?;
        let Some(target) = self.containers.data().and_then(|rows| {
            rows.iter()
                .find(|row| {
                    row.target.container_id == container_id
                        && row.target.host_id.as_ref() == Some(host_id)
                        && row.target.runtime == self.runtime
                })
                .map(|row| &row.target)
        }) else {
            return Err("验收容器已从当前 SSH host 的权威列表中消失".to_owned());
        };
        if !matches!(
            self.container_host.page(),
            ContainerHostPage::Container { target: selected } if selected == target
        ) {
            return Ok(false);
        }
        match page {
            "details" => {
                if self.container_host.container_tab() != HostContainerTab::Details {
                    return Ok(false);
                }
                match self.container_inspect.phase() {
                    DetailReadPhase::Loading
                    | DetailReadPhase::Idle
                    | DetailReadPhase::Cancelled => Ok(false),
                    DetailReadPhase::Failed => Err(self
                        .container_inspect
                        .feedback()
                        .unwrap_or("容器详情读取失败")
                        .to_owned()),
                    DetailReadPhase::Ready => self
                        .container_inspect
                        .data()
                        .filter(|details| details.target == *target)
                        .map(|_| true)
                        .ok_or_else(|| "容器详情回执与验收目标不一致".to_owned()),
                }
            }
            "stats" => {
                if self.container_host.container_tab() != HostContainerTab::Stats {
                    return Ok(false);
                }
                let expected = ContainerOutputTarget {
                    target: target.clone(),
                    kind: ContainerOutputKind::Stats,
                };
                match self.container_output.phase() {
                    DetailReadPhase::Loading
                    | DetailReadPhase::Idle
                    | DetailReadPhase::Cancelled => Ok(false),
                    DetailReadPhase::Failed => Err(self
                        .container_output
                        .feedback()
                        .unwrap_or("容器监控读取失败")
                        .to_owned()),
                    DetailReadPhase::Ready => {
                        if self.container_output.target() != Some(&expected) {
                            return Err("容器监控回执与验收目标不一致".to_owned());
                        }
                        match self.container_output.data() {
                            Some(ContainerOutputData::Stats(stats)) if stats.target == *target => {
                                Ok(true)
                            }
                            _ => Err("容器监控回执缺少目标匹配的结构化指标".to_owned()),
                        }
                    }
                }
            }
            _ => Err("验收只支持容器详情或监控页面".to_owned()),
        }
    }

    /// Selects only the named fixture project; another project on the same Docker host is never a fallback.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_compose_target(
        &self,
        host_id: &HostId,
        fixture_project: &str,
    ) -> Result<Option<ComposeProjectTarget>, String> {
        if !self.right_rail_acceptance_ready(OperationsSection::Containers, host_id)? {
            return Ok(None);
        }
        self.validate_container_host_context(host_id)?;
        Ok(self.containers.data().and_then(|rows| {
            rows.iter().find_map(|container| {
                let target = super::state::compose_target(container)?;
                (target.host_id.as_ref() == Some(host_id)
                    && target.runtime == self.runtime
                    && target.project == fixture_project)
                    .then_some(target)
            })
        }))
    }

    /// Opens Compose details through the same presentation state used by the production project row.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_select_compose_target(
        &mut self,
        host_id: &HostId,
        target: &ComposeProjectTarget,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), String> {
        if !self.right_rail_acceptance_ready(OperationsSection::Containers, host_id)? {
            return Err("容器列表尚未绑定验收 SSH 主机".to_owned());
        }
        self.validate_container_host_context(host_id)?;
        if target.host_id.as_ref() != Some(host_id)
            || target.runtime != self.runtime
            || !self.containers.data().is_some_and(|rows| {
                rows.iter().any(|container| {
                    super::state::compose_target(container).as_ref() == Some(target)
                })
            })
        {
            return Err("Compose 项目不属于当前验收 SSH 主机快照".to_owned());
        }
        self.leave_container_page_scroll();
        self.container_host.select_project(target.clone());
        self.compose_yaml.select_project(target);
        cx.notify();
        Ok(())
    }

    /// Revalidates the fixture project and invokes the same guarded request used by the production YAML action.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_request_compose_config(
        &mut self,
        host_id: &HostId,
        target: &ComposeProjectTarget,
        path: &str,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<bool, String> {
        if target.host_id.as_ref() != Some(host_id)
            || target.runtime != self.runtime
            || target.config_files.len() != 1
            || target.config_files.first().map(String::as_str) != Some(path)
        {
            return Err("Compose 配置路径与当前 fixture 项目不一致".to_owned());
        }
        if !self.right_rail_acceptance_compose_target_selected(host_id, target)? {
            return Ok(false);
        }

        let ticket = self.container_action_ticket(None);
        self.request_compose_config(
            target.host_id.clone(),
            path.to_owned(),
            Some(target.working_dir.clone()),
            &ticket,
            cx,
        );
        Ok(true)
    }

    /// Requires the same fixture project to remain selected after opening its YAML workspace tab.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_compose_target_selected(
        &self,
        host_id: &HostId,
        target: &ComposeProjectTarget,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_ready(OperationsSection::Containers, host_id)? {
            return Ok(false);
        }
        self.validate_container_host_context(host_id)?;
        if !self.containers.data().is_some_and(|rows| {
            rows.iter()
                .any(|container| super::state::compose_target(container).as_ref() == Some(target))
        }) {
            return Err("Compose 项目已从当前 SSH 主机快照中消失".to_owned());
        }
        Ok(matches!(
            self.container_host.page(),
            ContainerHostPage::ComposeProject { target: selected } if selected == target
        ))
    }

    /// The read-only production request generation and presentation status are checked. Any additional requests that fail or fake snapshots are used to cover up the interaction issues.
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_presentation(
        &self,
        host_id: &HostId,
    ) -> Result<(u64, bool, bool, bool, bool), String> {
        self.validate_acceptance_target(OperationsSection::Tmux, host_id)?;
        Ok((
            self.tmux.acceptance_request_id(),
            self.tmux_panel.acceptance_quickref_open(),
            self.tmux.phase() == super::state::SectionPhase::Loading,
            self.tmux.data().is_some(),
            self.status.is_some(),
        ))
    }

    /// Read the first real session within the current tmux snapshot that belongs to its capability target. Rejection of cross-target expansion is allowed.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_session_id(
        &self,
        host_id: &HostId,
    ) -> Result<Option<String>, String> {
        if !self.right_rail_acceptance_ready(OperationsSection::Tmux, host_id)? {
            return Ok(None);
        }
        let target = self.tmux_target();
        if target.host_id.as_ref() != Some(host_id) {
            return Err("tmux 验收目标已离开原 SSH host".to_owned());
        }
        let snapshot = self
            .tmux
            .data()
            .ok_or_else(|| "tmux 验收快照未就绪".to_owned())?;
        if !snapshot.capability.available {
            return Err(snapshot
                .capability
                .reason
                .clone()
                .unwrap_or_else(|| "验收 SSH host 未安装或无法启动 tmux".to_owned()));
        }
        Ok(snapshot
            .sessions
            .iter()
            .find(|session| session.target_ref == snapshot.capability.target_ref)
            .map(|session| session.id.clone()))
    }

    /// Please verify again before expanding the mouse pointer. Ensure that the identity of the host, tmux server, and session still comes from the same snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_tmux_session_ready(
        &self,
        host_id: &HostId,
        session_id: &str,
    ) -> Result<bool, String> {
        let Some(current_id) = self.right_rail_acceptance_tmux_session_id(host_id)? else {
            return Ok(false);
        };
        Ok(current_id == session_id)
    }

    /// By generating the tmux fold state machine, the required states for taking screenshots can be determined. This approach avoids the need to open additional windows or perform additional network operations.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_set_tmux_session_expanded(
        &mut self,
        host_id: &HostId,
        session_id: &str,
        expanded: bool,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_tmux_session_ready(host_id, session_id)? {
            return Err("验收 tmux session 已不属于当前 SSH host 快照".to_owned());
        }
        let mut current = self.tmux_panel.toggle_session_details(session_id);
        if current != expanded {
            current = self.tmux_panel.toggle_session_details(session_id);
        }
        cx.notify();
        Ok(current)
    }

    /// Rejecting the dashboard, other sections, local data, and mismatched HostIds ensures that all read operations always target the correct SSH destination.
    ///
    /// @author kongweiguang
    fn validate_acceptance_target(
        &self,
        section: OperationsSection,
        host_id: &HostId,
    ) -> Result<(), String> {
        if !self.section_selection.is_fixed() || self.section_selection.active() != section {
            return Err("验收 section 与当前固定右栏面板不一致".to_owned());
        }
        if self.host_target.as_ref() != Some(host_id)
            || !matches!(
                self.tool_rail_target.as_ref(),
                Some(ToolRailOperationTarget::Ssh { host_id: target }) if target == host_id
            )
        {
            return Err("验收 SSH 主机与当前右栏目标不一致".to_owned());
        }
        Ok(())
    }

    /// The container acceptance bridge shares the same host verification, preventing different judgments being made regarding the available target based on the lifecycle and page capture.
    ///
    /// @author kongweiguang
    pub(super) fn validate_container_host_context(&self, host_id: &HostId) -> Result<(), String> {
        match self.container_panel_context.as_ref() {
            Some(ContainerPanelContext::Host {
                host_id: Some(target),
                ..
            }) if target == host_id => Ok(()),
            Some(ContainerPanelContext::WorkspaceHost {
                host_id: target, ..
            }) if target == host_id => Ok(()),
            _ => Err("容器面板没有绑定验收 SSH 主机的 Host 上下文".to_owned()),
        }
    }
}

/// SectionPhase::Ready is set after the completion receipt releases the cancel ticket. Therefore, it also proves that the snapshot exists and there are no ongoing reads.
///
/// @author kongweiguang
fn acceptance_snapshot<'a, T>(
    state: &'a SectionState<T>,
    section_name: &str,
) -> Result<Option<&'a T>, String> {
    if let Some(error) = state.error() {
        return Err(format!("{section_name}读取失败：{error}"));
    }
    match state.phase() {
        SectionPhase::Ready => state
            .data()
            .map(Some)
            .ok_or_else(|| format!("{section_name}已标记完成但没有结果快照")),
        SectionPhase::Failed => Err(format!("{section_name}读取失败")),
        SectionPhase::NotLoaded | SectionPhase::Loading | SectionPhase::Cancelled => Ok(None),
    }
}
