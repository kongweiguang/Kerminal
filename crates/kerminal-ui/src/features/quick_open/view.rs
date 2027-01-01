//! GPUI Kit search panel and bounded, cancellable application catalog queries.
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

/// Quick Open and the command palette in the same window share one searchable component and a single query generation.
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
    /// Root only checks whether the overlay is visible, so transient hints do not consume display time when covered by the command palette.
    ///
    /// @author kongweiguang
    pub(crate) fn is_open(&self) -> bool {
        self.mode.is_some()
    }

    /// Search and modal boundaries each keep stable handles, preventing Tab traversal from leaving Command and entering the obscured workbench.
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

    /// Every open uses Root's freshly captured workspace and same-generation session binding; old searches are never reused across window states.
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

    /// On close, cancels the provider generation and immediately clears short-lived command text and target snapshots; repeated closes stay idempotent.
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

    /// Confirms a stable target still in the current render generation; dynamic catalog reloads never redirect via stale row indices.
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

    /// New queries cancel the old token and isolate late async service results with an incrementing generation.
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

    /// Propagates the cancellation signal to the current service query; never fakes business cancellation by dropping the future.
    fn cancel_query(&mut self) {
        if let Some(cancellation) = self.query_cancellation.take() {
            cancellation.cancel();
        }
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    /// Builds immediate rows from the current snapshot and fixed action catalog; the async query then supplements real service catalogs.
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
    /// Kit's cancel callback fires synchronously during CommandState updates; full close is deferred to avoid reentrantly clearing query state.
    /// A full-window overlay establishes a blocking hit region, so input clicks and window non-client hits never fall through to the underlying Canvas.
    /// Search results and the status area share a viewport budget, so bottom feedback never falls outside the window when it narrows or the UI scales up.
    /// The modal focus trap is held by a separate container instead of tracking the same focus identity again inside Command.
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

/// Constrains the popup and result list by the same rem scale, reserving space for the search field and possible error feedback.
/// Avoids drawing actions and feedback outside the window on narrow, short windows or increased UI scale.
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

/// Geometry only describes this frame's viewport and holds no query or focus entities.
pub(super) struct QuickOpenLayout {
    pub(super) top: gpui_kit::Pixels,
    pub(super) width: gpui_kit::Pixels,
    pub(super) height: gpui_kit::Pixels,
    pub(super) list_height: gpui_kit::Pixels,
}

/// The overlay must block mouse and scroll hits; painting a translucent background alone does not occlude the Canvas or title bar behind it in GPUI.
/// Clicking empty overlay space should close the panel and stop event bubbling, using `on_click` rather than `on_mouse_down` so the release never lands in the underlying terminal's mouse-tracking mode.
/// Keeps panel children receiving input normally, without a full-window event capture swallowing Input's own focus, selection, or composition input.
/// Colors come from the active theme of the calling frame, so an already-open search panel never retains a stale overlay after a theme change.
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

/// The panel container blocks overlay hits and stops left mouse-down and click bubbling, preventing clicks inside the panel, on disabled items, or drag-selection from the Input to the overlay release from closing it by mistake.
///
/// @author kongweiguang
pub(super) fn quick_open_modal_surface() -> Stateful<Div> {
    div()
        .id("quick-open-modal")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
}

/// Only shows the data source currently being queried; plugin commands retain the identity and target captured at open, and Root re-verifies claims by exact ID.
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
            /// Disabled-tool actions and right-panel entries share one catalog view; they are skipped before copy and disabled-reason handling,
            /// avoiding "ghost" actions in the command palette that do nothing when clicked.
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

/// The mapping from shortcut actions to right-panel tool identities lives in only one place; disabled filtering, copy, and categories share that source,
/// avoiding separate lists in the list, command line, and filter logic drifting apart when new actions are added.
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

/// Command names correspond to Root's actual scope; tool entries use the panel's own copy, while stable action IDs remain for config and search.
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

/// Categories follow actual scope; cross-type tab navigation belongs to workspace, while search keeps the legacy action ID.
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

/// Protocol names stay user-readable; host credentials, vault references, and connection routes never enter search rows.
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

/// Risk copy explains the category to users without exposing serialized enum names or internal values.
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

/// The host catalog projects only names, readable protocols, and tags; auth, vault references, and connection route never enter the search UI.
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
            for host in hosts.iter() {
                if cancellation.is_cancelled() || entries.len() >= MAX_QUICK_OPEN_ENTRIES {
                    break;
                }
                push_matching(
                    entries,
                    QuickOpenEntry {
                        label: host.name.clone(),
                        detail: remote_protocol_label(host.protocol),
                        shortcut: None,
                        keywords: host.tags.clone(),
                        selection: Some(QuickOpenSelection::Host(host.id.clone())),
                        disabled: false,
                    },
                    query,
                );
            }
        }
        Err(error) => statuses.push(source_error("主机目录", "Host catalog", &error)),
    }
}

/// Command body and history catalogs share the set of disabled tools frozen when the panel opened: Snippets entries belong to the commands unit,
/// and Logs entries belong to the logs unit, so the view layer needs no second plugin mapping.
/// An empty set means a standalone UI or offline test without assembled plugin services, and follows legacy behavior by treating them as enabled.
///
/// @author kongweiguang
fn command_catalogs_enabled(context: &QuickOpenOpenContext) -> bool {
    !context.disabled_tools.contains(&ToolRailToolId::Snippets)
}

/// Reading and inserting history commands both require the logs unit to stay enabled, reading the same frozen set as right-panel entries.
///
/// @author kongweiguang
fn command_history_enabled(context: &QuickOpenOpenContext) -> bool {
    !context.disabled_tools.contains(&ToolRailToolId::Logs)
}

/// History, snippets, and workflows retain their own service states, and snippet risks are converted into user copy instead of internal enum names.
/// Catalogs are not read once their unit is disabled, avoiding rows that cannot be opened or inserted; filtered empty results reuse the existing empty state,
/// with no extra placeholder state and no layout jitter from missing sources.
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
    /// When both sources are disabled, even service handles are not queried, so offline/disabled hosts never show a misleading "catalog not configured" hint.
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
                let (zh, en) = match reason {
                    kerminal_application::commands::CommandHistoryUnavailableReason::UnsupportedSchemaVersion(_) => {
                        ("命令历史数据库版本不受支持", "Command history is unavailable")
                    }
                    kerminal_application::commands::CommandHistoryUnavailableReason::CorruptDatabase => {
                        ("命令历史数据库已损坏", "Command history is unavailable")
                    }
                    kerminal_application::commands::CommandHistoryUnavailableReason::StorageUnavailable => {
                        ("命令历史存储不可用", "Command history is unavailable")
                    }
                    kerminal_application::commands::CommandHistoryUnavailableReason::BackupFailed => {
                        ("命令历史安全备份失败", "Command history is unavailable")
                    }
                    kerminal_application::commands::CommandHistoryUnavailableReason::StorageLockUnavailable => {
                        ("命令历史存储锁不可用", "Command history is unavailable")
                    }
                };
                statuses.push(QuickOpenSourceStatus::Error(text(zh, en)));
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

/// Agent catalog calls pass the same cancellation token, allowing navigation only to existing sessions from the real service list.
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

/// Service failures aimed at Quick Open show only controlled error messages, never leaking error objects or connection credentials.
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
