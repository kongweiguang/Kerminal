//! GPUI Kit 搜索面板与有界、可取消的应用目录查询。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle, IntoElement,
    MouseButton, Render, Stateful, Window,
    component::{
        Disableable as _, FocusTrapElement as _,
        command::{Command, CommandItem, CommandState},
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::{
    AppError,
    commands::{CommandHistoryAvailability, CommandsService},
    preferences::ToolRailToolId,
};
use kerminal_domain::{
    agents::AgentSessionStatus,
    commands::{
        CommandHistoryListRequest, SnippetCatalogListRequest, SnippetRisk, WorkflowListRequest,
    },
    connections::RemoteProtocol,
};
use tokio_util::sync::CancellationToken;

use crate::{AppServices, keybindings::KeybindingAction, theme::ThemeTokens};

use super::{
    QuickOpenEntry, QuickOpenEvent, QuickOpenMode, QuickOpenOpenContext, QuickOpenSelection,
    model::{
        MAX_QUICK_OPEN_ENTRIES, QuickOpenSourceStatus, push_matching, text, workspace_entries,
    },
};

/// 同一窗口中的 Quick Open 与命令面板共享一个可搜索组件和唯一查询代次。
pub struct QuickOpenView {
    services: AppServices,
    command_state: Entity<CommandState>,
    modal_focus: FocusHandle,
    mode: Option<QuickOpenMode>,
    context: Option<QuickOpenOpenContext>,
    query: String,
    entries: Vec<QuickOpenEntry>,
    source_status: Vec<QuickOpenSourceStatus>,
    loading: bool,
    generation: u64,
    query_cancellation: Option<CancellationToken>,
}

impl EventEmitter<QuickOpenEvent> for QuickOpenView {}

impl QuickOpenView {
    /// Root 仅查询遮罩是否可见，避免短暂提示在被命令面板覆盖时消耗展示时间。
    ///
    /// @author kongweiguang
    pub(crate) fn is_open(&self) -> bool {
        self.mode.is_some()
    }

    /// 搜索与模态边界各保留稳定句柄，避免 Tab 遍历离开 Command 后进入被遮挡的工作台。
    pub fn new(services: AppServices, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            services,
            command_state: cx.new(|cx| CommandState::new(window, cx)),
            modal_focus: cx.focus_handle(),
            mode: None,
            context: None,
            query: String::new(),
            entries: Vec::new(),
            source_status: Vec::new(),
            loading: false,
            generation: 0,
            query_cancellation: None,
        }
    }

    /// 每次打开都使用 Root 新捕获的 workspace 与同代 session binding，旧搜索不会跨窗口状态复用。
    pub fn open(
        &mut self,
        mode: QuickOpenMode,
        context: QuickOpenOpenContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_query();
        self.mode = Some(mode);
        self.context = Some(context);
        self.query.clear();
        self.source_status.clear();
        self.command_state
            .update(cx, |state, cx| state.set_query("", window, cx));
        self.command_state
            .update(cx, |state, cx| state.focus(window, cx));
        self.start_query(String::new(), window, cx);
        cx.notify();
    }

    /// 关闭时取消 provider 代次并立即清除短期命令文本与目标快照；重复关闭保持幂等。
    ///
    /// @author kongweiguang
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode.is_none() {
            return;
        }
        let origin_binding = self
            .context
            .as_ref()
            .and_then(|context| context.terminal_binding.clone());
        self.cancel_query();
        self.mode = None;
        self.context = None;
        self.query.clear();
        self.entries.clear();
        self.source_status.clear();
        self.loading = false;
        self.command_state
            .update(cx, |state, cx| state.set_query("", window, cx));
        cx.emit(QuickOpenEvent::Dismissed { origin_binding });
        cx.notify();
    }

    /// 确认仍在当前渲染代次中的稳定目标；动态目录重载后不使用旧 row index 重定向。
    ///
    /// @author kongweiguang
    fn confirm(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = self
            .entries
            .get(index)
            .filter(|entry| !entry.disabled)
            .and_then(|entry| entry.selection.clone())
        else {
            return;
        };
        let origin = self.context.as_ref().and_then(|context| {
            context.terminal.as_ref().filter(|target| {
                target.binding.session_id == target.context.session_id
                    && target.binding.owner == target.context.owner
                    && target.binding.session_generation == target.context.session_generation
            })
        });
        let origin = origin.cloned().map(Box::new);
        let terminal_binding = self
            .context
            .as_ref()
            .and_then(|context| context.terminal_binding.clone());
        self.cancel_query();
        self.mode = None;
        self.context = None;
        self.query.clear();
        self.entries.clear();
        self.source_status.clear();
        self.loading = false;
        self.command_state
            .update(cx, |state, cx| state.set_query("", window, cx));
        cx.emit(QuickOpenEvent::Selected {
            selection,
            origin,
            terminal_binding,
        });
        cx.notify();
    }

    /// 新查询取消旧 token，并用递增代次隔离异步 service 的迟到结果。
    ///
    /// @author kongweiguang
    fn start_query(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode.is_none() {
            return;
        }
        self.cancel_query();
        self.query = query.trim().to_owned();
        self.generation = self.generation.wrapping_add(1).max(1);
        let generation = self.generation;
        let cancellation = CancellationToken::new();
        self.query_cancellation = Some(cancellation.clone());
        let mode = self.mode.unwrap_or(QuickOpenMode::QuickOpen);
        let context = self.context.clone().unwrap_or(QuickOpenOpenContext {
            workspace: None,
            terminal: None,
            terminal_binding: None,
            plugin_commands: Vec::new(),
            disabled_tools: BTreeSet::new(),
            action_shortcuts: BTreeMap::new(),
        });
        let query = self.query.clone();
        let local_entries = self.local_entries(mode, &context, &query);
        self.entries = local_entries.clone();
        self.source_status.clear();
        self.loading = true;
        self.command_state
            .update(cx, |state, cx| state.set_loading(true, window, cx));

        let services = self.services.clone();
        let executor = services.executor.clone();
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |worker_cancel| async move {
                    let mut entries = local_entries;
                    let mut statuses = vec![QuickOpenSourceStatus::Info(text(
                        "路径搜索覆盖已打开文件和终端当前目录。",
                        "Path search covers open files and current terminal directories.",
                    ))];

                    if worker_cancel.is_cancelled() {
                        return Err(AppError::cancelled("Quick Open query was cancelled"));
                    }
                    append_hosts(
                        &services,
                        &query,
                        &worker_cancel,
                        &mut entries,
                        &mut statuses,
                    )
                    .await;
                    if worker_cancel.is_cancelled() {
                        return Err(AppError::cancelled("Quick Open query was cancelled"));
                    }
                    append_command_catalogs(
                        services.commands.as_deref(),
                        &context,
                        &query,
                        &worker_cancel,
                        &mut entries,
                        &mut statuses,
                    )
                    .await;
                    if worker_cancel.is_cancelled() {
                        return Err(AppError::cancelled("Quick Open query was cancelled"));
                    }
                    append_agents(
                        &services,
                        &query,
                        &worker_cancel,
                        &mut entries,
                        &mut statuses,
                    )
                    .await;
                    entries.truncate(MAX_QUICK_OPEN_ENTRIES);
                    Ok((entries, statuses))
                })
                .await;
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |view, cx| {
                    if view.generation != generation || view.mode.is_none() {
                        return;
                    }
                    view.loading = false;
                    view.query_cancellation = None;
                    match result {
                        Ok((entries, statuses)) => {
                            view.entries = entries;
                            view.source_status = statuses;
                        }
                        Err(error)
                            if error.public_code()
                                == kerminal_application::PublicErrorCode::Cancelled => {}
                        Err(error) => {
                            view.source_status = vec![QuickOpenSourceStatus::Error(
                                error.public_message().to_owned(),
                            )]
                        }
                    }
                    view.command_state
                        .update(cx, |state, cx| state.set_loading(false, window, cx));
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// 将取消信号下发给当前 service 查询；不会以丢弃 future 的方式伪装业务取消。
    fn cancel_query(&mut self) {
        if let Some(cancellation) = self.query_cancellation.take() {
            cancellation.cancel();
        }
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    /// 当前快照和固定动作目录构造即时行；随后异步查询再补真实服务目录。
    fn local_entries(
        &self,
        mode: QuickOpenMode,
        context: &QuickOpenOpenContext,
        query: &str,
    ) -> Vec<QuickOpenEntry> {
        local_search_entries(context, mode, query)
    }
}

impl Render for QuickOpenView {
    /// Kit 的取消回调在 CommandState 更新期间同步触发；延后完整关闭，避免重入清理查询状态。
    /// 全窗遮罩建立阻挡命中区域，避免输入框点击与窗口非客户区命中穿到底层 Canvas。
    /// 搜索结果和状态区共享视口预算，窗口变窄或界面缩放时不让底部反馈落到窗外。
    /// 模态陷阱由独立容器持有，不与 Command 内部重复追踪同一焦点身份。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.mode.is_none() {
            return div().id("quick-open-closed").size_0();
        }
        let theme = ThemeTokens::current(window, cx);
        let layout = quick_open_layout(window.viewport_size(), window.rem_size());
        let view = cx.entity().clone();
        let query_view = view.clone();
        let confirm_view = view.clone();
        let cancel_view = view.clone();
        let command_items = self.entries.iter().map(|entry| {
            let disabled = entry.disabled || entry.selection.is_none();
            let label = entry.label.clone();
            let detail = entry.detail.clone();
            let shortcut = entry.shortcut.clone();
            let mut item = CommandItem::new()
                .label(format!("{}  ·  {}", entry.label, entry.detail))
                .keywords(entry.keywords.clone())
                .child(move |_, _| {
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .max_w_full()
                                        .truncate()
                                        .child(label.clone()),
                                )
                                .when(!detail.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .text_size(theme.text_xs)
                                            .opacity(0.68)
                                            .child(detail.clone()),
                                    )
                                }),
                        )
                        .when_some(shortcut.clone(), |row, shortcut| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(theme.radius_sm)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.background)
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .when(disabled, |badge| badge.opacity(0.65))
                                    .child(shortcut),
                            )
                        })
                });
            if disabled {
                item = item.disabled(true);
            }
            item
        });
        let placeholder = match self.mode {
            Some(QuickOpenMode::QuickOpen) => text(
                "搜索标签、分屏、文件、主机、命令或 Agent…",
                "Search tabs, panes, files, hosts, commands, or Agents…",
            ),
            Some(QuickOpenMode::CommandPalette) => text(
                "搜索动作、标签、文件、主机或命令…",
                "Search actions, tabs, files, hosts, or commands…",
            ),
            None => String::new(),
        };
        let footer_status = self.source_status.clone();
        let has_footer_status = !footer_status.is_empty();
        let command = Command::new(&self.command_state)
            .items(command_items)
            .filterable(false)
            .placeholder(placeholder)
            .bordered(false)
            .max_h(layout.list_height)
            .when(has_footer_status, |command| {
                command.footer(move |_, _, _| {
                    div()
                        .id("quick-open-source-status")
                        .max_h(gpui_kit::rems(4.))
                        .overflow_y_scroll()
                        .px_3()
                        .py_2()
                        .text_size(theme.text_xs)
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .children(footer_status.iter().map(|status| {
                            let (message, color) = match status {
                                QuickOpenSourceStatus::Info(message) => {
                                    (message.clone(), theme.muted)
                                }
                                QuickOpenSourceStatus::Error(message) => {
                                    (message.clone(), theme.error)
                                }
                            };
                            div()
                                .min_w_0()
                                .max_w_full()
                                .text_color(color)
                                .child(message)
                        }))
                })
            })
            .on_query(move |query, window, app| {
                let query = query.to_string();
                query_view.update(app, |view, cx| view.start_query(query, window, cx));
            })
            .on_confirm(move |index, window, app| {
                confirm_view.update(app, |view, cx| view.confirm(index.row, window, cx));
            })
            .on_cancel(move |window, app| {
                let cancel_view = cancel_view.clone();
                window.defer(app, move |window, app| {
                    cancel_view.update(app, |view, cx| view.close(window, cx));
                });
            });

        quick_open_overlay_surface(
            theme,
            cx.listener(|view, _: &ClickEvent, window, cx| {
                view.close(window, cx);
            }),
        )
        .child(
            quick_open_modal_surface()
                .debug_selector(|| "quick-open-modal".to_owned())
                .key_context("Modal")
                .mt(layout.top)
                .w(layout.width)
                .max_h(layout.height)
                .overflow_hidden()
                .bg(theme.panel)
                .border_1()
                .border_color(theme.border)
                .rounded(theme.radius_dialog)
                .shadow_lg()
                .text_color(theme.foreground)
                .child(command)
                .focus_trap("quick-open-focus-trap", &self.modal_focus),
        )
    }
}

