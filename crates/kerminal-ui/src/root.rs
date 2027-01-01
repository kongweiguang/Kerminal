//! 原生工作区根视图与应用服务边界。
//!
//! @author kongweiguang

mod agent_terminal;
mod agent_terminal_pane;
mod app_keybindings;
mod canvas_geometry;
mod center_navigation;
mod command_blocks;
mod command_line_projection;
mod command_suggestions;
mod commands_target;
mod connections;
mod constructor;
mod container_panel;
mod content;
mod content_recovery;
mod content_render;
mod context_projection;
mod cursor_blink;
mod custom_agent_manager;
mod extensions;
mod external_auth;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/external_plugin_acceptance.rs"]
mod external_plugin_acceptance;
mod keybinding_actions;
mod keybinding_focus;
mod keybindings;
mod keyword_triggers;
mod modal_router;
mod operations;
pub(crate) mod pane_input;
mod pane_input_runtime;
mod pane_key_handling;
mod paste_confirm;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/plugin_acceptance.rs"]
mod plugin_acceptance;
mod plugin_commands;
mod plugin_host_api;
mod plugin_hosts;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/plugin_list_performance_acceptance.rs"]
mod plugin_list_performance_acceptance;
mod plugin_tab_close;
mod preferences;
mod proxy_runtime;
mod quick_open;
mod quit;
mod rdp_detach;
mod rdp_fullscreen;
mod render_entities;
mod render_workspace_pane;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance.rs"]
mod right_rail_acceptance;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/settings_acceptance.rs"]
mod settings_acceptance;
mod settings_sync;
mod suggestion_bridge;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/suggestions_acceptance.rs"]
mod suggestions_acceptance;
mod terminal_creation;
#[cfg(test)]
#[path = "../tests/unit/root_terminal_palette_wp3b.rs"]
mod terminal_palette_wp3b_tests;
mod types;
#[cfg(test)]
#[path = "../tests/unit/window_coordination.rs"]
mod window_coordination_tests;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/workbench_acceptance.rs"]
mod workbench_acceptance;
mod workspace_focus_routing;
mod workspace_split_flow;
#[cfg(feature = "right-rail-acceptance")]
pub use self::right_rail_acceptance::RightRailAcceptanceShellSnapshot;
#[cfg(feature = "right-rail-acceptance")]
pub use self::settings_acceptance::SettingsAcceptanceState;
#[cfg(feature = "right-rail-acceptance")]
pub use self::suggestions_acceptance::{AcceptanceImeEvent, SuggestionsAcceptanceState};
mod copy_mode;
#[cfg(test)]
#[path = "../tests/unit/root_copy_frames.rs"]
mod copy_test_frames;
mod history;
mod host_key;
mod host_signals;
mod prompt_actions;
mod pure_helpers;
mod quick_select;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance_agent.rs"]
mod right_rail_acceptance_agent;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance_compose.rs"]
mod right_rail_acceptance_compose;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance_files.rs"]
mod right_rail_acceptance_files;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance_forwarding.rs"]
mod right_rail_acceptance_forwarding;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance_operations.rs"]
mod right_rail_acceptance_operations;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance_snippets.rs"]
mod right_rail_acceptance_snippets;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/right_rail_acceptance_transfers.rs"]
mod right_rail_acceptance_transfers;
mod serial_toolbar;
mod services;
mod session_command_pump;
mod session_log_keyboard;
mod session_queue;
mod session_reconnect;
mod sidebar_containers;
mod snippet_editor;
mod split_target_picker;
mod ssh_file_drop;
mod suggestion_overlay;
mod tab_agent_panels;
mod tab_tool_contents;
#[cfg(feature = "acceptance-metrics")]
#[path = "../tests/acceptance/root/terminal_acceptance.rs"]
mod terminal_acceptance;
pub(crate) mod terminal_context_menu;
mod terminal_ime;
mod terminal_keyboard;
mod terminal_open;
mod terminal_search_overlay;
mod terminal_tool_actions;
mod terminal_tools_runtime;
mod terminal_viewport;
pub(crate) mod terminal_wheel;
mod tool_panels;
pub(crate) mod toolbar_chrome;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/root/transfer_workspace_acceptance.rs"]
pub(crate) mod transfer_workspace_acceptance;
mod update_host_recovery;
mod updates;
mod window_coordination;
#[cfg(target_os = "windows")]
pub(crate) mod windows_title_bar;
mod workbench;
mod workbench_drawers;
mod workbench_layout;
mod workbench_motion;
mod workbench_resize;
mod workspace_broadcast;
mod workspace_close;
mod workspace_file_navigation;
mod workspace_files;
mod workspace_orphan_cleanup;
mod workspace_render;
mod workspace_runtime;
mod workspace_sessions;
mod workspace_tab_creation;
mod workspace_transient;
mod zmodem;

