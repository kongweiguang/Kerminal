//! Root 对 Quick Open 与命令面板的精确导航和输入提交协调。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use gpui_kit::{Context, FocusHandle, Window, component::WindowExt as _};
use kerminal_application::{
    preferences::ToolRailToolId,
    sessions::{
        TerminalCommandAvailability, UiInputProjection, UiSessionBinding, UiTerminalInputRequest,
    },
    workspace::WorkspaceSessionTab,
};
use kerminal_domain::{
    identity::{PaneId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::input::TerminalInputEvent;

use crate::features::quick_open::{
    QuickOpenEvent, QuickOpenMode, QuickOpenOpenContext, QuickOpenPluginCommand,
    QuickOpenSelection, QuickOpenTerminalTarget,
};

use super::{CenterPanel, RootView, SessionCommand, terminal_keyboard};

impl RootView {
    /// 检查是否存在 Quick Open 以外的活动模态、系统弹框或选择器，避免双层遮罩争抢焦点陷阱。
    /// 仅 Quick Open 自身已打开时仍允许保留返回焦点并切换模式，但其它模态可见时一律拦截打开。
    ///
    /// @author kongweiguang
    fn quick_open_blocked_by_other_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        window.has_active_dialog(cx)
            || window.has_active_prompt()
            || self.pending_quit_intent.is_some()
            || self.quit_ready_intent.is_some()
            || self.preferences_modal_open
            || self.connections_modal_open
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
            || self.snippet_editor_modal_open
            || self.custom_agent_manager.is_some()
            || self
                .tool_rail_customizer
                .as_ref()
                .is_some_and(|dialog| dialog.read(cx).is_open())
            || self.split_target_picker.read(cx).is_open()
            || self
                .workspace_tabs_view
                .read(cx)
                .is_create_target_picker_open()
    }

    /// 打开时固定 workspace 快照和当前可信 prompt binding，并镜像模态状态以隔离底层输入。
    /// 输入门禁只读 Root 的镜像，不能在 Command 回调持有子实体时反向借用面板。
    /// 非终端发起焦点单独捕获；终端继续用 binding 恢复，避免绕过重连代次校验。
    ///
    /// @author kongweiguang
    pub(super) fn open_quick_open(
        &mut self,
        mode: QuickOpenMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quick_open_blocked_by_other_modal(window, cx) {
            return;
        }
        let Some(view) = self.quick_open_view.clone() else {
            self.set_quick_open_status("快速打开面板尚未装配。", "Quick Open is unavailable.", cx);
            return;
        };
        if !self.quick_open_modal_open {
            self.quick_open_return_focus = window.focused(cx).filter(|focus| {
                !self
                    .pane_input_handlers
                    .values()
                    .any(|registration| registration.entity.read(cx).focus_handle() == *focus)
            });
        }
        let context = self.quick_open_open_context();
        view.update(cx, |view, cx| view.open(mode, context, window, cx));
        self.quick_open_modal_open = true;
    }

    /// 校验打开面板时捕获的终端绑定是否对应当前活动终端，兼顾运行态与已退出只读历史终端。
    ///
    /// @author kongweiguang
    fn quick_open_terminal_binding_is_active(&self, binding: &UiSessionBinding) -> bool {
        if self
            .pane_input_handlers
            .get(&binding.session_id)
            .is_some_and(|registration| registration.binding == *binding)
        {
            return match &binding.owner {
                SessionOwner::Ui { .. } => self.is_active_suggestion_binding(binding),
                SessionOwner::Agent { agent_session_id } => {
                    self.focused_agent_terminal
                        && self.selected_agent_session_id.as_ref() == Some(agent_session_id)
                        && self.agent_terminal_session_id.as_ref() == Some(&binding.session_id)
                }
                SessionOwner::Mcp | SessionOwner::Service { .. } => false,
            };
        }
        if self.terminal_snapshot_for_binding(binding).is_none() {
            return false;
        }
        match &binding.owner {
            SessionOwner::Ui { tab_id, pane_id } => {
                !self.focused_agent_terminal
                    && self
                        .workspace_controller
                        .as_ref()
                        .is_some_and(|controller| {
                            let snapshot = controller.snapshot();
                            snapshot.active_tab_id.as_ref() == Some(tab_id)
                                && snapshot.focused_pane_id.as_ref() == Some(pane_id)
                        })
            }
            SessionOwner::Agent { agent_session_id } => {
                self.focused_agent_terminal
                    && self.selected_agent_session_id.as_ref() == Some(agent_session_id)
                    && self.agent_terminal_session_id.as_ref() == Some(&binding.session_id)
            }
            SessionOwner::Mcp | SessionOwner::Service { .. } => false,
        }
    }

    /// 从当前 reducer/runtime 独立捕获动作 binding 和 clean-prompt 上下文，插件命令也固定此刻的安全目标。
    /// 已退出/断开的只读历史终端也会回退读取 `terminal_view_bindings`，以便命令面板执行搜索与清空历史。
    ///
    /// @author kongweiguang
    fn quick_open_open_context(&self) -> QuickOpenOpenContext {
        let workspace = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().clone());
        let terminal_binding = self.focused_terminal_session_id().and_then(|session_id| {
            let binding = self
                .pane_input_handlers
                .get(&session_id)
                .map(|registration| registration.binding.clone())
                .or_else(|| self.terminal_view_bindings.get(&session_id).cloned())?;
            (binding.session_id == session_id
                && self.quick_open_terminal_binding_is_active(&binding))
            .then_some(binding)
        });
        let terminal = terminal_binding.as_ref().and_then(|binding| {
            let context = self.suggestion_context_for_binding(binding)?;
            (context.prompt_line_empty
                && context.session_id == binding.session_id
                && context.owner == binding.owner
                && context.session_generation == binding.session_generation)
                .then_some(QuickOpenTerminalTarget {
                    binding: binding.clone(),
                    context,
                })
        });
        let disabled_tools = self.quick_open_disabled_tools();
        let action_shortcuts = crate::keybindings::effective_runtime_shortcuts(
            self.settings_snapshot
                .as_ref()
                .map(|settings| settings.keybindings.as_slice())
                .unwrap_or(&[]),
            crate::keybindings::KeybindingPlatform::current(),
        );
        QuickOpenOpenContext {
            workspace,
            terminal,
            terminal_binding,
            disabled_tools,
            action_shortcuts,
            plugin_commands: {
                let context = self.capture_plugin_command_context();
                super::plugin_commands::plugin_commands(
                    &self.services.external_plugins,
                    super::plugin_commands::plugin_command_locale(),
                )
                .into_iter()
                .map(|command| QuickOpenPluginCommand {
                    plugin: command.id.plugin,
                    command: command.id.command,
                    title: command.title,
                    tab: context.tab.clone(),
                    host: context.host.clone(),
                })
                .collect()
            },
        }
    }

    /// 命令面板打开时从冻结插件目录导出禁用工具身份，供动作映射隐藏入口。
    /// 复用右栏的集中门禁，SSH 依赖导致的隐藏（tmux、容器、端口、服务器信息）与图标、
    /// 快捷键保持一致；搜索实体只接收纯身份集合，不持有目录或运行时。
    /// 片段/工作流内容由 commands 单元门禁、历史由 logs 单元门禁，
    /// 两者显式并入同一集合，让查询和后续选择只读这一份冻结启用视图；
    /// 空目录代表离线测试未装配插件服务，两个判定都按启用处理。
    ///
    /// @author kongweiguang
    fn quick_open_disabled_tools(&self) -> BTreeSet<ToolRailToolId> {
        let mut disabled = super::tool_panels::disabled_tool_rail_tools(&self.services.plugins);
        if !super::tool_panels::commands_content_enabled(&self.services.plugins) {
            disabled.insert(ToolRailToolId::Snippets);
        }
        if !super::tool_panels::tool_rail_tool_enabled(&self.services.plugins, ToolRailToolId::Logs)
        {
            disabled.insert(ToolRailToolId::Logs);
        }
        disabled
    }

    /// 将 typed 选择还原为现有操作；终端动作沿用打开面板时捕获的 binding，禁止失效后转投。
    /// 事件在实体更新结束后处理；若面板已重开，旧关闭事件不能解除新一轮模态门禁。
    /// 先恢复有效发起焦点再派发选择，目标失效或只更新列表选择时也不会遗留隐藏输入焦点。
    ///
    /// @author kongweiguang
    pub(super) fn handle_quick_open_event(
        &mut self,
        event: &QuickOpenEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .quick_open_view
            .as_ref()
            .is_some_and(|view| view.read(cx).is_open())
        {
            return;
        }
        self.quick_open_modal_open = false;
        // 模态面板接收按键释放；归还原焦点前清除终端旧记录，避免下一次长按误用旧手势。
        self.clear_keybinding_chord();
        let return_focus = self.quick_open_return_focus.take();
        let binding = match event {
            QuickOpenEvent::Dismissed { origin_binding } => origin_binding.as_ref(),
            QuickOpenEvent::Selected {
                terminal_binding, ..
            } => terminal_binding.as_ref(),
        };
        self.restore_quick_open_focus_or_root(return_focus.as_ref(), binding, window, cx);
        match event {
            QuickOpenEvent::Dismissed { .. } => {}
            QuickOpenEvent::Selected {
                selection,
                origin,
                terminal_binding,
            } => match selection {
                QuickOpenSelection::PluginCommand(command) => {
                    self.run_plugin_command(
                        super::plugin_commands::PluginCommandInvocation {
                            id: super::plugin_commands::PluginCommandId {
                                plugin: command.plugin.clone(),
                                command: command.command.clone(),
                            },
                            context: super::plugin_commands::PluginCommandContext {
                                tab: command.tab.clone(),
                                host: command.host.clone(),
                            },
                        },
                        cx,
                    );
                }
                QuickOpenSelection::Extensions => {
                    // 扩展页已收回设置弹框：命令面板入口必须定位到弹框内的扩展分类。
                    self.open_preferences_modal(window, cx);
                    if !self.preferences_modal_open {
                        self.status = Some(crate::locale::text(
                            "请先关闭当前对话框，再打开扩展设置。",
                            "Close the current dialog before opening extension settings.",
                        ));
                        cx.notify();
                        return;
                    }
                    self.preferences_panel
                        .update(cx, |panel, cx| panel.open_extensions_section(window, cx));
                }
                QuickOpenSelection::Action(action) => {
                    if *action == crate::keybindings::KeybindingAction::TerminalSearch {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        if !self.open_terminal_search_for_binding(binding, window, cx) {
                            self.set_quick_open_status(
                                "原终端目标已关闭或重连，未切换到其它终端。",
                                "The captured terminal closed or reconnected; no other terminal was selected.",
                                cx,
                            );
                        }
                    } else if *action == crate::keybindings::KeybindingAction::TerminalPaste {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        if !self.restore_quick_open_focus(binding, window, cx) {
                            self.set_quick_open_status(
                                "原终端目标已关闭或重连，未切换到其它终端。",
                                "The captured terminal closed or reconnected; no other terminal was selected.",
                                cx,
                            );
                            return;
                        }
                        let Some(input_handler) = self
                            .pane_input_handlers
                            .get(&binding.session_id)
                            .filter(|registration| registration.binding == *binding)
                            .map(|registration| registration.entity.clone())
                        else {
                            self.set_quick_open_status(
                                "原终端输入目标已不可用，未切换到其它终端。",
                                "The captured terminal input target is unavailable; no other terminal was selected.",
                                cx,
                            );
                            return;
                        };
                        if !terminal_keyboard::paste_bound_terminal(
                            self,
                            binding,
                            input_handler,
                            cx,
                        ) {
                            self.set_quick_open_status(
                                "原终端输入目标已不可用，剪贴板内容未能粘贴。",
                                "The captured terminal input target is unavailable; clipboard text was not pasted.",
                                cx,
                            );
                        }
                    } else if *action
                        == crate::keybindings::KeybindingAction::TerminalClearScrollback
                    {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        let restored = self.restore_quick_open_focus(binding, window, cx)
                            || self.focus_terminal_history_target(binding, window, cx);
                        if !restored {
                            self.set_quick_open_status(
                                "原终端目标已关闭或重连，未切换到其它终端。",
                                "The captured terminal closed or reconnected; no other terminal was selected.",
                                cx,
                            );
                            return;
                        }
                        self.clear_scrollback_for_binding(binding.clone(), cx);
                    } else if action.requires_terminal_binding() {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        let restored = self.restore_quick_open_focus(binding, window, cx)
                            || (!matches!(
                                action,
                                crate::keybindings::KeybindingAction::TerminalDetachTabToNewWindow
                                    | crate::keybindings::KeybindingAction::TerminalDuplicateTab
                            ) && self.focus_terminal_history_target(binding, window, cx));
                        if !terminal_keyboard::terminal_action_can_target_workspace(
                            *action,
                            &binding.owner,
                        ) || !restored
                        {
                            self.set_quick_open_status("原终端目标不可用或不支持此工作区操作。", "The captured terminal is unavailable or does not support this workspace action.", cx);
                            return;
                        }
                        self.dispatch_keybinding_action(*action, window, cx);
                    } else {
                        self.dispatch_keybinding_action(*action, window, cx);
                    }
                }
                QuickOpenSelection::Host(host_id) => {
                    self.select_quick_open_host(host_id, cx);
                }
                QuickOpenSelection::Tab(tab_id) => {
                    self.activate_quick_open_tab(tab_id, window, cx);
                }
                QuickOpenSelection::Pane { tab_id, pane_id } => {
                    self.focus_quick_open_pane(tab_id, pane_id, window, cx);
                }
                QuickOpenSelection::CurrentDirectory {
                    tab_id,
                    pane_id,
                    path,
                } => self.focus_quick_open_directory(tab_id, pane_id, path, window, cx),
                QuickOpenSelection::WorkspaceFile(tab_id) => {
                    self.activate_quick_open_file(tab_id, window, cx);
                }
                QuickOpenSelection::HistoryCommand(command) => {
                    self.insert_quick_open_history(command, origin.as_deref(), window, cx);
                }
                QuickOpenSelection::Snippet(id) => {
                    self.open_quick_open_snippet(id, window, cx);
                }
                QuickOpenSelection::Workflow(id) => {
                    self.open_quick_open_workflow(id, window, cx);
                }
                QuickOpenSelection::Agent(id) => {
                    self.select_quick_open_agent(id.clone(), window, cx);
                }
            },
        }
    }

    /// 取消时优先返回仍挂载的非终端发起控件，终端仍须核验原 session incarnation。
    /// 控件已卸载时退回常驻 Root，不将焦点交给已销毁的搜索框。
    ///
    /// @author kongweiguang
    fn restore_quick_open_focus_or_root(
        &mut self,
        return_focus: Option<&FocusHandle>,
        binding: Option<&UiSessionBinding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(focus) = return_focus.filter(|focus| self.focus_handle.contains(focus, window))
        {
            window.focus(focus, cx);
            return;
        }
        if !binding.is_some_and(|binding| self.restore_quick_open_focus(binding, window, cx)) {
            // 搜索框会随面板/设置模态卸载；无效目标时用常驻 Root handle，避免恢复到已销毁控件。
            window.focus(&self.focus_handle, cx);
        }
    }

    /// 只在原 owner 与 session generation 仍有效时恢复终端焦点，避免焦点转到重连后的同 ID 会话。
    ///
    /// @author kongweiguang
    fn restore_quick_open_focus(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let target_is_current = match &binding.owner {
            SessionOwner::Ui { .. } => self.is_active_suggestion_binding(binding),
            SessionOwner::Agent { agent_session_id } => {
                self.focused_agent_terminal
                    && self.selected_agent_session_id.as_ref() == Some(agent_session_id)
                    && self.agent_terminal_session_id.as_ref() == Some(&binding.session_id)
                    && self
                        .pane_input_handlers
                        .get(&binding.session_id)
                        .is_some_and(|registration| registration.binding == *binding)
            }
            SessionOwner::Mcp | SessionOwner::Service { .. } => false,
        };
        if !target_is_current {
            return false;
        }
        let Some(registration) = self.pane_input_handlers.get(&binding.session_id) else {
            return false;
        };
        if registration.binding != *binding {
            return false;
        }
        window.focus(&registration.entity.read(cx).focus_handle(), cx);
        self.set_reported_focus_session(Some(binding.session_id.clone()), cx);
        true
    }

    /// Host 选择只更新左栏与运维目标，不自动连接，也不打开已移除的中央详情页。
    fn select_quick_open_host(
        &mut self,
        host_id: &kerminal_domain::identity::HostId,
        cx: &mut Context<Self>,
    ) {
        if !self.reveal_host_in_navigation(host_id, cx) {
            self.set_quick_open_status(
                "该主机已不存在，请刷新后重试。",
                "This host no longer exists. Refresh and try again.",
                cx,
            );
        }
    }

    /// 按当前 workspace 中的精确 TabId 激活标签，过期搜索结果不会映射到相邻标签；只有 reducer 接受后才同步 Root 可见页。
    ///
    /// @author kongweiguang
    fn activate_quick_open_tab(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let exists = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .any(|tab| tab.id() == tab_id)
            });
        if !exists {
            self.set_quick_open_status(
                "该工作区标签已关闭，请重新搜索。",
                "That workspace tab has closed; search again.",
                cx,
            );
            return;
        }
        let event = crate::features::workspace_tabs::WorkspaceTabEvent::Activate(tab_id.clone());
        if self.handle_workspace_tab_event(&event, window, cx) {
            self.activate_workspace_tab(tab_id, window, cx);
        }
    }

    /// 只聚焦当前 terminal layout 确认存在的 pane；目标状态变化时不切到其它 session。
    fn focus_quick_open_pane(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let exists = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .find(|tab| tab.id() == tab_id)
                    .and_then(WorkspaceSessionTab::terminal_layout)
            })
            .is_some_and(|layout| layout.contains_pane(pane_id));
        if !exists {
            self.set_quick_open_status(
                "该终端分屏已不存在，请重新搜索。",
                "That terminal pane no longer exists; search again.",
                cx,
            );
            return;
        }
        self.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
    }

    /// 当前目录结果只导航到对应 pane，不向 shell 写入 cd 或执行任何命令。
    fn focus_quick_open_directory(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches_current = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| {
                controller
                    .snapshot()
                    .terminal_panes
                    .iter()
                    .find(|pane| &pane.id == pane_id)
            })
            .is_some_and(|pane| {
                pane.current_cwd.as_deref().or(pane.cwd.as_deref()) == Some(path)
                    && self
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| {
                            controller
                                .snapshot()
                                .terminal_tabs
                                .iter()
                                .find(|tab| tab.id() == tab_id)
                                .and_then(WorkspaceSessionTab::terminal_layout)
                        })
                        .is_some_and(|layout| layout.contains_pane(pane_id))
            });
        if !matches_current {
            self.set_quick_open_status(
                "终端目录已变化，请重新搜索。",
                "The terminal directory changed; search again.",
                cx,
            );
            return;
        }
        self.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
    }

    /// 只定位仍存在的文件宿主或内部文档描述，不凭内部路径伪造顶层标签；脏状态仍由原 owner 保护。
    /// @author kongweiguang
    fn activate_quick_open_file(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_file = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller.snapshot().terminal_tabs.iter().any(|tab| {
                    tab.id() == tab_id
                        && matches!(
                            tab,
                            WorkspaceSessionTab::FileWorkspace { .. }
                                | WorkspaceSessionTab::WorkspaceFile { .. }
                        )
                })
            });
        if !is_file {
            self.set_quick_open_status(
                "该工作区文件已关闭，请重新搜索。",
                "That workspace file is no longer open; search again.",
                cx,
            );
            return;
        }
        self.activate_quick_open_tab(tab_id, window, cx);
    }

    /// 历史命令仅作为待编辑文本插入，并用打开时 context version 原子拒绝旧候选；FIFO 接管同一 work Box。
    /// logs 单元在面板打开后可能被停用，确认时必须按当前启用视图拒绝，
    /// 不能把历史文本写进已关闭命令能力的宿主；禁用只更新现有状态栏。
    ///
    /// @author kongweiguang
    fn insert_quick_open_history(
        &mut self,
        command: &str,
        origin: Option<&QuickOpenTerminalTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.tool_rail_tool_enabled(ToolRailToolId::Logs) {
            self.set_quick_open_status(
                "命令历史已禁用，未插入文本。",
                "Command history is disabled; no text was inserted.",
                cx,
            );
            return;
        }
        let Some(origin) = origin.filter(|origin| {
            origin.context.prompt_line_empty
                && origin.context.availability == TerminalCommandAvailability::Available
                && origin.binding.session_id == origin.context.session_id
                && origin.binding.owner == origin.context.owner
                && origin.binding.session_generation == origin.context.session_generation
        }) else {
            self.set_quick_open_status(
                "需要原始终端仍处于空白且可信的提示符。",
                "The original terminal must still have the same clean, trusted prompt.",
                cx,
            );
            return;
        };
        let is_current = self
            .suggestion_context_for_binding(&origin.binding)
            .is_some_and(|context| {
                context.version() == origin.context.version() && context.prompt_line_empty
            })
            && self
                .pane_input_handlers
                .get(&origin.binding.session_id)
                .is_some_and(|registration| registration.binding == origin.binding);
        if !is_current || !history_command_is_safe(command) {
            self.set_quick_open_status(
                "命令或终端目标已变化，文本未插入。",
                "The command or terminal target changed; no text was inserted.",
                cx,
            );
            return;
        }

        if let Some(registration) = self.pane_input_handlers.get(&origin.binding.session_id) {
            window.focus(&registration.entity.read(cx).focus_handle(), cx);
        }
        self.set_reported_focus_session(Some(origin.binding.session_id.clone()), cx);
        let request = UiTerminalInputRequest {
            binding: origin.binding.clone(),
            expected_context: Some(origin.context.version()),
            projection: UiInputProjection::Tracked,
            event: TerminalInputEvent::Text(command.to_owned()),
        };
        if !self.enqueue_session_command(
            SessionCommand::UiInput(Box::new(super::session_queue::UiInputWork::new(
                request, None,
            ))),
            cx,
        ) {
            self.set_quick_open_status(
                "终端输入队列未接受命令文本。",
                "The terminal input queue rejected the command text.",
                cx,
            );
        }
    }

    /// 打开片段工具后按稳定 ID 导航；同一 Window 沿宿主入口传递，不绕过编辑器保护。
    /// commands 单元可能在面板打开后被停用，确认时先复核启用视图；
    /// 否则 `ensure_tool_panel_visible` 会静默返回，却仍按旧候选打开编辑器。
    ///
    /// @author kongweiguang
    fn open_quick_open_snippet(
        &mut self,
        id: &str,
        cx_window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.commands_content_enabled() {
            self.set_quick_open_status(
                "命令片段功能已禁用，未打开编辑器。",
                "Snippets are disabled; the editor was not opened.",
                cx,
            );
            return;
        }
        self.ensure_tool_panel_visible(ToolRailToolId::Snippets, cx_window, cx);
        let Some(commands) = self.commands_view.clone() else {
            self.set_quick_open_status(
                "命令片段服务尚未装配。",
                "The snippet editor is unavailable.",
                cx,
            );
            return;
        };
        let id = id.to_owned();
        commands.update(cx, |view, cx| view.open_snippet_by_id(id, cx_window, cx));
    }

    /// 工作流选择沿当前 Window 打开既有宿主，继续使用 versioned editor 的脏状态转场。
    /// 与片段共用 commands 单元门禁，禁用时只更新状态而不触发宿主切换或编辑器加载。
    ///
    /// @author kongweiguang
    fn open_quick_open_workflow(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.commands_content_enabled() {
            self.set_quick_open_status(
                "工作流功能已禁用，未打开编辑器。",
                "Workflows are disabled; the editor was not opened.",
                cx,
            );
            return;
        }
        self.ensure_tool_panel_visible(ToolRailToolId::Snippets, window, cx);
        let Some(commands) = self.commands_view.clone() else {
            self.set_quick_open_status(
                "工作流编辑器尚未装配。",
                "The workflow editor is unavailable.",
                cx,
            );
            return;
        };
        let id = id.to_owned();
        commands.update(cx, |view, cx| view.open_workflow_by_id(id, window, cx));
    }

    /// 显示 Agent 宿主时沿用当前 Window，仍只选择已验证列表项，不能借 ID 重建或恢复会话。
    ///
    /// @author kongweiguang
    fn select_quick_open_agent(
        &mut self,
        id: kerminal_domain::identity::AgentSessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_tool_panel_visible(ToolRailToolId::AgentLauncher, window, cx);
        let Some(panel) = self.agents_panel.clone() else {
            self.set_quick_open_status(
                "Agent 服务尚未装配。",
                "The Agent service is unavailable.",
                cx,
            );
            return;
        };
        let _ = panel.update(cx, |panel, cx| panel.select_existing_agent(id, cx));
    }

    /// 使用真实挂载结果打开工具；窄窗中已有槽位但抽屉隐藏时只重新显示抽屉。
    ///
    /// @author kongweiguang
    pub(super) fn ensure_tool_panel_visible(
        &mut self,
        tool: ToolRailToolId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 搜索导航等程序化入口不经过快捷键；禁用工具即使仍保留持久槽位也不能打开抽屉。
        if !self.tool_rail_tool_enabled(tool) {
            return;
        }
        self.sync_tool_rail_active_tab();
        if tool == ToolRailToolId::Snippets && self.center_panel == CenterPanel::Commands {
            self.open_snippets_content(window, cx);
            return;
        }
        let settings = self.current_tool_rail_settings();
        let slots = self.tool_rail_state.project(&settings).panels;
        if super::workbench::tool_rail_panel_mounted(self, slots, tool, window, cx) {
            return;
        }
        let has_slot = slots.attached == Some(tool)
            || slots.left == Some(tool)
            || slots.bottom == Some(tool)
            || slots.center == Some(tool);
        if has_slot && !(slots.attached == Some(tool) && self.right_dock_collapsed) {
            self.show_compact_tool_panel(tool, window, cx);
        } else {
            self.toggle_tool_rail_panel(tool, window, cx);
            let slots = self.tool_rail_state.project(&settings).panels;
            let has_slot = slots.attached == Some(tool)
                || slots.left == Some(tool)
                || slots.bottom == Some(tool)
                || slots.center == Some(tool);
            if has_slot && !super::workbench::tool_rail_panel_mounted(self, slots, tool, window, cx)
            {
                self.show_compact_tool_panel(tool, window, cx);
            }
        }
    }

    /// 用双语状态显示目标过期或服务缺失，不把静默 no-op 当成导航成功。
    ///
    /// @author kongweiguang
    fn set_quick_open_status(
        &mut self,
        chinese: &'static str,
        english: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(crate::locale::text(chinese, english));
        cx.notify();
    }
}

/// 历史正文不允许控制字符或多行输入，面板选择后也不会自动提交 Enter。
fn history_command_is_safe(command: &str) -> bool {
    !command.trim().is_empty()
        && command.chars().count() <= 8_000
        && command.len() <= 32_000
        && !command.chars().any(char::is_control)
}