/// 根据同一 rem 尺度约束浮层与结果列表，给搜索框和可能出现的错误反馈预留空间。
/// 避免窄窗、矮窗或界面放大时把操作和反馈绘制到窗口外。
///
/// @author kongweiguang
pub(super) fn quick_open_layout(
    viewport: gpui_kit::Size<gpui_kit::Pixels>,
    rem: gpui_kit::Pixels,
) -> QuickOpenLayout {
    let rem = rem.as_f32();
    let viewport_width = viewport.width.as_f32().max(0.);
    let viewport_height = viewport.height.as_f32().max(0.);
    let edge = rem.min(viewport_width / 2.).min(viewport_height / 2.);
    let top = (rem * 3.375).min((viewport_height - edge * 2.).max(0.));
    let height = (viewport_height - top - edge).max(0.).min(rem * 35.);
    QuickOpenLayout {
        top: px(top),
        width: px((viewport_width - edge * 2.).max(0.).min(rem * 45.)),
        height: px(height),
        list_height: px((height - rem * 7.5).max(0.).min(rem * 30.)),
    }
}

/// 几何只描述本帧视口，不持有查询或焦点实体。
pub(super) struct QuickOpenLayout {
    pub(super) top: gpui_kit::Pixels,
    pub(super) width: gpui_kit::Pixels,
    pub(super) height: gpui_kit::Pixels,
    pub(super) list_height: gpui_kit::Pixels,
}