pub use self::plugin_host_api::{PluginUiBridge, PluginUiRegistration};
pub(crate) use self::pure_helpers::{CloseRetryFocusSource, close_retry_focus_source};
use self::pure_helpers::{
    empty_workbench_slot, input_modifiers, recovery_banner_height,
    safe_relative_configuration_path, terminal_key, terminal_size_for_window,
    tracked_projection_for_input, workspace_session_notice,
};
pub use self::quit::{QuitIntent, RootHostLifecycle, RootViewEvent};
#[cfg(feature = "right-rail-acceptance")]
pub use self::right_rail_acceptance_agent::AgentAcceptanceSetup;
#[cfg(feature = "right-rail-acceptance")]
pub use self::right_rail_acceptance_compose::ComposeAcceptanceOpenRequest;
pub use self::services::{AppServices, McpStdioLaunchInfo};
use self::types::*;
pub use self::window_coordination::{
    DetachedPaneRuntime, DetachedTabTransfer, WindowCoordinator, WindowRole,
};

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    AnyElement, AnyWindowHandle, ClickEvent, Context, Entity, EventEmitter, FocusHandle,
    IntoElement, KeyDownEvent, KeyUpEvent, MouseButton, Render, SharedString, Window,
    WindowAppearance,
    component::resizable::{ResizablePanelEvent, ResizableState},
    div,
    prelude::*,
    px,
};
use kerminal_application::{
    AppError,
    platform::external_launch::{ExternalActivation, ExternalLaunchOutcome},
    preferences::{
        InterfaceLanguage, SettingsSnapshot, TerminalColorScheme, TerminalSettings, ThemeMode,
        ToolRailToolId,
    },
    sessions::{
        SessionFilter, TerminalCommandContext, UiInputProjection, UiSessionBinding,
        UiTerminalInputRequest,
    },
    workspace::{
        WorkspaceContainerRuntime, WorkspaceLocalMachineScope, WorkspaceMachineStatus,
        WorkspacePaneMode, WorkspaceSessionPane, WorkspaceSessionSnapshot, WorkspaceSessionTab,
        WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    agents::{AgentSessionScope, AgentTargetBinding, AgentTargetLiveStatus},
    commands::SuggestionQueryMode,
    files::{ContainerRuntime, FileEndpoint},
    identity::{HostId, PaneId, SessionId, TabId},
    operations::{ContainerTarget, TmuxTarget},
    preferences::ConfigurationRecoveryState,
    sessions::{SessionLifecycle, SessionOwner, SessionTarget, TerminalSize},
    workspace::TerminalLayoutNode,
};
use kerminal_terminal::{
    input::{InputModifiers, TerminalInputEvent},
    snapshot::{RenderSnapshot, TerminalPalette},
};
use tokio_util::sync::CancellationToken;

use crate::{
    features::connections::HostNavigation,
    features::editor::{FileEditorWorkspace, FileEditorWorkspaceEvent},
    features::preferences::{PreferencesEvent, PreferencesPanel, PreferencesPanelServices},
    features::workspace_panes::{
        SplitCandidatePreview, SplitCandidateProbeContext, WorkspacePaneEvent,
    },
    features::workspace_tabs::{WorkspaceTabEvent, WorkspaceTabs, WorkspaceTabsCreateEvent},
    terminal_canvas::{
        ExternalFileDropHandler, TerminalLinkCandidateId, TerminalLinkDiscoveryCache,
        TerminalLinkSnapshot, TerminalLinkSnapshotIdentity,
    },
    terminal_metrics::TerminalMetrics,
    theme::{
        ThemeTokens, apply_theme_mode, terminal_background_color, terminal_palette_for_mode,
        terminal_palette_for_settings,
    },
};

use self::pane_input::PaneTerminalInputHandler;
use self::terminal_search_overlay::terminal_search_overlay_element;
use self::updates::{UpdateInstallGuard, UpdateInstallRequest};
use self::workspace_close::{
    WorkspaceDeferredCloseIntent, WorkspaceResourceOperationEntry,
    is_last_committed_workspace_pane, is_removed_uncommitted_workspace_pane,
};
use self::workspace_runtime::{RuntimePanePhase, WorkspaceRuntime};
use crate::features::workspace_controller::{WorkspaceController, WorkspaceControllerEffect};

const SIDEBAR_WIDTH: f32 = 220.0;
const TOOL_RAIL_WIDTH: f32 = 44.0;
const TAB_BAR_HEIGHT: f32 = 38.0;
const STATUS_BAR_HEIGHT: f32 = 26.0;
const RECOVERY_BANNER_HEADER_HEIGHT: f32 = 32.0;
const RECOVERY_ISSUE_ROW_HEIGHT: f32 = 16.0;
const KEY_TEXT_COMMIT_WINDOW: Duration = Duration::from_millis(120);

/// GPUI 原生终端工作区；每个标签保留自己的 session ID 和不可变渲染快照。
pub struct RootView {
    /// 异步 session ACK 需要回到 Root 所属窗口，以便安装带窗口上下文的 follow-up UI。
    window_handle: AnyWindowHandle,
    /// 角色决定会话持久化和关闭范围；所有窗口仍复用同一组应用服务。
    window_role: WindowRole,
    /// 桌面宿主注入的窗口集合只用于协调关闭，不持有应用运行时。
    window_coordinator: Option<std::rc::Rc<std::cell::RefCell<WindowCoordinator>>>,
    /// 预订订阅和实际转移期间保留源身份及唯一载荷，禁止重入同一窗口事务。
    window_transfer_preparing: Option<TabId>,
    pending_window_transfer: Option<DetachedTabTransfer>,
    /// 本窗口独立关闭时保留选择与全局退出轮次，不关闭共享运行时。
    secondary_close: Option<window_coordination::SecondaryCloseState>,
    /// 全屏只属于原 RDP 标签与该窗口的生命周期。
    rdp_fullscreen: Option<rdp_fullscreen::RdpFullscreenState>,
    rdp_fullscreen_generation: u64,
    /// 每个独立窗口仍由原内容实例拥有，标签身份是唯一索引。
    rdp_detached: std::collections::HashMap<TabId, rdp_detach::DetachedRdpState>,
    /// 记录异步打开中的独立 RDP 窗口及其内容代次，防止连续触发拆出或过期回执误清状态。
    rdp_detaching:
        std::collections::HashMap<TabId, crate::plugins::content::ContentInstanceIdentity>,
    services: AppServices,
    /// Close-to-tray is enabled only after the desktop confirms a real tray owner.
    tray_owner_installed: bool,
    is_creating_session: bool,
    pending_terminal_creation_owner: Option<PendingTerminalCreationOwner>,
    status: Option<SharedString>,
    /// 短提示按已观察消息分代，迟到的自动关闭不能清除之后的提示。
    status_toast_revision: u64,
    status_toast_observed: Option<String>,
    configuration_recovery: ConfigurationRecoveryState,
    /// 只缓存已通过 PreferencesService 加载或保存的 typed 快照，供绘制和交互共享。
    settings_snapshot: Option<SettingsSnapshot>,
    window_appearance: WindowAppearance,
    /// 每个 SessionId 独立 FIFO，慢 SSH 写入不会阻塞其它会话的键盘与控制操作。
    session_commands: session_queue::SessionCommandQueues,
    /// 高精度滚轮余量按不可变 pane binding 保存，关闭或换代时清除。
    terminal_wheels: terminal_wheel::TerminalWheelState,
    /// 快速选择仅持有当前可见快照及短暂提示前缀。
    quick_select: Option<quick_select::QuickSelectState>,
    /// Vi 复制模式随输入 owner 失焦、关闭或换代而撤销。
    copy_mode: Option<copy_mode::KeyboardCopyMode>,
    /// 串口控件保留精确 binding 与原设备句柄，关闭后立即释放。
    serial_toolbars: HashMap<SessionId, serial_toolbar::BoundSerialToolbar>,
    /// 工具条随设备解绑，已发出的设备操作仍须消费一次回执。
    serial_requests: serial_toolbar::SerialRequests,
    /// 关键词触发只保留有界会话水位，不保存终端正文。
    keyword_triggers: keyword_triggers::KeywordTriggerRuntime,
    /// SSH 拖放气泡只持有用户刚选择的固定会话与路径。
    pending_ssh_drop: Option<ssh_file_drop::PendingSshDrop>,
    /// 指纹确认和写入回执共用代次，旧对话框不能续接新目标。
    host_key_generation: u64,
    /// Ready pane 的 snapshot watcher 与 pane 共享取消边界；关闭开始时立即停止后续更新。
    session_watch_cancellations: HashMap<SessionId, CancellationToken>,
    zmodem_ui: zmodem::ZmodemUiState,
    /// 只复用与真实 owner 和 generation 完全一致的输入 handler。
    pane_input_handlers: HashMap<SessionId, PaneInputRegistration>,
    /// 只读绑定在 shell 退出后保留，输入 handler 的撤销不应丢弃历史操作归属。
    terminal_view_bindings: HashMap<SessionId, UiSessionBinding>,
    pane_input_binding_requests: HashMap<SessionId, terminal_open::PaneInputBindingRequest>,
    pane_input_binding_failures: HashSet<SessionId>,
    pane_input_binding_request_generation: u64,
    /// 输入绑定异步完成后，只有原 pane 意图和焦点仍成立才允许恢复焦点。
    pending_pane_focus_intent: Option<PendingPaneFocusIntent>,
    pane_focus_intent_generation: u64,
    /// Rail 显式居中保存只保留一次来源；复用用户导航代次，不为配置重投影建立另一套焦点状态。
    pending_tool_rail_placement_focus: Option<tool_panels::ToolRailPlacementFocusIntent>,
    /// 按键复用上一帧真正采用的紧凑布局与活动工具；只是绘制事实，不另算预算、不保存用户设置。
    tool_rail_rendered_compact: (bool, Option<ToolRailToolId>),
    #[cfg(feature = "right-rail-acceptance")]
    right_rail_acceptance_active_override: bool,
    /// 广播目标保留校验时的完整 UI binding，重连后旧输入必须由 SessionService CAS 拒绝。
    broadcast_session_ids: Option<Vec<UiSessionBinding>>,
    broadcast_generation: u64,
    pending_broadcast_generation: Option<u64>,
    /// 群发草稿、目标和可见性按 Tab 保活，不与 Agent 或后台会话共用选区。
    workspace_broadcast: workspace_broadcast::WorkspaceBroadcastRuntime,
    pending_key_commits: VecDeque<PendingKeyCommit>,
    key_commit_generation: u64,
    /// 只保留当前设置编译的 keymap；配置替换时会清除未完成的 chord 前缀。
    keybinding_runtime: keybindings::RootKeybindingRuntime,
    /// 命令与标签通知由窗口持有取消资源，导航不改变已经捕获的调用目标。
    plugin_commands: plugin_commands::PluginCommandState,
    /// chord 前缀绑定到具体的 GPUI 焦点句柄，防止同一 scope 的控件之间串接。
    keybinding_focus: keybinding_focus::KeybindingFocusTracker<FocusHandle>,
    /// 输入建议候选只由桥接 controller 持有；缓存 context 仅用于绑定和 CAS 版本校验。
    terminal_command_suggestions: command_suggestions::TerminalCommandSuggestionBridge,
    /// 等待会话 FIFO 空闲再发起只读 Shell 探测，避免探测按键插入尚未完成的用户输入。
    pending_suggestion_snapshot: Option<(command_suggestions::TerminalSuggestionSnapshotJob, bool)>,
    terminal_command_contexts: HashMap<SessionId, CachedTerminalCommandContext>,
    /// 命令正文仅由同 binding 的 FIFO 输入 ACK 推进，不从终端渲染内容反推。
    command_line_projection: command_line_projection::CommandLineProjection,
    suggestion_menu: Option<Entity<command_suggestions::TerminalCommandSuggestionMenu>>,
    suggestion_menu_binding: Option<UiSessionBinding>,
    _suggestion_menu_subscription: Option<gpui_kit::Subscription>,
    focus_handle: FocusHandle,
    /// 窄窗口工作台抽屉的独立焦点边界；打开前焦点保存在 Root 以便关闭后精确恢复。
    compact_drawer_focus_handle: FocusHandle,
    compact_drawer_return_focus: Option<FocusHandle>,
    compact_host_drawer_open: bool,
    compact_tool_drawer_open: bool,
    /// 短窗中焦点终端工具的临时抽屉态，不修改用户手动折叠偏好。
    /// 当前窗口单例设置临时标签身份；与共享 SFTP 工作台标签对称，不持久化到工作区快照。
    preferences_tab_id: TabId,
    preferences_tab_open: bool,
    preferences_tab_generation: u64,
    /// 批量关闭包含设置标签时记录待完成的持久批次，待持久标签全部关闭后再触发设置关闭门禁。
    preferences_close_after_batch: Option<Vec<TabId>>,
    /// 打开或切入设置标签前是否正处于共享 SFTP 工作台，关闭设置时据此优先回退到原工作台而不是误切回终端。
    preferences_return_to_sftp_workbench: bool,
    /// 主机编辑器独立使用模态焦点边界；关闭只恢复焦点，不切换工作区或重建会话。
    connections_modal_focus_handle: FocusHandle,
    connections_modal_open: bool,
    /// 从主机编辑弹框跳转至设置（如 Profile 管理）时临时挂起弹框，保留表单草稿并在返回/关闭设置后恢复。
    connections_modal_suspended_for_preferences: bool,
    /// 外部认证提示和主机编辑共用单一 Root 遮罩与焦点边界，不留在左栏子树里。
    connection_prompt_modal_open: bool,
    connections_modal_return_focus: Option<FocusHandle>,
    connections_modal_generation: u64,
    /// 分组重命名开始时的中心工作区；离开连接页或显式导航后立即作废，防止迟到保存回执劫持导航。
    group_rename_return_surface: Option<CenterPanel>,
    /// 操作/文件危险确认只保存当前 feature owner；表单基线与提交仍由该 Entity 持有。
    root_confirmation_owner: Option<RootConfirmationOwner>,
    root_confirmation_operations_view: Option<Entity<crate::features::operations::OperationsView>>,
    root_confirmation_file_pane: Option<Entity<crate::features::files::FilesPane>>,
    root_confirmation_editor: Option<Entity<FileEditorWorkspace>>,
    root_confirmation_return_focus: Option<FocusHandle>,
    root_confirmation_generation: u64,
    /// 片段编辑器弹层只保存焦点生命周期；草稿和保存状态仍由唯一 CommandsView 持有。
    snippet_editor_modal_focus_handle: FocusHandle,
    snippet_editor_modal_open: bool,
    snippet_editor_modal_return_focus: Option<FocusHandle>,
    snippet_editor_modal_generation: u64,
    custom_agent_manager: Option<Entity<crate::features::agents::CustomAgentLauncherManager>>,
    custom_agent_manager_subscription: Option<gpui_kit::Subscription>,
    custom_agent_manager_return_focus: Option<FocusHandle>,
    reported_focus_session: Option<SessionId>,
    _focus_in_subscription: gpui_kit::Subscription,
    _focus_out_subscription: gpui_kit::Subscription,
    _floating_drag_focus_lost_subscription: gpui_kit::Subscription,
    terminal_tools_runtime: terminal_tools_runtime::TerminalToolsRuntime,
    /// 命令块的异步快照与正文读取按工具 Entity 和 pane generation 隔离。
    command_block_runtime: command_blocks::CommandBlockRuntime,
    center_panel: CenterPanel,
    theme_mode: ThemeMode,
    terminal_metrics: TerminalMetrics,
    terminal_scrollback: usize,
    files_pane: Option<Entity<crate::features::files::FilesPane>>,
    sftp_panel: Option<Entity<crate::features::files::FilesPane>>,
    /// 跨标签记忆用户偏好的右栏文件视图模式（列表或树形），避免新建 SFTP 面板总是回退到列表。
    preferred_files_view_mode: crate::features::files::FilesViewMode,
    preferences_panel: Entity<PreferencesPanel>,
    file_editor_workspace: Option<Entity<FileEditorWorkspace>>,
    _editor_confirmation_observer: Option<gpui_kit::Subscription>,
    commands_view: Option<Entity<crate::features::commands::CommandsView>>,
    _snippet_editor_visibility_subscription: Option<gpui_kit::Subscription>,
    _snippet_terminal_fill_subscription: Option<gpui_kit::Subscription>,
    _snippet_current_command_subscription: Option<gpui_kit::Subscription>,
    _snippet_host_move_subscription: Option<gpui_kit::Subscription>,
    connections_panel: Option<Entity<crate::features::connections::ConnectionsPanel>>,
    operations_view: Option<Entity<crate::features::operations::OperationsView>>,
    _operations_event_subscription: Option<gpui_kit::Subscription>,
    /// 代理面板只读取真实 UI SSH pane 绑定，不从运维页或当前 Tab 猜目标。
    proxy_panel: Option<Entity<crate::features::operations::proxy_panel::ProxyApplicationPanel>>,
    _proxy_panel_event_subscription: Option<gpui_kit::Subscription>,
    proxy_runtime: proxy_runtime::ProxyRuntime,
    /// 首次 SSH 自动代理结论保留原绑定；显式重试只消费应用签发的一次性能力。
    initial_proxy_notice: Option<proxy_runtime::InitialProxyNotice>,
    /// 每个一次性 exec pane 绑定原始容器目标，终态或确认关闭后才刷新该目标。
    container_exec_refresh_targets: HashMap<PaneId, ContainerExecRefreshTarget>,
    agents_panel: Option<Entity<crate::features::agents::AgentsPanel>>,
    /// 标签仅拥有面板状态；PTY 和 Agent 目标不随普通切换重建或重绑。
    agent_panel_tab_id: Option<TabId>,
    retained_agent_panels: HashMap<Option<TabId>, tab_agent_panels::RetainedAgentPanel>,
    /// 仅在候选语义发生变化时通知 Agent panel，避免终端输出刷新造成候选面板重绘风暴。
    agent_target_candidate: CachedAgentTargetCandidate,
    /// Agent 面板固定在右栏；折叠只隐藏视图，不销毁会话或实体。
    right_dock_collapsed: bool,
    agent_terminal_tools: Option<Entity<crate::features::terminal_tools::TerminalToolsView>>,
    _agent_terminal_tools_event_subscription: Option<gpui_kit::Subscription>,
    /// 搜索表单位于工具实体外的画布宿主；局部显隐变化必须同步刷新 Root 的挂载投影。
    _agent_terminal_tools_observer_subscription: Option<gpui_kit::Subscription>,
    /// Agent 右栏工具区独立折叠，避免联动中央终端工具的可见状态。
    updates_panel: Entity<crate::features::updates::UpdatesPanel>,
    _updates_observer_subscription: gpui_kit::Subscription,
    /// Quick Open overlay is always mounted; its view owns modal focus and renders zero-size while closed.
    quick_open_view: Option<Entity<crate::features::quick_open::QuickOpenView>>,
    /// Quick Open 在子 Entity 事件回调期间不可安全 read；Root 用镜像状态阻断迟到的终端输入。
    quick_open_modal_open: bool,
    /// 非终端发起控件独立于命令目标；终端焦点仍通过 session incarnation 门禁恢复。
    quick_open_return_focus: Option<FocusHandle>,
    _quick_open_event_subscription: Option<gpui_kit::Subscription>,
    /// MCP panel only observes and controls the desktop composition root's shared runtime owner.
    mcp_runtime_panel: Option<Entity<crate::features::mcp_runtime::McpRuntimePanel>>,
    selected_agent_session_id: Option<kerminal_domain::identity::AgentSessionId>,
    agent_terminal_session_id: Option<SessionId>,
    agent_terminal_snapshot: Option<RenderSnapshot>,
    agent_terminal_size: Option<TerminalSize>,
    /// 从 SessionService 投影读取真实生命周期；None 表示新绑定仍在确认中。
    agent_terminal_lifecycle: Option<SessionLifecycle>,
    /// Agent PTY 点击后明确保留焦点身份，不借用中央工作区当前 Pane。
    focused_agent_terminal: bool,
    agent_terminal_visible: bool,
    /// 显式新建的单次焦点意图；异步首帧必须仍匹配用户原焦点和目标才能消费。
    pending_agent_focus_intent: Option<agent_terminal::PendingAgentFocusIntent>,
    /// 底部工具折叠仅隐藏 Entity；会话、事件订阅和后台任务继续由 Root 保活。
    /// 记录已入队但尚未确认的 Agent 尺寸，避免布局重绘时重复排入同尺寸 RPC。
    pending_agent_resizes: HashMap<SessionId, TerminalSize>,
    /// 同一失败尺寸不随重绘自动重试；尺寸改变或输入归属换代后解除，关闭时随 handler 清理。
    failed_session_resizes: HashMap<SessionId, TerminalSize>,
    agent_watch_generation: u64,
    agent_watch_cancellation: CancellationToken,
    agent_needs_snapshot: bool,
    selected_host_id: Option<HostId>,
    /// 扩展主机选择不进入只支持内置 SSH 的运维投影，工具贡献仍可读取其稳定身份。
    selected_plugin_host_id: Option<HostId>,
    _files_pane_subscriptions: Option<workspace_files::FilesPaneSubscriptions>,
    _sftp_panel_subscriptions: Option<workspace_files::FilesPaneSubscriptions>,
    _editor_event_subscription: Option<gpui_kit::Subscription>,
    _preferences_event_subscription: gpui_kit::Subscription,
    _connections_event_subscription: Option<gpui_kit::Subscription>,
    _connections_editor_observer: Option<gpui_kit::Subscription>,
    host_navigation: Option<Entity<HostNavigation>>,
    _host_navigation_event_subscription: Option<gpui_kit::Subscription>,
    /// 唯一 Root 校验来源身份并接收资源 ACK，选择器本身不启动会话。
    split_target_picker: Entity<split_target_picker::SplitTargetPicker>,
    /// 每次打开使用独立请求身份，旧弹层的关闭和选择不得影响同来源的新请求。
    split_target_picker_generation: u64,
    /// 多选分屏按 ACK 串行启动；一次只占用 controller 的单个候选资源槽位。
    split_open_batch: Option<split_target_picker::PendingSplitBatch>,
    /// 批量分屏中止后写入的摘要；失败候选被自动丢弃时据此精确清理，避免残留状态。
    split_batch_abort_status: Option<SharedString>,
    _split_target_picker_event_subscription: gpui_kit::Subscription,
    _agent_event_subscription: Option<gpui_kit::Subscription>,
    _updates_event_subscription: gpui_kit::Subscription,
    workspace_session_state: Option<kerminal_application::workspace::WorkspaceSessionLoad>,
    workspace_session_error: Option<SharedString>,
    /// 保留保存或只读核对失败，避免普通短时提示消失后失去恢复入口。
    workspace_persistence_error: Option<SharedString>,
    /// 用户显式收起当前保存恢复浮层；新的保存故障或退出阻断会自动重新展开。
    workspace_persistence_notice_dismissed: bool,
    /// 只允许一笔只读核对；回执仍须匹配发起时的持久化状态。
    workspace_persistence_readback_in_flight: bool,
    /// 已验证的 v3 typed reducer 与运行态 pane 映射共同决定恢复、布局和持久化。
    workspace_controller: Option<WorkspaceController>,
    workspace_runtime: WorkspaceRuntime,
    /// 非终端 workspace tab 按稳定 TabId 持有文件面板和恢复状态。
    workspace_files: workspace_files::WorkspaceFileRuntime,
    /// 资源或退出确认占用期间合并编辑器投影，解除门禁后再协调主导航。
    editor_navigation_sync_pending: bool,
    /// 文件入口保存明确的展示来源，活动传输标签不会抢占共享 SFTP 工作台。
    files_workspace_selection: workspace_files::FilesWorkspaceSelection,
    /// 共享 SFTP 工作台使用窗口内固定身份，不进入工作区文档或独立传输资源生命周期。
    sftp_workbench_tab_id: TabId,
    sftp_workbench_tab_open: bool,
    /// 只在批量持久标签全部收到成功回执后关闭工作台；失败批次保留此意图供原目标重试。
    sftp_workbench_close_after_batch: Option<Vec<TabId>>,
    /// 中央导航或 picker 新建表单推进意图代次；连接确认模态的焦点变化保留本次 SFTP 意图。
    surface_navigation_generation: u64,
    /// 仅在侧栏显式请求后保留 host 与 pane 身份；导航变化或请求替换立即失效。
    pending_sidebar_container: Option<sidebar_containers::SidebarContainerRequest>,
    pending_sftp_navigation: Option<connections::SftpNavigationRequest>,
    pending_plugin_host_open: Option<plugin_hosts::PendingPluginHostOpen>,
    /// 共享打开与独立传输共用最新意图身份，旧预检不得覆盖后续请求状态。
    latest_sftp_request_id: Option<String>,
    pending_sftp_transfer_navigation: Option<connections::SftpNavigationRequest>,
    /// 仅工作台选择器的专用创建流程可在保存后回投；窗口重建不恢复此一次性意图。
    pending_sftp_host_creation: Option<connections::PendingSftpHostCreation>,
    /// 双侧选择各自冻结来源；复用连接面板的单个连接确认通道依次处理。
    pending_file_sftp_selections: VecDeque<connections::FileSftpSelectionRequest>,
    active_file_sftp_selection: Option<connections::FileSftpSelectionRequest>,
    /// orphan session 的可见重试入口只投影 WorkspaceRuntime 中保留的实际资源 owner。
    workspace_orphan_cleanup_panel:
        Option<Entity<workspace_orphan_cleanup::WorkspaceOrphanCleanupPanel>>,
    _workspace_orphan_cleanup_subscription: Option<gpui_kit::Subscription>,
    /// 工作区标签和递归分屏 Entity 按稳定 TabId 持有，保存/切换只更新其投影。
    workspace_tabs_view: Entity<WorkspaceTabs>,
    _workspace_tabs_subscription: gpui_kit::Subscription,
    _workspace_tabs_create_subscription: gpui_kit::Subscription,
    /// 名称编辑不发业务事件；观察标签实体变更，让工作台按编辑态即时调整标题栏宽度。
    _workspace_tabs_observer_subscription: gpui_kit::Subscription,
    /// 视觉进度独立于终端与面板布局，短帧不会改变持久化的尺寸意图。
    workbench_motion: Entity<workbench_motion::WorkbenchMotion>,
    /// 尺寸 Entity 只负责窗口布局；持久意图仍交给 Preferences 的唯一 settings CAS owner。
    workbench_sidebar_resizable_state: Entity<ResizableState>,
    /// 侧栏宽度参与标题栏定位；只在 Kit 确认一次 resize 后通知 Root 重新读取像素宽度。
    _workbench_sidebar_resize_subscription: gpui_kit::Subscription,
    /// 侧栏折叠前的面板宽度；展开时在新布局完成测量后恢复，避免外层分组重算比例。
    workbench_sidebar_restore_width: Option<gpui_kit::Pixels>,
    /// 侧栏切换前的右 Dock 宽度；Dock 暂时卸载时仍保留目标值。
    workbench_dock_restore_width: Option<gpui_kit::Pixels>,
    workbench_sidebar_restore_pending: bool,
    workbench_dock_restore_pending: bool,
    workbench_layout_restore_generation: u64,
    /// 仅关联最新用户意图与收据，不复制 settings revision 或写入状态机。
    workbench_layout_intent: Option<workbench::PendingWorkbenchLayout>,
    /// 独立保留旧请求失败；普通状态消息与 watcher 不能隐藏未解决的布局写入。
    workbench_layout_save_error: Option<SharedString>,
    /// 上边恢复保留逻辑高度，窄窗有效高度不替换目标；隐藏时等重新挂载。
    workbench_top_restore_height: Option<gpui_kit::Pixels>,
    workbench_top_restore_pending: bool,
    /// 底部恢复保留逻辑高度，窄窗有效高度不替换目标；隐藏时等重新挂载。
    workbench_bottom_restore_height: Option<gpui_kit::Pixels>,
    workbench_bottom_restore_pending: bool,
    /// 折叠只隐藏主机列表，展开时继续使用同一个 ResizableState 恢复用户宽度。
    host_sidebar_collapsed: bool,
    /// 副窗口一旦发生本窗侧栏折叠或面板尺寸手势，即独立维护运行态布局，不被首次迟到或主窗口广播覆盖。
    secondary_workbench_layout_customized: bool,
    /// 右侧 dock 折叠时暂不渲染分组，但继续保留其尺寸状态与工具 Entity。
    workbench_dock_resizable_state: Entity<ResizableState>,
    /// 左侧工具与终端共享一组可恢复尺寸，偏好只在真实 resize 回调中提交。
    workbench_left_tool_resizable_state: Entity<ResizableState>,
    /// 上边工具拖动高度归 Root 持有，窗口变矮时临时夹紧不替换用户原始尺寸。
    workbench_top_resizable_state: Entity<ResizableState>,
    /// 底部工具拖动高度归 Root 持有，窗口变矮时临时夹紧不替换用户原始尺寸。
    workbench_bottom_resizable_state: Entity<ResizableState>,
    /// 每个宿主的工具状态由同一 Root 持有，停靠变化不会复制/重建 feature Entity。
    tool_rail_state: workbench::ToolRailPanelState,
    /// 工作台 `+` 新建/导入菜单的受控开关与活跃弹出菜单实例，兼容实景拖拽与点击展开。
    create_host_menu_open: bool,
    suppress_next_create_host_click: bool,
    create_host_menu: Option<Entity<gpui_kit::component::menu::PopupMenu>>,
    /// 实景工具栏拖拽中的源项、预览实体弱引用与释放订阅；
    /// 拖拽正常结束或被取消时立即随预览实体释放回收，避免污染后续标签、主机或分屏拖拽。
    active_toolbar_drag: Option<workbench::ActiveToolbarDrag>,
    context_panel: Option<Entity<crate::features::context::ContextPanel>>,
    _context_panel_event_subscription: Option<gpui_kit::Subscription>,
    logs_view: Option<Entity<crate::features::commands::LogsView>>,
    _logs_fill_subscription: Vec<gpui_kit::Subscription>,
    /// 记录正在异步导出输出的 pane，防止快速连点写出重复快照文件。
    export_in_flight: HashSet<PaneId>,
    /// 无头首绘回归只读记录实际交给 LogsView 的目标，不参与调度或生产行为。
    /// 常驻字段配合 `cfg!(test)` 写入，避免 `src` 出现测试专属属性；生产不读取该记录。
    #[cfg_attr(not(test), allow(dead_code))]
    projected_logs_target_for_test: Option<crate::features::commands::LogsTarget>,
    tool_rail_operations_views:
        BTreeMap<ToolRailToolId, Entity<crate::features::operations::OperationsView>>,
    _tool_rail_operations_subscriptions: BTreeMap<ToolRailToolId, gpui_kit::Subscription>,
    /// 运行期经由 tmux 面板附加到普通终端 pane 的会话记录；不写入持久工作区快照。
    runtime_tmux_attachments: HashMap<PaneId, operations::RuntimeTmuxAttachment>,
    /// 固定 Ports 面板持有独立代理投影，避免与完整运维页共享选择和操作回执。
    tool_rail_proxy_panels: BTreeMap<
        ToolRailToolId,
        Entity<crate::features::operations::proxy_panel::ProxyApplicationPanel>,
    >,
    _tool_rail_proxy_panel_subscriptions: BTreeMap<ToolRailToolId, gpui_kit::Subscription>,
    /// 右栏内容按稳定 TabId 换挂，抽屉宽度仍由共享状态持有。
    tab_tool_contents_tab_id: Option<TabId>,
    retained_tab_tool_contents: HashMap<Option<TabId>, tab_tool_contents::RetainedTabToolContents>,
    /// 手动终端重连按 pane incarnation 持有尝试和迟到回执门禁。
    session_reconnect: session_reconnect::SessionReconnectController,
    workspace_renders: HashMap<TabId, Entity<workspace_render::WorkspaceRender>>,
    /// 内容视图按 Page/Tab 身份保活，关闭失败仍由此宿主持有资源。
    content_host: crate::plugins::content::ContentHost,
    /// 扩展重启确认链只保留一个进行中的会话快照，页面实体已由设置弹框持有。
    extensions_restart_pending: bool,
    plugin_tools: crate::plugins::tools::PluginTools,
    plugin_tab_close_deadlines: BTreeMap<TabId, std::time::Instant>,
    active_content_scope: Option<crate::plugins::content::ContentScope>,
    content_window_active: bool,
    /// 原生验收用：窗口激活 observer 实际触发的激活/失活次数；普通生产不读取。
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    acceptance_activation_events: usize,
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    acceptance_deactivation_events: usize,
    content_failures: BTreeMap<crate::plugins::content::ContentScope, SharedString>,
    // Page 没有标签控制器的恢复回执，必须独立确认激活、显示与焦点后才能挂载。
    ready_content_pages: HashSet<String>,
    workspace_render_subscriptions: HashMap<TabId, gpui_kit::Subscription>,
    /// 每个真实 pane 使用自己的工具视图，避免拖选/链接事件借用活动 Tab 的临时状态。
    workspace_tools: HashMap<SessionId, Entity<crate::features::terminal_tools::TerminalToolsView>>,
    workspace_tool_subscriptions: HashMap<SessionId, gpui_kit::Subscription>,
    /// 链接索引只随已接受的可见 pane 快照更新；关闭 pane 时随运行态一起回收。
    terminal_link_discovery_caches: HashMap<PaneId, TerminalLinkDiscoveryCache>,
    /// 重试或关闭同一 PaneId 时递增代次，使旧异步回执不能重新绑定已经替换的资源。
    workspace_restore_generations: HashMap<PaneId, u64>,
    /// 只为当前验收进程中新建的本地 pane 暂存一次性 echo probe 身份；普通恢复不会生成标记。
    #[cfg(feature = "acceptance-metrics")]
    pending_fresh_terminal_probes: HashMap<PaneId, u64>,
    workspace_restore_cancellations: HashMap<PaneId, CancellationToken>,
    /// Split/close reducer 的单个 pending resource operation 以稳定 pane 身份关联。
    workspace_resource_operations: HashMap<PaneId, WorkspaceResourceOperationEntry>,
    /// 终端 Tab 确认弹层前捕获一次焦点；取消或成功 Close 事件会消费同一请求代次。
    pending_close_tab_confirmation_focus: Option<workspace_close::PendingCloseTabConfirmationFocus>,
    /// 批量确认的焦点票据按冻结 intent 保留至最后一个资源 ACK，失败重试不重捕。
    pending_close_batch_confirmation_focus:
        Option<workspace_close::PendingCloseBatchConfirmationFocus>,
    pending_close_batch_focus: Option<workspace_close::PendingCloseBatchFocus>,
    /// 工作区关闭来源核对只保留一个冻结请求；代次使迟到查询不能回投旧意图。
    transfer_close_guard_generation: u64,
    pending_transfer_close_guard: Option<workspace_close::PendingTransferCloseGuard>,
    /// 有仓储时先等待初次分类读取，避免用户新建覆盖尚未加载的 workspace。
    workspace_load_pending: bool,
    /// 一个外部 activation 同一时刻只跑一次，避免 IPC 重投并发创建重复临时连接。
    pending_external_activations: Vec<ExternalActivation>,
    external_ssh_attempts: HashMap<PaneId, external_auth::ExternalSshAttempt>,
    pending_external_password_offers: VecDeque<(PaneId, u64)>,
    pending_external_password_retry: Option<external_auth::ExternalPasswordRetryTicket>,
    pending_quit_intent: Option<QuitIntent>,
    /// 准备失败仍属可用工作台；独立保存原错，直到用户取消或真正派发收尾。
    quit_preparation_failure: Option<SharedString>,
    quit_ready_emitted: bool,
    quit_ready_intent: Option<QuitIntent>,
    host_lifecycle: RootHostLifecycle,
    /// 只在向 desktop 派发收尾事件时置位；Stopping 也用于仍可取消的 workspace 保存准备阶段。
    host_shutdown_requested: bool,
    /// 停止投影首次出现时撤销旧输入焦点，此后保留重试按钮的键盘焦点。
    host_shutdown_view_shown: bool,
    /// 宿主失败原因独立于普通任务状态，迟到回执不能抹掉安全退出所需的原始诊断。
    host_failure_message: Option<SharedString>,
    /// executor 只投影 intake 与受管任务数量；任务清零不能替代宿主资源清理回执。
    application_task_snapshot: kerminal_application::executor::ApplicationTaskSnapshot,
    failed_quit_intent: Option<QuitIntent>,
    update_install_guard: UpdateInstallGuard,
    pending_update_install: Option<UpdateInstallRequest>,
    /// 副窗口转交的安装句柄没有主窗口面板状态，失败重试需要直接使用原句柄。
    delegated_update_install: bool,
    terminal_color_scheme: TerminalColorScheme,
    cursor_blink_enabled: bool,
    cursor_blink_phase_visible: bool,
    /// 宿主信号监听和视觉响铃与窗口同寿命；代次防止旧计时器关闭较新的反馈。
    host_signal_task: Option<gpui_kit::Task<()>>,
    visual_bells: HashMap<SessionId, u64>,
    visual_bell_generation: u64,
    /// 按会话保活的独立终端窗格实体，隔离闪烁、响铃与单窗格快照的重绘半径。
    terminal_pane_views: HashMap<SessionId, Entity<crate::terminal_canvas::TerminalPaneView>>,
    /// 唯一窗口级时钟随 Root 释放，失焦时保持可见且不触发无效重绘。
    cursor_blink_task: Option<gpui_kit::Task<()>>,
    /// 窗口释放时取消插件 UI 接收循环，防止后台请求等待已关闭窗口。
    plugin_ui_task: Option<gpui_kit::Task<()>>,
    pending_palette_update: Option<(TerminalPalette, usize, u64)>,
    palette_update_running: bool,
    /// 只让最新设置请求发布错误状态，旧重配失败不能覆盖后来成功的用户操作。
    palette_update_generation: u64,
    _appearance_subscription: gpui_kit::Subscription,
    /// 原生窗口失活立即结束拖选和组合，不依赖下一次鼠标事件或重绘才能停止后台手势。
    _terminal_activation_subscription: gpui_kit::Subscription,
    /// 窗口几何改变时在下一帧之前核对共享片段实体的宿主。
    _window_bounds_subscription: gpui_kit::Subscription,
}

impl RootView {
    /// 在原始容器 exec 目标上记脏；面板切换目标后也不会刷新另一个容器。
    pub(super) fn mark_container_exec_target_dirty(
        &mut self,
        pane_id: &PaneId,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.container_exec_refresh_targets.remove(pane_id) else {
            return;
        };
        target.operations.update(cx, |view, cx| {
            view.mark_container_target_dirty(target.host_id, target.runtime, cx);
        });
    }

    /// 为一次 pane 恢复/重试分配唯一代次；替换前先协作取消旧任务，迟到成功由调用方清理。
    pub(super) fn begin_workspace_restore(&mut self, pane_id: &PaneId) -> (u64, CancellationToken) {
        if let Some(previous) = self.workspace_restore_cancellations.remove(pane_id) {
            previous.cancel();
        }
        let generation = self
            .workspace_restore_generations
            .entry(pane_id.clone())
            .and_modify(|value| *value = value.wrapping_add(1).max(1))
            .or_insert(1);
        let generation = *generation;
        let cancellation = CancellationToken::new();
        self.workspace_restore_cancellations
            .insert(pane_id.clone(), cancellation.clone());
        (generation, cancellation)
    }

    /// 只接受仍拥有同一恢复令牌的异步回执，防止关闭/重试后的旧 PTY 被重新发布。
    pub(super) fn workspace_restore_is_current(&self, pane_id: &PaneId, generation: u64) -> bool {
        self.workspace_restore_generations.get(pane_id) == Some(&generation)
            && self
                .workspace_restore_cancellations
                .get(pane_id)
                .is_some_and(|token| !token.is_cancelled())
    }

    /// 关闭或放弃 pane 时使所有未完成恢复失效，并释放其 executor 子任务；只清除与被取消代次一致的验收标记。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_workspace_restore(&mut self, pane_id: &PaneId) {
        self.external_ssh_attempts.remove(pane_id);
        self.pending_external_password_offers
            .retain(|(queued, _)| queued != pane_id);
        let generation = self.workspace_restore_generations.get(pane_id).copied();
        let owner_tab_id = self
            .pending_terminal_creation_owner
            .as_ref()
            .filter(|owner| owner.pane_id == *pane_id && Some(owner.generation) == generation)
            .map(|owner| owner.tab_id.clone());
        let runtime_tab_id = self
            .workspace_runtime
            .pane(pane_id)
            .map(|pane| pane.tab_id.clone());
        if let Some(generation) = generation {
            self.cancel_pending_terminal_creation_for_pane(pane_id, generation);
        }
        if let Some(tab_id) = runtime_tab_id.or(owner_tab_id)
            && self
                .pending_pane_focus_intent
                .as_ref()
                .is_some_and(|intent| intent.tab_id == tab_id && intent.pane_id == *pane_id)
        {
            self.pending_pane_focus_intent = None;
        }
        #[cfg(feature = "acceptance-metrics")]
        if self
            .workspace_restore_generations
            .get(pane_id)
            .is_some_and(|generation| {
                self.pending_fresh_terminal_probes.get(pane_id) == Some(generation)
            })
        {
            self.pending_fresh_terminal_probes.remove(pane_id);
        }
        if let Some(cancellation) = self.workspace_restore_cancellations.remove(pane_id) {
            cancellation.cancel();
        }
        self.workspace_restore_generations
            .entry(pane_id.clone())
            .and_modify(|generation| *generation = generation.wrapping_add(1).max(1))
            .or_insert(1);
    }

    /// 窗口身份供桌面关闭路由读取，避免从持久化服务是否存在推测窗口角色。
    ///
    /// @author kongweiguang
    pub fn window_role(&self) -> WindowRole {
        self.window_role
    }

    /// 新窗口沿用主窗口当前主题策略，避免初始化时把全局主题暂时改成默认值。
    ///
    /// @author kongweiguang
    pub fn window_theme_mode(&self) -> ThemeMode {
        self.theme_mode
    }

    /// 供新建副窗口在首帧前继承主窗口已生效的设置快照与最新布局基线，避免首帧闪烁与多余重算。
    ///
    /// @author kongweiguang
    pub fn window_settings_snapshot(&self) -> Option<SettingsSnapshot> {
        let mut snapshot = self.settings_snapshot.clone()?;
        snapshot.workbench_layout = self.current_workbench_layout_intent();
        Some(snapshot)
    }

    /// 注入同一窗口协调器；状态只由 GPUI 线程访问，不引入第二个运行时。
    ///
    /// @author kongweiguang
    pub fn set_window_coordinator(
        &mut self,
        coordinator: std::rc::Rc<std::cell::RefCell<WindowCoordinator>>,
    ) {
        self.window_coordinator = Some(coordinator);
    }

    /// 供多窗口桌面协调调用：接收其它窗口提交的设置变更，刷新本窗口快照与 revision，不覆盖本窗口脏草稿。
    ///
    /// @author kongweiguang
    pub fn sync_external_preferences(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested {
            return;
        }
        self.preferences_panel
            .update(cx, |panel, cx| panel.sync_from_peer_window(cx));
    }

    /// 供多窗口桌面协调调用：接收其它窗口提交的主机/分组变更，刷新主机导航与未编辑中的连接面板。
    ///
    /// @author kongweiguang
    pub fn sync_external_host_directory(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested {
            return;
        }
        if let Some(navigation) = self.host_navigation.clone() {
            navigation.update(cx, |navigation, cx| navigation.reload(cx));
        }
        if let Some(panel) = self.connections_panel.clone() {
            panel.update(cx, |panel, cx| panel.sync_from_peer_window(cx));
        }
    }

    /// 只把真实 Canvas 网格放入 pane FIFO；运行态尺寸要等 PTY ACK 才能提交。
    /// 同一失败尺寸等待用户调整布局或重新绑定后再尝试，避免失败通知引起无界重绘重试。
    ///
    /// @author kongweiguang
    pub(crate) fn resize_workspace_pane_from_canvas(
        &mut self,
        pane_id: PaneId,
        size: TerminalSize,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self.workspace_runtime.session_for_pane(&pane_id).cloned() else {
            return;
        };
        if !session_command_pump::allow_canvas_resize_after_failure(
            &mut self.failed_session_resizes,
            &session_id,
            size,
        ) {
            return;
        }
        let needs_resize = self
            .workspace_runtime
            .resize_needs_enqueue(&pane_id, size)
            .unwrap_or(false);
        if !needs_resize {
            return;
        }
        self.enqueue_session_command(SessionCommand::Resize { session_id, size }, cx);
    }

    /// Agent 的 Canvas 也以 PTY ACK 为准；失败尺寸不由重绘自动重发，换尺寸或换代才解除。
    ///
    /// @author kongweiguang
    pub(crate) fn resize_agent_terminal_from_canvas(
        &mut self,
        session_id: SessionId,
        size: TerminalSize,
        cx: &mut Context<Self>,
    ) {
        if self.agent_terminal_lifecycle != Some(SessionLifecycle::Running)
            || self.agent_terminal_session_id.as_ref() != Some(&session_id)
        {
            return;
        }
        if !session_command_pump::allow_canvas_resize_after_failure(
            &mut self.failed_session_resizes,
            &session_id,
            size,
        ) || self.agent_terminal_size == Some(size)
            || self.pending_agent_resizes.get(&session_id) == Some(&size)
        {
            return;
        }
        self.enqueue_session_command(SessionCommand::Resize { session_id, size }, cx);
    }

    /// 偏好只需触发重绘；真正的行列数必须由每个可见 Canvas 的 bounds 计算。
    pub(super) fn resize_active_terminal(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
    }
}

