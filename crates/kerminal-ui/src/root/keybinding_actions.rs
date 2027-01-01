//! Root 快捷键动作分发；只复用已有 view/entity 和 workspace reducer，不复制资源状态。
//!
//! @author kongweiguang

use gpui_kit::{Context, SharedString, Window};
use kerminal_application::{
    AppError, PublicErrorCode, preferences::ToolRailToolId, sessions::UiSessionBinding,
    workspace::WorkspaceSessionTab,
};
use kerminal_domain::{
    identity::{PaneId, TabId},
    sessions::SessionOwner,
    workspace::{PaneNavigationDirection, SplitDirection, SplitLayoutSizes, TerminalLayoutNode},
};

use crate::{
    features::{
        workspace_panes::WorkspacePaneEvent,
        workspace_tabs::{
            WorkspaceTabEvent, WorkspaceTabProjection, append_preferences_tab_projection,
            append_shared_sftp_workbench_projection,
        },
    },
    keybindings::KeybindingAction,
};

use super::{
    CenterPanel, QuitIntent, RootView, TerminalTargetRequest, terminal_input_modal_blocked,
    terminal_keyboard, workspace_render::WorkspaceRenderEvent,
};

impl RootView {
    /// 临时绘制状态改变时同步独立窗格实体并刷新活动容器；隐藏会话保活。
    ///
    /// @author kongweiguang
    pub(super) fn refresh_transient_terminal(&mut self, cx: &mut Context<Self>) {
        self.sync_all_terminal_pane_views(cx);
        if let Some((tab_id, _)) = self.active_terminal_pane()
            && let Some(render) = self.workspace_renders.get(&tab_id).cloned()
        {
            render.update(cx, |render, cx| render.invalidate_pane_contents(cx));
        }
        cx.notify();
    }

    /// 缩放只改变本窗口的运行态度量；Canvas 重绘后按新网格尺寸走已有 PTY resize 门禁。
    ///
    /// @author kongweiguang
    pub(super) fn adjust_terminal_zoom(&mut self, delta: i8, cx: &mut Context<Self>) {
        self.terminal_metrics = self.terminal_metrics.with_zoom_delta(delta);
        self.refresh_transient_terminal(cx);
    }