/// 遮罩必须阻挡鼠标和滚动命中；单纯绘制半透明背景不会在 GPUI 中遮蔽后方 Canvas 或标题栏。
/// 点击遮罩空白区应关闭面板并截断事件冒泡，且使用 `on_click` 而非 `on_mouse_down` 避免松手事件落到底层终端的鼠标追踪模式。
/// 保持面板子控件正常接收输入，不用全窗捕获事件吞掉 Input 自己的聚焦、选中或组合输入。
/// 颜色由调用帧的活动主题提供，已打开的搜索面板换色时也不会残留旧遮罩。
///
/// @author kongweiguang
pub(super) fn quick_open_overlay_surface(
    theme: ThemeTokens,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id("quick-open-overlay")
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .justify_center()
        .items_start()
        .bg(theme.scrim)
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            on_dismiss(event, window, cx);
        })
}

/// 面板容器阻挡遮罩命中并截断左键按下与点击冒泡，防止框内点击、禁用项点击及输入框拖选到遮罩松手时误关面板。
///
/// @author kongweiguang
pub(super) fn quick_open_modal_surface() -> Stateful<Div> {
    div()
        .id("quick-open-modal")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
}

/// 仅展示当前被查询的数据源；插件命令保留打开时捕获的身份和目标，Root 通过精确 ID 再次校验声明。
///
/// @author kongweiguang
pub(super) fn local_search_entries(
    context: &QuickOpenOpenContext,
    mode: QuickOpenMode,
    query: &str,
) -> Vec<QuickOpenEntry> {
    let mut entries = Vec::new();
    if mode == QuickOpenMode::CommandPalette {
        for command in &context.plugin_commands {
            push_matching(
                &mut entries,
                QuickOpenEntry {
                    label: command.title.clone(),
                    detail: text("扩展命令", "Extension command"),
                    shortcut: None,
                    keywords: vec![command.plugin.clone(), command.command.clone()],
                    selection: Some(QuickOpenSelection::PluginCommand(command.clone())),
                    disabled: false,
                },
                query,
            );
        }
        for action in KeybindingAction::ALL {
            // 禁用工具的动作和右栏入口共用同一目录视图；先跳过再走文案与禁用原因，
            // 避免命令面板出现点了也不会执行的“幽灵”动作。
            if keybinding_action_tool(action)
                .is_some_and(|tool| context.disabled_tools.contains(&tool))
            {
                continue;
            }
            if action == KeybindingAction::ApplicationQuit {
                push_matching(
                    &mut entries,
                    QuickOpenEntry {
                        label: text("打开扩展", "Open extensions"),
                        detail: text("应用", "Application"),
                        shortcut: None,
                        keywords: vec!["extensions".into(), "plugins".into()],
                        selection: Some(QuickOpenSelection::Extensions),
                        disabled: false,
                    },
                    query,
                );
            }
            if matches!(
                action,
                KeybindingAction::WorkspaceQuickOpen | KeybindingAction::WorkspaceCommandPalette
            ) {
                continue;
            }
            let label = action_label(action);
            let terminal_action_without_target =
                action.requires_terminal_binding() && context.terminal_binding.is_none();
            let detail = if terminal_action_without_target {
                text("需要打开中的终端", "Requires an open terminal")
            } else {
                action_category(action)
            };
            let shortcut = context.action_shortcuts.get(&action).cloned();
            let mut keywords = vec![action.id().to_owned()];
            if let Some(shortcut) = &shortcut {
                keywords.push(shortcut.clone());
            }
            push_matching(
                &mut entries,
                QuickOpenEntry {
                    label: label.clone(),
                    detail,
                    shortcut,
                    keywords,
                    selection: Some(QuickOpenSelection::Action(action)),
                    disabled: terminal_action_without_target,
                },
                query,
            );
        }
    }
    if let Some(workspace) = context.workspace.as_ref() {
        for entry in workspace_entries(workspace, query) {
            push_matching(&mut entries, entry, query);
        }
    }
    entries.truncate(MAX_QUICK_OPEN_ENTRIES);
    entries
}