impl EventEmitter<RootViewEvent> for RootView {}

impl Drop for RootView {
    /// 根视图销毁时取消所有仍由它持有的订阅令牌，避免后台等待绑定到已关闭窗口。
    fn drop(&mut self) {
        self.plugin_commands.cancel();
        self.agent_watch_cancellation.cancel();
        for cancellation in self.workspace_restore_cancellations.values() {
            cancellation.cancel();
        }
    }
}

impl Render for RootView {
    /// 实际派发宿主收尾后只绘制停止投影，避免普通子视图每帧重新提交任务；确认和保存准备阶段仍保留原交互。
    /// Workspace 与 Agent 搜索分别挂在自身 Canvas 上；仅真实画布焦点覆盖 Kit Tab 导航。
    /// Agent 面板按活动标签换挂已保活的实体，避免跨标签串用草稿和 CLI 选择。
    /// 其它右栏工具也按标签换挂；停用隐藏运维视图，保留其筛选与选择状态。
    /// 群发栏与终端共用左右缩进；发送结果只进弹层，候选与现有 pane 从稳定剩余高度测量 PTY。
    /// 容器只由固定右栏挂载；退出准备失败提示保留在工作台，不伪造服务已停止。
    /// 中央正文委派给内容宿主；全屏与独立窗口占位都保留原 RDP 实体。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.host_shutdown_requested {
            self.reconcile_agent_panel_for_tab(window, cx);
            self.reconcile_tab_tool_contents(window, cx);
            self.sync_pending_root_confirmation(window, cx);
        }
        // 单次收敛 RDP 独占全屏状态：关机路径立即退出，常规路径同时覆盖确认弹层刚打开的情形。
        self.reconcile_rdp_fullscreen(window, cx);
        if let Some(stopping) = self.render_host_shutdown(window, cx) {
            return stopping;
        }
        self.restore_workspace_files(window, cx);
        self.ensure_workspace_render_entities(window, cx);
        let theme = ThemeTokens::current(window, cx);
        preferences::sync_window_background_appearance_deferred(window, theme.materials, cx);
        let active_workspace_tab = self.workspace_controller.as_ref().and_then(|controller| {
            let snapshot = controller.snapshot();
            let active_tab_id = snapshot.active_tab_id.as_ref()?;
            snapshot
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == active_tab_id)
                .cloned()
        });
        if self.center_panel == CenterPanel::Terminal
            && active_workspace_tab.is_none()
            && !window.has_active_prompt()
            && window.focused(cx).is_none()
        {
            // 空工作区才借用 Root 的 Workspace focus handle；已有输入、菜单或终端焦点一律保留。
            window.focus(&self.focus_handle, cx);
        }

        let center_content = self.render_detached_rdp_placeholder(cx).unwrap_or_else(|| {
            self.render_center_content(active_workspace_tab.as_ref(), window, cx)
        });
        let center_key_context = if self.center_panel == CenterPanel::Terminal {
            crate::keybindings::KeybindingContext::Terminal.as_gpui_identifier()
        } else {
            crate::keybindings::KeybindingContext::TextInput.as_gpui_identifier()
        };
        let center_content = div()
            .id("workbench-center-key-context")
            .size_full()
            .key_context(center_key_context)
            .child(center_content)
            .into_any_element();

        let agent_terminal_content = self.render_agent_terminal_pane(theme, window, cx);
        let tool_panels = self.workbench_tool_panels(window, cx);
        let top_banners = self.render_workbench_top_banners(theme, window, cx);
        let workbench = if self.rdp_fullscreen_visible() {
            center_content
        } else {
            workbench::render_workbench(
                self,
                center_content,
                agent_terminal_content,
                tool_panels,
                top_banners,
                window,
                cx,
            )
            .into_any_element()
        };
        let workbench = div()
            .id("workbench-app-key-context")
            .size_full()
            .key_context(crate::keybindings::KeybindingContext::App.as_gpui_identifier())
            .on_action(cx.listener(
                |root,
                 action: &crate::features::rdp::fullscreen::ToggleRdpFullscreen,
                 window,
                 cx| {
                    root.toggle_rdp_fullscreen(action, window, cx);
                },
            ))
            .on_action(cx.listener(
                |root,
                 action: &crate::features::rdp::view::detached_window::ToggleRdpDetached,
                 window,
                 cx| {
                    root.toggle_rdp_detached(action, window, cx);
                },
            ))
            .on_action(cx.listener(
                |root, action: &plugin_commands::PluginCommandAction, _, cx| {
                    root.run_external_plugin_command(action.id.clone(), cx);
                },
            ))
            .on_action(cx.listener(
                |root, action: &crate::plugins::actions::OpenContentPage, window, cx| {
                    if let Err(error) = root.open_plugin_page(&action.content_id, window, cx) {
                        root.status = Some(error.public_message().to_owned().into());
                        cx.notify();
                    }
                },
            ))
            .on_action(cx.listener(
                |root, action: &crate::plugins::actions::OpenContentTab, window, cx| {
                    if let Err(error) = root.open_plugin_tab(action, window, cx) {
                        root.status = Some(error.public_message().to_owned().into());
                        cx.notify();
                    }
                },
            ))
            .on_action(cx.listener(
                |root, action: &crate::plugins::content::ContentStateChanged, _, cx| {
                    root.plugin_content_state_changed(action, cx);
                },
            ))
            .child(
                div()
                    .id("workbench-workspace-key-context")
                    .size_full()
                    .key_context(self.workspace_key_context(window, cx))
                    .track_focus(&self.focus_handle)
                    .on_key_down(cx.listener(|root, event, window, cx| {
                        root.handle_workbench_key_down(event, window, cx);
                    }))
                    .on_key_up(cx.listener(|root, event: &KeyUpEvent, _, cx| {
                        // 只读历史没有 pane 输入实体，释放由工作台收尾；活动终端已在子级处理。
                        if root
                            .keybinding_runtime
                            .release_terminal_shortcut_key(&event.keystroke)
                        {
                            cx.stop_propagation();
                        }
                    }))
                    .child(workbench),
            );

        let mut workbench_shell = div()
            .id("workbench-with-orphan-cleanup")
            .size_full()
            .flex()
            .flex_col()
            .relative();
        workbench_shell = workbench_shell.child(
            div()
                .id("workbench-interactive-content")
                .flex_1()
                .min_h(px(0.))
                .child(workbench),
        );
        if !self.rdp_fullscreen_visible()
            && let Some(recovery) = self.render_workspace_persistence_recovery(window, cx)
        {
            workbench_shell = workbench_shell.child(recovery);
        }
        if !self.connections_modal_is_active()
            && let Some(quick_open) = self.quick_open_view.clone()
        {
            workbench_shell = workbench_shell.child(quick_open);
        }
        let background = crate::terminal_background::render_layers(
            preferences::background_settings(self),
            theme,
        );
        let background_status =
            if self.connections_modal_is_active() || self.rdp_fullscreen_visible() {
                None
            } else {
                background.status
            };
        div()
            .id("workbench-background-composition")
            .size_full()
            .relative()
            .overflow_hidden()
            // 捕获阶段先于 Editor/File 子控件；仅组件确认其仍拥有 Tab/Group drag 时截断 Escape。
            .capture_key_down(
                cx.listener(|root, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if !event.is_held
                        && event.keystroke.key.eq_ignore_ascii_case("escape")
                        && root.cancel_workbench_drag(window, cx)
                    {
                        root.keybinding_runtime.clear_pending();
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                div()
                    .id("workbench-background-layer")
                    .absolute()
                    .inset_0()
                    .size_full()
                    .child(background.underlay),
            )
            .child(
                div()
                    .id("workbench-interactive-layer")
                    .absolute()
                    .inset_0()
                    .size_full()
                    .child(workbench_shell),
            )
            .when_some(background_status, |root, status| {
                root.child(
                    div()
                        .id("workbench-background-status")
                        .absolute()
                        .inset_0()
                        .size_full()
                        .child(status),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "../tests/unit/workspace_persistence_recovery_extra.rs"]
mod workspace_persistence_recovery_extra_tests;

#[cfg(test)]
#[path = "../tests/unit/root_commands_session_binding.rs"]
mod commands_session_binding_tests;

#[cfg(test)]
#[path = "../tests/unit/terminal_pane_view_isolation.rs"]
mod pane_view_isolation_tests;