    /// 先取消本会话上的 Quick Select 与 Vi 复制模式，再经共享执行器原子核验同代绑定并清空终端与历史。
    /// 供快捷键、命令面板与终端右键/窗格菜单共同复用；服务侧在单把锁内验证 `UiSessionBinding`
    /// （session_id、owner、session_generation），成功后显式请求最新渲染快照以覆盖只读历史窗格，
    /// 失败、冲突或取消均使用双语文案如实反馈。
    ///
    /// @author kongweiguang
    pub(super) fn clear_scrollback_for_binding(
        &mut self,
        binding: UiSessionBinding,
        cx: &mut Context<Self>,
    ) {
        if self.terminal_view_bindings.get(&binding.session_id) != Some(&binding) {
            self.set_action_status(
                "当前终端目标已失效，无法清空历史。",
                "The terminal target is stale; scrollback was not cleared.",
                cx,
            );
            return;
        }
        self.cancel_quick_select_for_session(&binding.session_id, cx);
        self.cancel_keyboard_copy_for_session(&binding.session_id, cx);
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let callback_binding = binding.clone();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("clear_scrollback_cancelled"));
                    }
                    sessions.clear_scrollback_ui(binding).await
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                let binding_still_current = root
                    .terminal_view_bindings
                    .get(&callback_binding.session_id)
                    == Some(&callback_binding);
                match result {
                    Ok(()) => {
                        if binding_still_current {
                            match &callback_binding.owner {
                                SessionOwner::Ui { tab_id, pane_id } => {
                                    if root.workspace_runtime.pane(pane_id).is_some_and(|pane| {
                                        pane.tab_id == *tab_id
                                            && pane.session_id.as_ref()
                                                == Some(&callback_binding.session_id)
                                    }) {
                                        root.request_workspace_pane_snapshot(
                                            tab_id.clone(),
                                            pane_id.clone(),
                                            cx,
                                        );
                                    }
                                }
                                SessionOwner::Agent { agent_session_id }
                                    if root.agent_terminal_session_id.as_ref()
                                        == Some(&callback_binding.session_id)
                                        && root.selected_agent_session_id.as_ref()
                                            == Some(agent_session_id) =>
                                {
                                    root.request_agent_snapshot(cx);
                                }
                                SessionOwner::Agent { .. }
                                | SessionOwner::Mcp
                                | SessionOwner::Service { .. } => {}
                            }
                            root.refresh_transient_terminal(cx);
                        }
                    }
                    Err(error) => {
                        let code = error.public_code();
                        if binding_still_current
                            || matches!(
                                code,
                                PublicErrorCode::Cancelled | PublicErrorCode::Conflict
                            )
                        {
                            root.status = Some(clear_scrollback_error_status(code));
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// 将快捷键交给同一宿主或 reducer；TerminalPaste 还必须服从 Root 的 Quick Open 模态镜像，
    /// 而面板选择事件会先解除该镜像再显式执行粘贴，避免既漏到底层也误阻合法动作。
    ///
    /// @author kongweiguang
    pub(super) fn dispatch_keybinding_action(
        &mut self,
        action: KeybindingAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match action {
            KeybindingAction::ApplicationQuit => {
                self.request_quit(QuitIntent::Exit, cx);
            }
            KeybindingAction::WorkspaceNewWindow => {
                if self.window_coordinator.is_some() && !self.host_shutdown_requested {
                    cx.emit(super::RootViewEvent::OpenNewWindow);
                } else {
                    self.set_action_status(
                        "当前无法新建窗口。",
                        "A new window is currently unavailable.",
                        cx,
                    );
                }
            }
            KeybindingAction::WorkspaceQuickOpen => {
                self.open_quick_open(
                    crate::features::quick_open::QuickOpenMode::QuickOpen,
                    window,
                    cx,
                );
            }
            KeybindingAction::WorkspaceCommandPalette => {
                self.open_quick_open(
                    crate::features::quick_open::QuickOpenMode::CommandPalette,
                    window,
                    cx,
                );
            }
            KeybindingAction::SettingsOpen => {
                self.open_preferences_tab(window, cx);
            }
            KeybindingAction::SettingsKeybindings => {
                self.open_preferences_tab(window, cx);
                if self.preferences_tab_is_selected() {
                    self.preferences_panel
                        .update(cx, |panel, cx| panel.select_keybindings(cx));
                }
            }
            KeybindingAction::TerminalFocus => {
                self.set_center_panel(CenterPanel::Terminal, window, cx);
            }
            KeybindingAction::TerminalSearch => {
                let Some(session_id) = self.focused_terminal_session_id() else {
                    self.status = Some(crate::locale::text(
                        "当前没有可搜索的终端。",
                        "There is no focused terminal to search.",
                    ));
                    cx.notify();
                    return true;
                };
                // 同时支持运行态终端与已退出/断开的只读历史终端；open_terminal_search_for_binding 已覆盖两类目标。
                let Some(binding) = self
                    .pane_input_handlers
                    .get(&session_id)
                    .map(|registration| registration.binding.clone())
                    .or_else(|| self.terminal_view_bindings.get(&session_id).cloned())
                else {
                    self.status = Some(crate::locale::text(
                        "当前终端输入目标尚未就绪。",
                        "The focused terminal input target is not ready.",
                    ));
                    cx.notify();
                    return true;
                };
                if !self.open_terminal_search_for_binding(&binding, window, cx) {
                    self.set_action_status(
                        "终端搜索目标已失效或不可用。",
                        "The terminal search target is stale or unavailable.",
                        cx,
                    );
                }
            }
            KeybindingAction::TerminalClearScrollback => {
                let Some(binding) = self.logical_focused_terminal_view_binding(cx) else {
                    self.set_action_status(
                        "当前没有可清空历史的终端。",
                        "There is no focused terminal to clear.",
                        cx,
                    );
                    return true;
                };
                self.clear_scrollback_for_binding(binding, cx);
            }
            KeybindingAction::TerminalPaste => {
                if terminal_input_modal_blocked(false, self.quick_open_modal_open) {
                    return true;
                }
                let Some(binding) = self.logical_focused_pane_binding(cx) else {
                    self.set_action_status(
                        "当前没有可粘贴的终端输入目标。",
                        "There is no focused terminal input target for pasting.",
                        cx,
                    );
                    return true;
                };
                let Some(input_handler) = self
                    .pane_input_handlers
                    .get(&binding.session_id)
                    .filter(|registration| registration.binding == binding)
                    .map(|registration| registration.entity.clone())
                else {
                    self.set_action_status(
                        "当前终端输入目标尚未就绪。",
                        "The focused terminal input target is not ready.",
                        cx,
                    );
                    return true;
                };
                if !terminal_keyboard::paste_bound_terminal(self, &binding, input_handler, cx) {
                    self.set_action_status(
                        "当前终端输入目标已失效，剪贴板内容未能粘贴。",
                        "The focused terminal input target is stale; clipboard text was not pasted.",
                        cx,
                    );
                }
            }
            KeybindingAction::TerminalNewTab => {
                self.create_terminal_for_target(
                    TerminalTargetRequest::ProfileDefaultLocal,
                    window,
                    cx,
                );
            }
            KeybindingAction::TerminalDetachTabToNewWindow => {
                if self.focused_agent_terminal {
                    self.set_action_status(
                        "Agent 终端不能拆分所属工作区标签。",
                        "An Agent terminal cannot move the workspace tab.",
                        cx,
                    );
                    return true;
                }
                let Some(tab_id) = self.active_terminal_tab_id() else {
                    self.set_action_status(
                        "当前没有可移动的终端标签。",
                        "There is no terminal tab to move.",
                        cx,
                    );
                    return true;
                };
                self.request_window_transfer(tab_id, cx);
            }
            KeybindingAction::TerminalCloseTab => {
                if self.preferences_tab_is_selected() {
                    self.request_close_preferences_tab(window, cx);
                    return true;
                }
                if self.shared_sftp_workbench_is_selected() {
                    let tab_id = self.sftp_workbench_tab_id.clone();
                    self.request_workspace_tab_close_with_confirmation(tab_id, window, cx);
                    return true;
                }
                let Some(tab_id) = self.active_terminal_tab_id() else {
                    self.set_action_status(
                        "当前没有可关闭的终端标签。",
                        "There is no active terminal tab to close.",
                        cx,
                    );
                    return true;
                };
                self.request_workspace_tab_close_with_confirmation(tab_id, window, cx);
            }
            KeybindingAction::TerminalClosePane => {
                let Some((tab_id, pane_id)) = self.active_terminal_pane() else {
                    self.set_action_status(
                        "当前没有可关闭的终端分屏。",
                        "There is no active terminal pane to close.",
                        cx,
                    );
                    return true;
                };
                self.handle_workspace_render_event(
                    WorkspaceRenderEvent::Pane {
                        tab_id,
                        event: WorkspacePaneEvent::Close(pane_id),
                    },
                    window,
                    cx,
                );
            }
            KeybindingAction::TerminalSplitHorizontal | KeybindingAction::TerminalSplitVertical => {
                let Some((tab_id, pane_id)) = self.active_terminal_pane() else {
                    self.set_action_status(
                        "当前没有可拆分的终端分屏。",
                        "There is no active terminal pane to split.",
                        cx,
                    );
                    return true;
                };
                let direction = if action == KeybindingAction::TerminalSplitHorizontal {
                    SplitDirection::Horizontal
                } else {
                    SplitDirection::Vertical
                };
                self.handle_workspace_render_event(
                    WorkspaceRenderEvent::Pane {
                        tab_id,
                        event: WorkspacePaneEvent::Split {
                            pane_id,
                            direction,
                            before: false,
                        },
                    },
                    window,
                    cx,
                );
            }
            KeybindingAction::TerminalPreviousTab => {
                self.activate_adjacent_workspace_tab(true, window, cx);
            }
            KeybindingAction::TerminalNextTab => {
                self.activate_adjacent_workspace_tab(false, window, cx);
            }
            KeybindingAction::TerminalJumpPreviousPrompt
            | KeybindingAction::TerminalJumpNextPrompt => {
                self.jump_to_adjacent_prompt(
                    action == KeybindingAction::TerminalJumpPreviousPrompt,
                    cx,
                );
            }
            KeybindingAction::TerminalDuplicateTab => {
                self.duplicate_current_terminal(window, cx);
            }
            KeybindingAction::TerminalCopyLastCommandOutput => {
                self.copy_last_command_output(cx);
            }
            KeybindingAction::TerminalToggleCopyMode => {
                self.toggle_keyboard_copy_mode(cx);
            }
            KeybindingAction::TerminalQuickSelect => {
                self.start_quick_select(cx);
            }
            KeybindingAction::TerminalToggleSessionLog => {
                self.toggle_keyboard_session_log(window, cx);
            }
            KeybindingAction::TerminalToggleBroadcast => {
                let Some((tab_id, _)) = self.active_terminal_pane() else {
                    self.set_action_status(
                        "当前没有可同步的终端分屏。",
                        "There is no terminal pane to synchronize.",
                        cx,
                    );
                    return true;
                };
                self.handle_workspace_broadcast_bar_event(
                    crate::features::workspace_broadcast::WorkspaceBroadcastBarEvent::ToggleSync {
                        tab_id,
                    },
                    window,
                    cx,
                );
            }
            KeybindingAction::TerminalZoomIn | KeybindingAction::TerminalZoomOut => {
                let delta = if action == KeybindingAction::TerminalZoomIn {
                    1
                } else {
                    -1
                };
                self.adjust_terminal_zoom(delta, cx);
            }
            KeybindingAction::TerminalZoomReset => {
                let settings = self
                    .settings_snapshot
                    .as_ref()
                    .map(|snapshot| &snapshot.terminal)
                    .cloned()
                    .unwrap_or_default();
                let installed_fonts = window.text_system().all_font_names();
                self.terminal_metrics = crate::terminal_metrics::TerminalMetrics::from_settings(
                    &settings,
                    &installed_fonts,
                );
                self.resize_active_terminal(window, cx);
                self.refresh_transient_terminal(cx);
            }
            KeybindingAction::TerminalFocusPaneUp
            | KeybindingAction::TerminalFocusPaneDown
            | KeybindingAction::TerminalFocusPaneLeft
            | KeybindingAction::TerminalFocusPaneRight => {
                let direction = match action {
                    KeybindingAction::TerminalFocusPaneUp => PaneNavigationDirection::Up,
                    KeybindingAction::TerminalFocusPaneDown => PaneNavigationDirection::Down,
                    KeybindingAction::TerminalFocusPaneLeft => PaneNavigationDirection::Left,
                    _ => PaneNavigationDirection::Right,
                };
                self.focus_adjacent_terminal_pane(direction, window, cx);
            }
            KeybindingAction::TerminalResizePaneUp
            | KeybindingAction::TerminalResizePaneDown
            | KeybindingAction::TerminalResizePaneLeft
            | KeybindingAction::TerminalResizePaneRight => {
                let direction = match action {
                    KeybindingAction::TerminalResizePaneUp => PaneNavigationDirection::Up,
                    KeybindingAction::TerminalResizePaneDown => PaneNavigationDirection::Down,
                    KeybindingAction::TerminalResizePaneLeft => PaneNavigationDirection::Left,
                    _ => PaneNavigationDirection::Right,
                };
                self.resize_adjacent_terminal_pane(direction, window, cx);
            }
            KeybindingAction::TerminalTogglePaneZoom => {
                let Some((tab_id, pane_id)) = self.active_terminal_pane() else {
                    self.set_action_status(
                        "当前没有可放大的终端分屏。",
                        "There is no terminal pane to zoom.",
                        cx,
                    );
                    return true;
                };
                let changed = self
                    .workspace_renders
                    .get(&tab_id)
                    .cloned()
                    .is_some_and(|render| {
                        render.update(cx, |render, cx| render.toggle_pane_zoom(&pane_id, cx))
                    });
                if !changed {
                    self.set_action_status(
                        "当前分屏无法放大或还原。",
                        "This pane cannot be zoomed or restored.",
                        cx,
                    );
                }
            }
            KeybindingAction::TerminalSelectTab1
            | KeybindingAction::TerminalSelectTab2
            | KeybindingAction::TerminalSelectTab3
            | KeybindingAction::TerminalSelectTab4
            | KeybindingAction::TerminalSelectTab5
            | KeybindingAction::TerminalSelectTab6
            | KeybindingAction::TerminalSelectTab7
            | KeybindingAction::TerminalSelectTab8
            | KeybindingAction::TerminalSelectTab9 => {
                let index = match action {
                    KeybindingAction::TerminalSelectTab1 => 0,
                    KeybindingAction::TerminalSelectTab2 => 1,
                    KeybindingAction::TerminalSelectTab3 => 2,
                    KeybindingAction::TerminalSelectTab4 => 3,
                    KeybindingAction::TerminalSelectTab5 => 4,
                    KeybindingAction::TerminalSelectTab6 => 5,
                    KeybindingAction::TerminalSelectTab7 => 6,
                    KeybindingAction::TerminalSelectTab8 => 7,
                    _ => 8,
                };
                self.activate_workspace_tab_at(index, window, cx);
            }
            KeybindingAction::ToolTmux => {
                self.activate_tool_rail_panel_from_shortcut(ToolRailToolId::Tmux, window, cx);
            }
            KeybindingAction::ToolContainers => {
                self.activate_tool_rail_panel_from_shortcut(ToolRailToolId::Containers, window, cx);
            }
            KeybindingAction::ToolAgentLauncher => {
                self.activate_tool_rail_panel_from_shortcut(
                    ToolRailToolId::AgentLauncher,
                    window,
                    cx,
                );
            }
            KeybindingAction::ToolSystem => {
                self.activate_tool_rail_panel_from_shortcut(ToolRailToolId::System, window, cx);
            }
            KeybindingAction::ToolSftp => {
                self.activate_tool_rail_panel_from_shortcut(ToolRailToolId::Sftp, window, cx);
            }
            KeybindingAction::ToolPorts => {
                self.activate_tool_rail_panel_from_shortcut(ToolRailToolId::Ports, window, cx);
            }
            KeybindingAction::ToolSnippets => {
                self.activate_tool_rail_panel_from_shortcut(ToolRailToolId::Snippets, window, cx);
            }
            KeybindingAction::ToolLogs => {
                self.activate_tool_rail_panel_from_shortcut(ToolRailToolId::Logs, window, cx);
            }
        }
        true
    }

    /// 复制已就绪 pane 的实际目标；临时外部连接的 lease 不能凭主机名重建，故明确拒绝。
    ///
    /// @author kongweiguang
    fn duplicate_current_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, pane_id)) = self.active_terminal_pane() else {
            return;
        };
        let Some(pane) = self.workspace_runtime.pane(&pane_id) else {
            return;
        };
        if pane.phase != super::RuntimePanePhase::Ready {
            self.set_action_status(
                "当前终端尚未就绪，无法复制。",
                "This terminal is not ready to duplicate.",
                cx,
            );
            return;
        }
        if pane.transient || pane.external_lease.is_some() {
            self.set_action_status(
                "临时连接不能复制为新标签。",
                "A temporary connection cannot be duplicated.",
                cx,
            );
            return;
        }
        let Some(target) = pane.target.clone() else {
            return;
        };
        let request = match target {
            kerminal_domain::sessions::SessionTarget::Local(target) => {
                TerminalTargetRequest::DirectLocal { target }
            }
            other => {
                let Some(host_id) = pane.persisted.remote_host_id.clone() else {
                    self.set_action_status(
                        "当前终端缺少可复制的主机目标。",
                        "This terminal has no host target that can be duplicated.",
                        cx,
                    );
                    return;
                };
                TerminalTargetRequest::ExplicitHost {
                    host_id,
                    target: other,
                }
            }
        };
        self.create_terminal_for_target(request, window, cx);
    }

    /// 按可见 Tab 解析 reducer 中真实 Terminal；共享 SFTP 工作台显示时不能误关底层 active 终端。
    ///
    /// @author kongweiguang
    fn active_terminal_tab_id(&self) -> Option<TabId> {
        let snapshot = self.workspace_controller.as_ref()?.snapshot();
        let tab_id = self.visible_workspace_tab_id()?;
        snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == &tab_id && matches!(tab, WorkspaceSessionTab::Terminal { .. }))
            .map(|tab| tab.id().clone())
    }

    /// 只从可见 Terminal 的 layout 选取有效焦点 pane；临时文件 Tab 不借用后台 controller 的 pane 焦点。
    ///
    /// @author kongweiguang
    fn active_terminal_pane(&self) -> Option<(TabId, PaneId)> {
        let snapshot = self.workspace_controller.as_ref()?.snapshot();
        let tab_id = self.visible_workspace_tab_id()?;
        let tab = snapshot.terminal_tabs.iter().find(|tab| {
            tab.id() == &tab_id && matches!(tab, WorkspaceSessionTab::Terminal { .. })
        })?;
        let layout = tab.terminal_layout()?;
        let pane_id = snapshot
            .focused_pane_id
            .as_ref()
            .filter(|pane_id| layout.contains_pane(pane_id))
            .cloned()
            .or_else(|| layout.pane_ids().into_iter().next())?;
        Some((tab_id, pane_id))
    }

    /// 从已提交布局选择几何上相邻的分屏，再复用工作区焦点与目标同步入口。
    ///
    /// @author kongweiguang
    fn focus_adjacent_terminal_pane(
        &mut self,
        direction: PaneNavigationDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((tab_id, pane_id)) = self.active_terminal_pane() else {
            self.set_action_status(
                "当前没有可聚焦的终端分屏。",
                "There is no terminal pane to focus.",
                cx,
            );
            return;
        };
        let adjacent = self.workspace_controller.as_ref().and_then(|controller| {
            controller
                .snapshot()
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == &tab_id)
                .and_then(WorkspaceSessionTab::terminal_layout)
                .and_then(|layout| layout.adjacent_pane(&pane_id, direction))
        });
        if let Some(adjacent) = adjacent {
            self.focus_workspace_pane(tab_id, adjacent, window, cx);
        }
    }

    /// 使用领域布局计算比例，再通过既有 resize 事件提交，保留持久化与资源门禁。
    ///
    /// @author kongweiguang
    fn resize_adjacent_terminal_pane(
        &mut self,
        direction: PaneNavigationDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const RESIZE_STEP_PERCENT: f64 = 5.0;
        let Some((tab_id, pane_id)) = self.active_terminal_pane() else {
            return;
        };
        let layout = self.workspace_controller.as_ref().and_then(|controller| {
            controller
                .snapshot()
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == &tab_id)
                .and_then(WorkspaceSessionTab::terminal_layout)
                .cloned()
        });
        let Some(layout) = layout else {
            return;
        };
        match layout.adjust_pane_split_ratio(&pane_id, direction, RESIZE_STEP_PERCENT) {
            Ok(Some(adjusted)) => {
                if let Some((split_id, sizes)) = changed_split_sizes(&layout, &adjusted) {
                    self.handle_workspace_render_event(
                        WorkspaceRenderEvent::Pane {
                            tab_id: tab_id.clone(),
                            event: WorkspacePaneEvent::Resize { split_id, sizes },
                        },
                        window,
                        cx,
                    );
                    let accepted = self.workspace_controller.as_ref().and_then(|controller| {
                        controller
                            .snapshot()
                            .terminal_tabs
                            .iter()
                            .find(|tab| tab.id() == &tab_id)
                            .and_then(WorkspaceSessionTab::terminal_layout)
                    }) == Some(&adjusted);
                    if accepted && let Some(render) = self.workspace_renders.get(&tab_id).cloned() {
                        render.update(cx, |render, cx| render.reset_resizable_after_keyboard(cx));
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                self.status = Some(error.to_string().into());
                cx.notify();
            }
        }
    }

    /// 标签编号使用标签栏同一投影顺序，临时标签（SFTP 工作台与设置）沿用统一激活门禁。
    ///
    /// @author kongweiguang
    fn activate_workspace_tab_at(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut projections = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.tab_projections())
            .unwrap_or_default();
        if self.sftp_workbench_tab_open {
            append_shared_sftp_workbench_projection(
                &mut projections,
                &self.sftp_workbench_tab_id,
                self.shared_sftp_workbench_is_selected(),
            );
        }
        if self.preferences_tab_open {
            append_preferences_tab_projection(
                &mut projections,
                &self.preferences_tab_id,
                self.preferences_tab_is_selected(),
            );
        }
        let Some(projection) = projections.get(index) else {
            return;
        };
        let tab_id = projection.id.clone();
        if self.visible_workspace_tab_id().as_ref() == Some(&tab_id) {
            return;
        }
        let temporary = projection.kind.is_transient();
        if self.handle_workspace_tab_event(&WorkspaceTabEvent::Activate(tab_id.clone()), window, cx)
            && !temporary
        {
            self.activate_workspace_tab(&tab_id, window, cx);
        }
    }

    /// 按标签栏实际投影顺序环绕切换，保留折叠组成员与临时标签（SFTP 工作台/设置）的可见身份语义。
    /// Controller 负责持久标签顺序，Root 追加当前打开的临时标签；临时项经现有事件路由激活，
    /// 持久项仅在 reducer 接受后同步 Root 可见页，单项循环不重复触发焦点或资源副作用。
    ///
    /// @author kongweiguang
    fn activate_adjacent_workspace_tab(
        &mut self,
        previous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_controller.is_none()
            && !self.sftp_workbench_tab_open
            && !self.preferences_tab_open
        {
            self.set_action_status("工作区尚未加载。", "The workspace has not loaded yet.", cx);
            return;
        }
        let mut projections = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.tab_projections())
            .unwrap_or_default();
        if self.sftp_workbench_tab_open {
            append_shared_sftp_workbench_projection(
                &mut projections,
                &self.sftp_workbench_tab_id,
                self.shared_sftp_workbench_is_selected(),
            );
        }
        if self.preferences_tab_open {
            append_preferences_tab_projection(
                &mut projections,
                &self.preferences_tab_id,
                self.preferences_tab_is_selected(),
            );
        }
        let active_tab_id = self.visible_workspace_tab_id();
        let Some(tab_id) =
            adjacent_workspace_tab_id(&projections, active_tab_id.as_ref(), previous)
        else {
            self.set_action_status(
                "工作区中没有可切换的标签。",
                "There are no workspace tabs to switch to.",
                cx,
            );
            return;
        };
        if active_tab_id.as_ref() == Some(&tab_id) {
            return;
        }

        let is_transient = projections
            .iter()
            .any(|projection| projection.id == tab_id && projection.kind.is_transient());
        let activation_accepted = self.handle_workspace_tab_event(
            &WorkspaceTabEvent::Activate(tab_id.clone()),
            window,
            cx,
        );
        if activation_accepted && !is_transient {
            self.activate_workspace_tab(&tab_id, window, cx);
        }
    }

    /// 缺少服务或工作区时给出双语可见状态，动作仍视为已处理以免按键落入 PTY。
    pub(super) fn set_action_status(
        &mut self,
        zh_cn: &'static str,
        en_us: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(crate::locale::text(zh_cn, en_us));
        cx.notify();
    }
}