/// 快捷键动作到右栏工具身份只在这里映射一份；禁用过滤、文案与分类共享同一来源，
/// 避免新增动作时在列表、命令行和过滤逻辑各维护一份名单而互相漂移。
///
/// @author kongweiguang
fn keybinding_action_tool(action: KeybindingAction) -> Option<ToolRailToolId> {
    match action {
        KeybindingAction::ToolAgentLauncher => Some(ToolRailToolId::AgentLauncher),
        KeybindingAction::ToolSystem => Some(ToolRailToolId::System),
        KeybindingAction::ToolSftp => Some(ToolRailToolId::Sftp),
        KeybindingAction::ToolPorts => Some(ToolRailToolId::Ports),
        KeybindingAction::ToolSnippets => Some(ToolRailToolId::Snippets),
        KeybindingAction::ToolLogs => Some(ToolRailToolId::Logs),
        KeybindingAction::ToolTmux => Some(ToolRailToolId::Tmux),
        KeybindingAction::ToolContainers => Some(ToolRailToolId::Containers),
        _ => None,
    }
}

/// 命令名称对应 Root 的实际作用范围；工具入口使用面板同名文案，稳定 action ID 仍用于配置和搜索。
///
/// @author kongweiguang
fn action_label(action: KeybindingAction) -> String {
    let (zh, en) = match action {
        KeybindingAction::ApplicationQuit => ("退出 Kerminal", "Quit Kerminal"),
        KeybindingAction::SettingsOpen => ("打开设置", "Open settings"),
        KeybindingAction::SettingsKeybindings => ("快捷键设置", "Keyboard shortcuts"),
        KeybindingAction::TerminalFocus => ("聚焦终端", "Focus terminal"),
        KeybindingAction::TerminalSearch => ("搜索终端", "Search terminal"),
        KeybindingAction::TerminalClearScrollback => {
            ("清空终端与历史", "Clear terminal and scrollback")
        }
        KeybindingAction::TerminalPaste => ("粘贴到终端", "Paste into terminal"),
        KeybindingAction::TerminalNewTab => ("新建终端标签", "New terminal tab"),
        KeybindingAction::TerminalDetachTabToNewWindow => (
            "移动终端标签到其他窗口",
            "Move terminal tab to another window",
        ),
        KeybindingAction::TerminalCloseTab => ("关闭终端标签", "Close terminal tab"),
        KeybindingAction::TerminalClosePane => ("关闭终端分屏", "Close terminal pane"),
        KeybindingAction::TerminalSplitHorizontal => ("左右分屏", "Split horizontally"),
        KeybindingAction::TerminalSplitVertical => ("上下分屏", "Split vertically"),
        KeybindingAction::TerminalPreviousTab => ("上一个标签", "Previous tab"),
        KeybindingAction::TerminalNextTab => ("下一个标签", "Next tab"),
        KeybindingAction::ToolAgentLauncher => ("打开 Agent 启动器", "Open Agent launcher"),
        KeybindingAction::ToolSystem => ("打开系统信息", "Open system information"),
        KeybindingAction::ToolSftp => ("打开 SFTP", "Open SFTP"),
        KeybindingAction::ToolPorts => ("打开端口转发", "Open port forwards"),
        KeybindingAction::ToolSnippets => ("打开命令片段", "Open command snippets"),
        KeybindingAction::ToolLogs => ("打开命令历史", "Open command history"),
        KeybindingAction::TerminalJumpPreviousPrompt => {
            ("跳到上一个提示符", "Jump to previous prompt")
        }
        KeybindingAction::TerminalJumpNextPrompt => ("跳到下一个提示符", "Jump to next prompt"),
        KeybindingAction::TerminalDuplicateTab => ("复制当前终端标签", "Duplicate terminal tab"),
        KeybindingAction::TerminalCopyLastCommandOutput => {
            ("复制上一条命令输出", "Copy last command output")
        }
        KeybindingAction::TerminalToggleCopyMode => ("切换 Vi 复制模式", "Toggle Vi Copy Mode"),
        KeybindingAction::TerminalQuickSelect => {
            ("快速选择终端内容", "Quick Select terminal content")
        }
        KeybindingAction::TerminalToggleSessionLog => {
            ("开始或停止终端录制", "Toggle terminal recording")
        }
        KeybindingAction::TerminalToggleBroadcast => {
            ("切换分屏同步输入", "Toggle synchronized input")
        }
        KeybindingAction::TerminalZoomIn => ("放大终端字号", "Zoom terminal text in"),
        KeybindingAction::TerminalZoomOut => ("缩小终端字号", "Zoom terminal text out"),
        KeybindingAction::TerminalZoomReset => ("还原终端字号", "Reset terminal text size"),
        KeybindingAction::TerminalFocusPaneUp => ("聚焦上方分屏", "Focus pane above"),
        KeybindingAction::TerminalFocusPaneDown => ("聚焦下方分屏", "Focus pane below"),
        KeybindingAction::TerminalFocusPaneLeft => ("聚焦左侧分屏", "Focus pane left"),
        KeybindingAction::TerminalFocusPaneRight => ("聚焦右侧分屏", "Focus pane right"),
        KeybindingAction::TerminalTogglePaneZoom => ("放大或还原分屏", "Toggle pane zoom"),
        KeybindingAction::TerminalResizePaneUp => ("向上调整分屏", "Resize pane up"),
        KeybindingAction::TerminalResizePaneDown => ("向下调整分屏", "Resize pane down"),
        KeybindingAction::TerminalResizePaneLeft => ("向左调整分屏", "Resize pane left"),
        KeybindingAction::TerminalResizePaneRight => ("向右调整分屏", "Resize pane right"),
        KeybindingAction::TerminalSelectTab1 => ("选择第 1 个标签", "Select tab 1"),
        KeybindingAction::TerminalSelectTab2 => ("选择第 2 个标签", "Select tab 2"),
        KeybindingAction::TerminalSelectTab3 => ("选择第 3 个标签", "Select tab 3"),
        KeybindingAction::TerminalSelectTab4 => ("选择第 4 个标签", "Select tab 4"),
        KeybindingAction::TerminalSelectTab5 => ("选择第 5 个标签", "Select tab 5"),
        KeybindingAction::TerminalSelectTab6 => ("选择第 6 个标签", "Select tab 6"),
        KeybindingAction::TerminalSelectTab7 => ("选择第 7 个标签", "Select tab 7"),
        KeybindingAction::TerminalSelectTab8 => ("选择第 8 个标签", "Select tab 8"),
        KeybindingAction::TerminalSelectTab9 => ("选择第 9 个标签", "Select tab 9"),
        KeybindingAction::ToolTmux => ("打开 tmux", "Open tmux"),
        KeybindingAction::ToolContainers => ("打开容器", "Open containers"),
        KeybindingAction::WorkspaceNewWindow => ("新建窗口", "New window"),
        KeybindingAction::WorkspaceQuickOpen => ("快速打开", "Quick Open"),
        KeybindingAction::WorkspaceCommandPalette => ("命令面板", "Command Palette"),
    };
    text(zh, en)
}

