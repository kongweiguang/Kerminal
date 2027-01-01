//! 中央工作区面板切换、设置标签生命周期与共享 SFTP 工作台导航模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 显式端点由统一导航登记，已有文件复用顶栏和编辑缓冲；临时连接必须走携带 lease 的入口。
    ///
    /// @author kongweiguang
    pub fn open_file_endpoint(
        &mut self,
        endpoint: FileEndpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file_endpoint_with_lease(endpoint, None, window, cx);
    }

    /// 显式折叠只持久化折叠意图；临时抽屉不走此入口，尺寸仍来自先前用户拖动而非窄窗测量。
    ///
    /// @author kongweiguang
    /// 标题栏和主机栏共用显式折叠入口；重复收起不反向展开，也不丢失用户先前拖动宽度。
    ///
    /// @author kongweiguang
    pub(super) fn set_host_sidebar_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        if self.host_sidebar_collapsed == collapsed {
            return;
        }
        let was_collapsed = self.host_sidebar_collapsed;
        if !was_collapsed {
            let sidebar_width = self
                .workbench_sidebar_resizable_state
                .read(cx)
                .sizes()
                .first()
                .copied();
            self.workbench_sidebar_restore_width = sidebar_width;
        }
        if !self.right_dock_collapsed && !self.workbench_dock_restore_pending {
            let dock_width = self
                .workbench_dock_resizable_state
                .read(cx)
                .sizes()
                .get(1)
                .copied();
            self.workbench_dock_restore_width = dock_width;
        }

        self.host_sidebar_collapsed = collapsed;
        self.workbench_sidebar_restore_pending =
            !self.host_sidebar_collapsed && self.workbench_sidebar_restore_width.is_some();
        self.workbench_dock_restore_pending = self.workbench_dock_restore_width.is_some();
        self.workbench_layout_restore_generation =
            self.workbench_layout_restore_generation.wrapping_add(1);
        if self.window_role == WindowRole::Primary {
            let mut layout = self.current_workbench_layout_intent();
            layout.host_sidebar_collapsed = self.host_sidebar_collapsed;
            self.request_workbench_layout_intent(layout, cx);
        } else {
            self.secondary_workbench_layout_customized = true;
        }
        cx.notify();
    }

    /// 离开当前文件视图时只撤销其未提交批次，后台已受理传输与其他标签互不影响。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_visible_transfer_preparation(&mut self, cx: &mut Context<Self>) {
        if self.center_panel != CenterPanel::Files {
            return;
        }
        let pane = match &self.files_workspace_selection {
            workspace_files::FilesWorkspaceSelection::Workbench => self.files_pane.clone(),
            workspace_files::FilesWorkspaceSelection::TransferTab(tab_id) => {
                self.workspace_files.files_pane(tab_id)
            }
        };
        if let Some(pane) = pane {
            pane.update(cx, |pane, cx| pane.cancel_transfer_preparation(cx));
        }
    }

    /// 切换正文只清理旧焦点；Files 仅在共享来源已选中时投影临时工作台，独立传输保留自己的 TabId。
    /// 模态草稿打开时保留底层页面，不重定向左栏主机或终端工具目标。
    ///
    /// @author kongweiguang
    pub(super) fn set_center_panel(
        &mut self,
        panel: CenterPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.group_rename_return_surface = None;
        // 设置页作为单例临时工作区标签承载，统一走 open_preferences_tab 维护标签投影与焦点交接。
        if panel == CenterPanel::Preferences {
            self.open_preferences_tab(window, cx);
            return;
        }
        if self.connections_modal_is_active() {
            return;
        }
        if panel == CenterPanel::Commands {
            self.release_snippets_tool_rail(window, cx);
        }
        if panel != CenterPanel::Files {
            self.cancel_visible_transfer_preparation(cx);
        }
        self.cancel_file_sftp_selections(cx);
        self.cancel_plugin_host_open();
        self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        if panel == CenterPanel::Files
            && self.files_workspace_selection == workspace_files::FilesWorkspaceSelection::Workbench
        {
            self.sftp_workbench_tab_open = true;
        }
        if panel != CenterPanel::Terminal || self.center_panel != panel {
            self.clear_pending_pane_focus();
        }
        if self.center_panel != panel {
            self.clear_keybinding_chord();
            self.pending_key_commits.clear();
            self.set_reported_focus_session(None, cx);
        }
        if panel != CenterPanel::Agents {
            self.focused_agent_terminal = false;
        }
        self.center_panel = panel;
        self.refresh_commands_session(cx);
        self.refresh_workspace_views(cx);
        if panel == CenterPanel::Terminal {
            if let Some(tab_id) = self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.snapshot().active_tab_id.clone())
            {
                let pane_id = self.workspace_controller.as_ref().and_then(|controller| {
                    let snapshot = controller.snapshot();
                    let active = snapshot
                        .terminal_tabs
                        .iter()
                        .find(|tab| tab.id() == &tab_id)?;
                    let layout = active.terminal_layout()?;
                    snapshot
                        .focused_pane_id
                        .as_ref()
                        .filter(|pane_id| layout.contains_pane(pane_id))
                        .cloned()
                        .or_else(|| layout.pane_ids().into_iter().next())
                });
                if let Some(pane_id) = pane_id {
                    self.request_workspace_pane_focus(tab_id.clone(), pane_id.clone(), window, cx);
                    self.request_workspace_pane_snapshot(tab_id, pane_id, cx);
                } else {
                    self.clear_pending_pane_focus();
                    self.set_reported_focus_session(None, cx);
                }
            } else {
                self.clear_pending_pane_focus();
                self.set_reported_focus_session(None, cx);
                // 空工作区没有 pane 子焦点；将快捷键焦点留在 Workspace scope，而不抢占编辑器或现存终端。
                window.focus(&self.focus_handle, cx);
            }
        } else if panel == CenterPanel::Agents {
            let session_id = self.agent_terminal_session_id.clone();
            let input_handler = session_id.as_ref().and_then(|session_id| {
                let agent_session_id = self.selected_agent_session_id.clone()?;
                self.ensure_pane_input_handler(
                    session_id.clone(),
                    SessionOwner::Agent { agent_session_id },
                    cx,
                )
            });
            if let Some(input_handler) = input_handler {
                let focus_handle = input_handler.read(cx).focus_handle();
                self.focused_agent_terminal = true;
                window.focus(&focus_handle, cx);
            }
            self.set_reported_focus_session(session_id, cx);
            self.request_agent_snapshot(cx);
        }
        if panel == CenterPanel::Terminal {
            self.request_visible_workspace_snapshots(cx);
        }
        self.refresh_proxy_panel(cx);
        self.refresh_active_suggestion_context(cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        cx.notify();
    }

    /// 单例设置标签只有实际显示设置页时才占用顶栏与工具栏选中态。
    ///
    /// @author kongweiguang
    pub(super) fn preferences_tab_is_selected(&self) -> bool {
        self.preferences_tab_open && self.center_panel == CenterPanel::Preferences
    }

    /// 主机编辑模态被挂起以查看设置页（如 Profile 管理）期间不阻塞设置交互与快捷键。
    ///
    /// @author kongweiguang
    pub(super) fn connections_modal_is_active(&self) -> bool {
        self.connections_modal_open && !self.connections_modal_suspended_for_preferences
    }

    /// 将当前窗口已注册的外部插件工具元数据同步给设置面板，供工具栏配置页渲染名称、说明与图标。
    ///
    /// @author kongweiguang
    pub(super) fn sync_registered_plugin_tools_to_preferences(&self, cx: &mut Context<Self>) {
        let tools = registered_plugin_tool_presentations(&self.plugin_tools);
        self.preferences_panel.update(cx, |panel, cx| {
            panel.set_registered_plugin_tools(tools, cx);
        });
    }

    /// 临时工作台只有实际显示共享 Files pane 时才占用顶栏选中态。
    ///
    /// @author kongweiguang
    pub(super) fn shared_sftp_workbench_is_selected(&self) -> bool {
        self.sftp_workbench_tab_open
            && self.center_panel == CenterPanel::Files
            && self.files_workspace_selection == workspace_files::FilesWorkspaceSelection::Workbench
    }

    /// 成功导航后的抽屉卸载共用焦点交接；上层模态或已移动的焦点不受影响。
    /// Agent 抽屉同步撤销搜索定位，但各工具的打开顺序和宽窗停靠继续保留。
    ///
    /// @author kongweiguang
    pub(super) fn close_compact_drawer_for_center_navigation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.compact_host_drawer_open && !self.compact_tool_drawer_open {
            return;
        }
        if self.compact_tool_drawer_open
            && self.tool_rail_rendered_compact.1 == Some(ToolRailToolId::AgentLauncher)
        {
            self.reconcile_agent_search_visibility(false, cx);
        }
        let focus_workspace = self
            .compact_drawer_focus_handle
            .contains_focused(window, cx)
            && !self.tool_panel_overlay_focus_is_blocked(window, cx);
        self.compact_host_drawer_open = false;
        self.compact_tool_drawer_open = false;
        self.compact_drawer_return_focus = None;
        if focus_workspace {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    /// 共享文件工作台的所有入口共用展示与窄窗抽屉交接；失败或宽窗布局保留原状态。
    /// 独立 SFTP 传输标签仍由其持久 TabId 单独激活，已移动的焦点和上层模态不被抢占。
    ///
    /// @author kongweiguang
    pub(super) fn open_shared_sftp_workbench(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.files_pane.is_none() {
            self.status = Some(crate::locale::text(
                "文件服务尚未配置，无法打开 SFTP 工作台。",
                "File services are unavailable, so the SFTP workbench cannot be opened.",
            ));
            cx.notify();
            return false;
        }
        if self.connections_modal_is_active() {
            return false;
        }
        // 显式重新进入工作台会撤销旧批次的延迟关闭，避免后续无关 ACK 收起刚打开的视图。
        self.sftp_workbench_close_after_batch = None;
        if self.files_workspace_selection != workspace_files::FilesWorkspaceSelection::Workbench {
            self.cancel_visible_transfer_preparation(cx);
        }
        self.files_workspace_selection = workspace_files::FilesWorkspaceSelection::Workbench;
        self.sftp_workbench_tab_open = true;
        self.clear_pending_pane_focus();
        self.set_reported_focus_session(None, cx);
        self.set_center_panel(CenterPanel::Files, window, cx);
        if self.compact_host_drawer_open || self.compact_tool_drawer_open {
            if self.tool_rail_rendered_compact.0 && self.tool_rail_rendered_compact.1.is_some() {
                let active_tab_id = self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.snapshot().active_tab_id.clone());
                self.tool_rail_state
                    .hide_compact_drawer_for_tab(active_tab_id.as_ref());
            }
            self.close_compact_drawer_for_center_navigation(window, cx);
        }
        true
    }

    /// 顶栏快捷键和关闭确认共用可见 Tab 身份，避免临时工作台/设置标签借用 controller 的后台 active。
    ///
    /// @author kongweiguang
    pub(super) fn visible_workspace_tab_id(&self) -> Option<TabId> {
        if self.preferences_tab_is_selected() {
            return Some(self.preferences_tab_id.clone());
        }
        if self.shared_sftp_workbench_is_selected() {
            return Some(self.sftp_workbench_tab_id.clone());
        }
        self.workspace_controller
            .as_ref()?
            .snapshot()
            .active_tab_id
            .clone()
    }

    /// 让设置面板常驻于 RootView，保存与关闭确认状态不会因切换终端而丢失。
    ///
    /// @author kongweiguang
    pub(super) fn open_preferences(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_preferences_tab(window, cx);
    }

    /// 返回当前生效的 `settings.open` 与 `application.quit` 单键 GPUI 快捷键，
    /// 供 macOS 原生菜单栏按用户配置动态刷新 `⌘,` / `⌘Q` 提示，并在用户清空或改键后不劫持旧按键。
    ///
    /// @author kongweiguang
    pub fn macos_menu_keybindings(&self) -> (Option<String>, Option<String>) {
        (
            self.keybinding_runtime
                .single_stroke_binding(crate::keybindings::KeybindingAction::SettingsOpen),
            self.keybinding_runtime
                .single_stroke_binding(crate::keybindings::KeybindingAction::ApplicationQuit),
        )
    }

    /// 打开并激活当前窗口的单例设置临时标签；若已打开仅切回激活态，不丢失用户当前分类或滚动位置。
    ///
    /// 供工作区快捷键、工具栏与 macOS 原生应用菜单共享；主机编辑模态处于激活态（未挂起）时
    /// 不越过模态抢占设置；收起窄窗抽屉并下一帧聚焦设置页首控件。
    ///
    /// @author kongweiguang
    pub fn open_preferences_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connections_modal_is_active() {
            return;
        }
        // 显式打开或激活设置标签会撤销旧批量关闭对设置标签的延迟收起。
        self.preferences_close_after_batch = None;
        if self.center_panel != CenterPanel::Preferences {
            self.preferences_return_to_sftp_workbench = self.shared_sftp_workbench_is_selected();
        }
        let was_open = self.preferences_tab_open;
        if !was_open {
            self.preferences_panel
                .update(cx, |panel, cx| panel.begin_modal_session(window, cx));
        }
        self.sync_registered_plugin_tools_to_preferences(cx);
        self.cancel_visible_transfer_preparation(cx);
        self.cancel_file_sftp_selections(cx);
        self.cancel_plugin_host_open();
        self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        self.clear_pending_pane_focus();
        self.clear_keybinding_chord();
        self.pending_key_commits.clear();
        self.focused_agent_terminal = false;
        self.set_reported_focus_session(None, cx);
        self.preferences_tab_open = true;
        self.preferences_tab_generation = self.preferences_tab_generation.wrapping_add(1);
        self.center_panel = CenterPanel::Preferences;
        self.refresh_commands_session(cx);
        self.refresh_workspace_views(cx);
        self.refresh_proxy_panel(cx);
        self.refresh_active_suggestion_context(cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        if self.compact_host_drawer_open || self.compact_tool_drawer_open {
            if self.tool_rail_rendered_compact.0 && self.tool_rail_rendered_compact.1.is_some() {
                let active_tab_id = self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.snapshot().active_tab_id.clone());
                self.tool_rail_state
                    .hide_compact_drawer_for_tab(active_tab_id.as_ref());
            }
            self.close_compact_drawer_for_center_navigation(window, cx);
        }
        cx.notify();

        let generation = self.preferences_tab_generation;
        let root_entity = cx.entity();
        let preferences_panel = self.preferences_panel.clone();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.preferences_tab_is_selected()
                    || root.preferences_tab_generation != generation
                    || window.has_active_prompt()
                {
                    return;
                }
                preferences_panel.update(cx, |panel, cx| {
                    panel.focus_initial_control(window, cx);
                });
            });
        });
    }

    /// 经脏稿守卫请求关闭设置标签；若产生未保存确认卡且当前不在设置标签，则自动切回设置展示确认卡。
    ///
    /// @author kongweiguang
    pub(super) fn request_close_preferences_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.preferences_tab_open {
            return;
        }
        self.preferences_panel
            .update(cx, |panel, cx| panel.request_close(cx));
        if self.preferences_tab_open
            && !self.preferences_tab_is_selected()
            && self.preferences_panel.read(cx).has_leave_confirmation()
        {
            self.open_preferences_tab(window, cx);
        }
    }

    /// 关闭当前激活的设置标签后恢复离开前的中心面板：优先回到之前展示的共享 SFTP 工作台，
    /// 否则按活动持久 Tab 类型还原 `Terminal`/`Editor`/`Files`/`Contributed`，缺省回退空白终端。
    ///
    /// @author kongweiguang
    pub(super) fn restore_center_panel_after_preferences_close(
        &mut self,
        return_to_sftp_workbench: bool,
        request_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if return_to_sftp_workbench && self.sftp_workbench_tab_open && self.files_pane.is_some() {
            self.files_workspace_selection = workspace_files::FilesWorkspaceSelection::Workbench;
            self.set_center_panel(CenterPanel::Files, window, cx);
            return;
        }
        let fallback_tab_id = self.workspace_controller.as_ref().and_then(|controller| {
            let snapshot = controller.snapshot();
            let active_tab_id = snapshot.active_tab_id.as_ref()?;
            snapshot
                .terminal_tabs
                .iter()
                .any(|tab| tab.id() == active_tab_id)
                .then(|| active_tab_id.clone())
        });
        if let Some(tab_id) = fallback_tab_id {
            self.activate_workspace_tab_surface(&tab_id, request_focus, window, cx);
        } else if self.sftp_workbench_tab_open && self.files_pane.is_some() {
            self.files_workspace_selection = workspace_files::FilesWorkspaceSelection::Workbench;
            self.set_center_panel(CenterPanel::Files, window, cx);
        } else {
            self.set_center_panel(CenterPanel::Terminal, window, cx);
        }
    }

    /// 通过原 dirty-close gate 后 flush 布局队列并收起设置标签；若因主机编辑跳转而挂起则恢复主机弹框。
    ///
    /// @author kongweiguang
    pub(super) fn close_preferences_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.preferences_tab_open {
            return;
        }
        self.preferences_panel.update(cx, |panel, cx| {
            panel.flush_pending_workbench_layout(cx);
            panel.set_return_to_host_editor(false, cx);
        });
        let was_selected = self.preferences_tab_is_selected();
        let return_to_sftp_workbench =
            std::mem::take(&mut self.preferences_return_to_sftp_workbench);
        self.preferences_tab_open = false;
        self.preferences_close_after_batch = None;
        self.preferences_tab_generation = self.preferences_tab_generation.wrapping_add(1);
        let resume_connections_modal =
            std::mem::take(&mut self.connections_modal_suspended_for_preferences);
        let generation = self.preferences_tab_generation;

        if resume_connections_modal && self.connections_modal_open {
            if was_selected {
                self.restore_center_panel_after_preferences_close(
                    return_to_sftp_workbench,
                    false,
                    window,
                    cx,
                );
            }
            self.clear_pending_pane_focus();
            self.refresh_workspace_views(cx);
            let modal = self.connections_modal_focus_handle.clone();
            window.focus(&modal, cx);
            self.focus_connection_editor(window, cx);
            cx.notify();
            return;
        }

        if was_selected {
            self.restore_center_panel_after_preferences_close(
                return_to_sftp_workbench,
                true,
                window,
                cx,
            );
        }
        self.refresh_workspace_views(cx);
        self.maybe_close_empty_secondary(cx);
        cx.notify();

        if self.custom_agent_manager.is_some()
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
        {
            let root_entity = cx.entity();
            window.on_next_frame(move |window, app| {
                root_entity.update(app, |root, cx| {
                    if root.preferences_tab_generation != generation || window.has_active_prompt() {
                        return;
                    }
                    if let Some(manager) = root.custom_agent_manager.clone() {
                        let focus = manager.read(cx).focus_handle(cx);
                        window.focus(&focus, cx);
                        manager.update(cx, |manager, cx| manager.request_readback_from_root(cx));
                    } else if root.connection_prompt_modal_open {
                        root.focus_connection_prompt(window, cx);
                    } else if root.root_confirmation_owner.is_some() {
                        root.focus_root_confirmation(window, cx);
                    }
                });
            });
        }
    }
}