/// 将清空终端历史服务错误码映射为双语状态文案，避免底层内部错误或单语消息直接暴露到界面。
///
/// @author kongweiguang
fn clear_scrollback_error_status(code: PublicErrorCode) -> SharedString {
    match code {
        PublicErrorCode::Cancelled => crate::locale::text(
            "清空终端历史已取消。",
            "Clearing terminal scrollback was cancelled.",
        ),
        PublicErrorCode::Conflict => crate::locale::text(
            "当前终端已重连或目标已失效，未清空历史。",
            "The terminal reconnected or became stale; scrollback was not cleared.",
        ),
        PublicErrorCode::NotFound => crate::locale::text(
            "当前终端会话已关闭，无法清空历史。",
            "The terminal session is closed; scrollback could not be cleared.",
        ),
        PublicErrorCode::Unsupported => crate::locale::text(
            "当前终端会话不支持清空历史。",
            "Clearing scrollback is not supported for this terminal session.",
        ),
        _ => crate::locale::text("清空终端历史失败。", "Failed to clear terminal scrollback."),
    }
}

/// 领域操作只改变一处 split；提取精确的 ID 和权重以复用既有 reducer。
///
/// @author kongweiguang
fn changed_split_sizes(
    before: &TerminalLayoutNode,
    after: &TerminalLayoutNode,
) -> Option<(String, SplitLayoutSizes)> {
    match (before, after) {
        (
            TerminalLayoutNode::Split {
                id,
                children,
                sizes,
                ..
            },
            TerminalLayoutNode::Split {
                id: next_id,
                children: next_children,
                sizes: next_sizes,
                ..
            },
        ) if id == next_id => {
            if sizes != next_sizes {
                return next_sizes.clone().map(|sizes| (id.clone(), sizes));
            }
            children
                .iter()
                .zip(next_children)
                .find_map(|(left, right)| changed_split_sizes(left, right))
        }
        _ => None,
    }
}

/// 只依据 Root 提供的 UI 投影选择相邻身份；空集合返回 None，无活动项时从首/末项进入。
/// 折叠组成员仍保留在 projection 中，因而活动成员即使暂时不可见也能按其真实顺序继续循环。
///
/// @author kongweiguang
fn adjacent_workspace_tab_id(
    projections: &[WorkspaceTabProjection],
    active_tab_id: Option<&TabId>,
    previous: bool,
) -> Option<TabId> {
    let count = projections.len();
    if count == 0 {
        return None;
    }

    let current_index = active_tab_id.and_then(|active| {
        projections
            .iter()
            .position(|projection| &projection.id == active)
    });
    let next_index = match (current_index, previous) {
        (Some(0), true) => count - 1,
        (Some(index), true) => index - 1,
        (Some(index), false) if index == count - 1 => 0,
        (Some(index), false) => index + 1,
        (None, true) => count - 1,
        (None, false) => 0,
    };

    Some(projections[next_index].id.clone())
}

#[cfg(test)]
#[path = "../../tests/unit/root_keybinding_actions.rs"]
mod tests;