/// 类别按实际作用范围归属；跨类型标签导航归工作区，搜索仍保留旧 action ID。
///
/// @author kongweiguang
fn action_category(action: KeybindingAction) -> String {
    let (zh, en) = match action {
        KeybindingAction::ApplicationQuit => ("应用", "Application"),
        KeybindingAction::SettingsOpen | KeybindingAction::SettingsKeybindings => {
            ("设置", "Settings")
        }
        KeybindingAction::TerminalFocus
        | KeybindingAction::TerminalSearch
        | KeybindingAction::TerminalClearScrollback
        | KeybindingAction::TerminalPaste
        | KeybindingAction::TerminalNewTab
        | KeybindingAction::TerminalDetachTabToNewWindow
        | KeybindingAction::TerminalCloseTab
        | KeybindingAction::TerminalClosePane
        | KeybindingAction::TerminalSplitHorizontal
        | KeybindingAction::TerminalSplitVertical
        | KeybindingAction::TerminalJumpPreviousPrompt
        | KeybindingAction::TerminalJumpNextPrompt
        | KeybindingAction::TerminalDuplicateTab
        | KeybindingAction::TerminalCopyLastCommandOutput
        | KeybindingAction::TerminalToggleCopyMode
        | KeybindingAction::TerminalQuickSelect
        | KeybindingAction::TerminalToggleSessionLog
        | KeybindingAction::TerminalToggleBroadcast
        | KeybindingAction::TerminalZoomIn
        | KeybindingAction::TerminalZoomOut
        | KeybindingAction::TerminalZoomReset
        | KeybindingAction::TerminalFocusPaneUp
        | KeybindingAction::TerminalFocusPaneDown
        | KeybindingAction::TerminalFocusPaneLeft
        | KeybindingAction::TerminalFocusPaneRight
        | KeybindingAction::TerminalTogglePaneZoom
        | KeybindingAction::TerminalResizePaneUp
        | KeybindingAction::TerminalResizePaneDown
        | KeybindingAction::TerminalResizePaneLeft
        | KeybindingAction::TerminalResizePaneRight => ("终端", "Terminal"),
        KeybindingAction::ToolAgentLauncher
        | KeybindingAction::ToolSystem
        | KeybindingAction::ToolSftp
        | KeybindingAction::ToolPorts
        | KeybindingAction::ToolSnippets
        | KeybindingAction::ToolLogs
        | KeybindingAction::ToolTmux
        | KeybindingAction::ToolContainers => ("工具", "Tools"),
        KeybindingAction::WorkspaceNewWindow
        | KeybindingAction::WorkspaceQuickOpen
        | KeybindingAction::WorkspaceCommandPalette
        | KeybindingAction::TerminalPreviousTab
        | KeybindingAction::TerminalNextTab
        | KeybindingAction::TerminalSelectTab1
        | KeybindingAction::TerminalSelectTab2
        | KeybindingAction::TerminalSelectTab3
        | KeybindingAction::TerminalSelectTab4
        | KeybindingAction::TerminalSelectTab5
        | KeybindingAction::TerminalSelectTab6
        | KeybindingAction::TerminalSelectTab7
        | KeybindingAction::TerminalSelectTab8
        | KeybindingAction::TerminalSelectTab9 => ("工作区", "Workspace"),
    };
    text(zh, en)
}

/// 协议名称保持用户可读；主机凭据、vault 引用和连接路由不会进入搜索行。
///
/// @author kongweiguang
fn remote_protocol_label(protocol: RemoteProtocol) -> String {
    let (zh, en) = match protocol {
        RemoteProtocol::Ssh => ("SSH 主机", "SSH host"),
        RemoteProtocol::Sftp => ("SFTP 文件服务", "SFTP file service"),
        RemoteProtocol::Telnet => ("Telnet 主机", "Telnet host"),
        RemoteProtocol::Serial => ("串口设备", "Serial device"),
        RemoteProtocol::Rdp => ("RDP 远程桌面", "RDP desktop"),
    };
    text(zh, en)
}

/// 风险文案对用户解释类别，不暴露序列化枚举名或内部值。
///
/// @author kongweiguang
fn snippet_risk_label(risk: SnippetRisk) -> String {
    let (zh, en) = match risk {
        SnippetRisk::Inspect => ("只读检查", "Read-only inspection"),
        SnippetRisk::Change => ("会修改内容", "Changes content"),
        SnippetRisk::Destructive => ("高风险操作", "High-risk operation"),
        SnippetRisk::Unknown => ("风险未说明", "Risk not specified"),
    };
    text(zh, en)
}

/// 主机目录只投影名称、可读协议与标签；认证、vault 引用和 connection route 不进入搜索 UI。
///
/// @author kongweiguang
async fn append_hosts(
    services: &AppServices,
    query: &str,
    cancellation: &CancellationToken,
    entries: &mut Vec<QuickOpenEntry>,
    statuses: &mut Vec<QuickOpenSourceStatus>,
) {
    let Some(hosts) = services.hosts.as_ref() else {
        statuses.push(QuickOpenSourceStatus::Error(text(
            "主机目录未配置",
            "Host catalog is not configured",
        )));
        return;
    };
    match hosts.list_hosts().await {
        Ok(hosts) => {
            for host in hosts {
                if cancellation.is_cancelled() || entries.len() >= MAX_QUICK_OPEN_ENTRIES {
                    break;
                }
                push_matching(
                    entries,
                    QuickOpenEntry {
                        label: host.name,
                        detail: remote_protocol_label(host.protocol),
                        shortcut: None,
                        keywords: host.tags,
                        selection: Some(QuickOpenSelection::Host(host.id)),
                        disabled: false,
                    },
                    query,
                );
            }
        }
        Err(error) => statuses.push(source_error("主机目录", "Host catalog", &error)),
    }
}

/// 命令内容与历史目录共用打开面板时冻结的禁用工具集合：Snippets 入口归属 commands 单元，
/// Logs 入口归属 logs 单元，因此不需要在视图层再维护第二套插件映射。
/// 空集合代表独立界面或离线测试未装配插件服务，沿用旧行为视为启用。
///
/// @author kongweiguang
fn command_catalogs_enabled(context: &QuickOpenOpenContext) -> bool {
    !context.disabled_tools.contains(&ToolRailToolId::Snippets)
}

/// 历史命令的读取与插入都要求 logs 单元仍启用；与右栏入口读取同一冻结集合。
///
/// @author kongweiguang
fn command_history_enabled(context: &QuickOpenOpenContext) -> bool {
    !context.disabled_tools.contains(&ToolRailToolId::Logs)
}

/// 历史、片段和工作流保留各自服务状态，并把片段风险转换成用户文案而非内部 enum 名。
/// 禁用对应单元后不再读取目录，避免列出无法打开或插入的行；过滤后的空结果沿用现有空态，
/// 不追加额外占位状态，也不让布局因缺少来源而抖动。
///
/// @author kongweiguang
async fn append_command_catalogs(
    commands: Option<&CommandsService>,
    context: &QuickOpenOpenContext,
    query: &str,
    cancellation: &CancellationToken,
    entries: &mut Vec<QuickOpenEntry>,
    statuses: &mut Vec<QuickOpenSourceStatus>,
) {
    let commands_enabled = command_catalogs_enabled(context);
    let history_enabled = command_history_enabled(context);
    // 两类来源都禁用时连服务句柄都不查询，离线/禁用宿主不会产生“目录未配置”的误导提示。
    if !commands_enabled && !history_enabled {
        return;
    }
    let Some(commands) = commands else {
        statuses.push(QuickOpenSourceStatus::Error(text(
            "命令目录未配置",
            "Command catalog is not configured",
        )));
        return;
    };
    let insertion_target = context.terminal.as_ref().filter(|target| {
        target.context.prompt_line_empty
            && target.context.availability
                == kerminal_application::sessions::TerminalCommandAvailability::Available
            && target.binding.session_id == target.context.session_id
            && target.binding.owner == target.context.owner
            && target.binding.session_generation == target.context.session_generation
    });
    if history_enabled {
        match commands.history_availability() {
            CommandHistoryAvailability::Available => {
                let request = CommandHistoryListRequest {
                    query: (!query.is_empty()).then(|| query.to_owned()),
                    limit: Some(80),
                    ..Default::default()
                };
                match commands.list_history(request).await {
                    Ok(history) => {
                        for entry in history {
                            if cancellation.is_cancelled()
                                || entries.len() >= MAX_QUICK_OPEN_ENTRIES
                            {
                                break;
                            }
                            let command_safe =
                                QuickOpenEntry::history_command_is_insertable(&entry.command);
                            let can_insert = insertion_target.is_some() && command_safe;
                            let detail = if !command_safe {
                                text(
                                    "多行或含控制字符，不能安全插入",
                                    "Multiline or control text cannot be inserted safely",
                                )
                            } else if insertion_target.is_none() {
                                text(
                                    "需要空白且可信的终端提示符",
                                    "Requires a clean, trusted terminal prompt",
                                )
                            } else {
                                format!(
                                    "{} · {}",
                                    text("历史命令", "Command history"),
                                    entry.cwd.as_deref().unwrap_or("")
                                )
                            };
                            push_matching(
                                entries,
                                QuickOpenEntry {
                                    label: entry.command.clone(),
                                    detail,
                                    shortcut: None,
                                    keywords: vec![entry.id, entry.shell.unwrap_or_default()],
                                    selection: Some(QuickOpenSelection::HistoryCommand(
                                        entry.command,
                                    )),
                                    disabled: !can_insert,
                                },
                                query,
                            );
                        }
                    }
                    Err(error) => {
                        statuses.push(source_error("命令历史", "Command history", &error))
                    }
                }
            }
            CommandHistoryAvailability::Unavailable { reason } => {
                let english = match reason {
                    kerminal_application::commands::CommandHistoryUnavailableReason::MigrationRequired(_) => {
                        "Command history requires the 0.4 data migration before it can be used"
                    }
                    _ => "Command history is unavailable",
                };
                statuses.push(QuickOpenSourceStatus::Error(text(
                    match reason {
                        kerminal_application::commands::CommandHistoryUnavailableReason::MigrationRequired(_) => "命令历史需要先执行0.4数据迁移",
                        kerminal_application::commands::CommandHistoryUnavailableReason::UnsupportedSchemaVersion(_) => "命令历史数据库版本不受支持",
                        kerminal_application::commands::CommandHistoryUnavailableReason::CorruptDatabase => "命令历史数据库已损坏",
                        kerminal_application::commands::CommandHistoryUnavailableReason::StorageUnavailable => "命令历史存储不可用",
                        kerminal_application::commands::CommandHistoryUnavailableReason::BackupFailed => "命令历史安全备份失败",
                        kerminal_application::commands::CommandHistoryUnavailableReason::StorageLockUnavailable => "命令历史存储锁不可用",
                    },
                    english,
                )));
            }
        }
    }
    if cancellation.is_cancelled() {
        return;
    }
    if !commands_enabled {
        return;
    }

    match commands
        .list_snippets(SnippetCatalogListRequest {
            query: (!query.is_empty()).then(|| query.to_owned()),
            limit: Some(100),
            ..Default::default()
        })
        .await
    {
        Ok(snippets) => {
            for snippet in snippets {
                if cancellation.is_cancelled() || entries.len() >= MAX_QUICK_OPEN_ENTRIES {
                    break;
                }
                push_matching(
                    entries,
                    QuickOpenEntry {
                        label: snippet.title,
                        detail: format!(
                            "{} · {}",
                            text("命令片段", "Snippet"),
                            snippet_risk_label(snippet.risk)
                        ),
                        shortcut: None,
                        keywords: snippet.tags,
                        selection: Some(QuickOpenSelection::Snippet(snippet.id)),
                        disabled: false,
                    },
                    query,
                );
            }
        }
        Err(error) => statuses.push(source_error("命令片段", "Snippets", &error)),
    }
    if cancellation.is_cancelled() {
        return;
    }

    match commands
        .list_workflows(WorkflowListRequest {
            query: (!query.is_empty()).then(|| query.to_owned()),
            ..Default::default()
        })
        .await
    {
        Ok(workflows) => {
            for workflow in workflows.into_iter().take(100) {
                if cancellation.is_cancelled() || entries.len() >= MAX_QUICK_OPEN_ENTRIES {
                    break;
                }
                push_matching(
                    entries,
                    QuickOpenEntry {
                        label: workflow.title,
                        detail: format!(
                            "{} · {} {}",
                            text("工作流", "Workflow"),
                            workflow.steps.len(),
                            text("步骤", "steps")
                        ),
                        shortcut: None,
                        keywords: workflow.tags,
                        selection: Some(QuickOpenSelection::Workflow(workflow.id)),
                        disabled: false,
                    },
                    query,
                );
            }
        }
        Err(error) => statuses.push(source_error("工作流目录", "Workflow catalog", &error)),
    }
}

/// Agent 目录调用传递同一取消 token，只允许从真实服务列表导航已有会话。
async fn append_agents(
    services: &AppServices,
    query: &str,
    cancellation: &CancellationToken,
    entries: &mut Vec<QuickOpenEntry>,
    statuses: &mut Vec<QuickOpenSourceStatus>,
) {
    let Some(agents) = services.agents.as_ref() else {
        statuses.push(QuickOpenSourceStatus::Error(text(
            "Agent 服务未配置",
            "Agent service is not configured",
        )));
        return;
    };
    match agents.list(cancellation.clone()).await {
        Ok(sessions) => {
            for item in sessions.into_iter().take(100) {
                if cancellation.is_cancelled() || entries.len() >= MAX_QUICK_OPEN_ENTRIES {
                    break;
                }
                let archived = item.session.status == AgentSessionStatus::Archived;
                push_matching(
                    entries,
                    QuickOpenEntry {
                        label: item.session.title,
                        detail: if archived {
                            text("Agent 会话 · 已归档", "Agent session · archived")
                        } else {
                            text("Agent 会话", "Agent session")
                        },
                        shortcut: None,
                        keywords: vec![format!("{:?}", item.session.agent_id)],
                        selection: Some(QuickOpenSelection::Agent(item.session.agent_session_id)),
                        disabled: archived,
                    },
                    query,
                );
            }
        }
        Err(error) => statuses.push(source_error("Agent 会话", "Agent sessions", &error)),
    }
}

/// 面向 Quick Open 的服务失败仅展示受控错误消息，不泄漏错误对象或连接凭据。
fn source_error(
    chinese: &'static str,
    english: &'static str,
    error: &AppError,
) -> QuickOpenSourceStatus {
    QuickOpenSourceStatus::Error(format!(
        "{}: {}",
        text(chinese, english),
        error.public_message()
    ))
}

#[cfg(test)]
#[path = "../../../tests/unit/quick_open_view.rs"]
mod tests;
