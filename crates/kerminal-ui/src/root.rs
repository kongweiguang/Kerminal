//! The root view of the native workspace and the boundary between applications.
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

/// GPUI is a native terminal workspace. Each tab retains its own session ID and non-modifiable render snapshots.
pub struct RootView {
    /// Asynchronous session ACK requires returning to the window where the Root is located, in order to display the follow-up UI with the window context.
    window_handle: AnyWindowHandle,
    /// The role determines the persistence and closing scope of the session; all windows still reuse the same set of application services.
    window_role: WindowRole,
    /// The set of windows injected by the host is only used for coordination during shutdown and does not hold any state during application operation.
    window_coordinator: Option<std::rc::Rc<std::cell::RefCell<WindowCoordinator>>>,
    /// During the reservation and actual transfer process, the source identity and unique payload should be retained. Reentrancy of the same window transactions is prohibited.
    window_transfer_preparing: Option<TabId>,
    pending_window_transfer: Option<DetachedTabTransfer>,
    /// When this window is closed independently, the selection process and the overall exit mechanism remain active. The shared runtime does not close.
    secondary_close: Option<window_coordination::SecondaryCloseState>,
    /// The full-screen mode is associated with the lifecycle of the original RDP tab and that window.
    rdp_fullscreen: Option<rdp_fullscreen::RdpFullscreenState>,
    rdp_fullscreen_generation: u64,
    /// Each independent window still retains its original content instance. The label identity serves as the unique identifier for that window.
    rdp_detached: std::collections::HashMap<TabId, rdp_detach::DetachedRdpState>,
    /// Record the generation of independent RDP windows that are opened asynchronously, along with their contents. This helps prevent accidental clearing of receipts due to continuous triggering or expiration of notifications.
    rdp_detaching:
        std::collections::HashMap<TabId, crate::plugins::content::ContentInstanceIdentity>,
    services: AppServices,
    /// Close-to-tray is enabled only after the desktop confirms a real tray owner.
    tray_owner_installed: bool,
    is_creating_session: bool,
    pending_terminal_creation_owner: Option<PendingTerminalCreationOwner>,
    status: Option<SharedString>,
    /// Short notifications are categorized based on the messages that have been observed. Auto-closing of overdue notifications does not affect subsequent notifications.
    status_toast_revision: u64,
    status_toast_observed: Option<String>,
    configuration_recovery: ConfigurationRecoveryState,
    /// Only the typed snapshots that have been loaded or saved through PreferencesService are cached for drawing and interactive sharing purposes.
    settings_snapshot: Option<SettingsSnapshot>,
    window_appearance: WindowAppearance,
    /// Each SessionId has an independent FIFO. Slow SSH writes do not block the keyboard and control operations of other sessions.
    session_commands: session_queue::SessionCommandQueues,
    /// The high-precision rollage values are stored using immutable pane binding. They will be cleared when the window is closed or replaced.
    terminal_wheels: terminal_wheel::TerminalWheelState,
    /// Quick selection only includes the currently visible snapshots and those with a brief prefix.
    quick_select: Option<quick_select::QuickSelectState>,
    /// The Vi copy mode is revoked when the input owner experiences blur, disconnection, or replacement.
    copy_mode: Option<copy_mode::KeyboardCopyMode>,
    /// The serial port control retains the exact binding and original device handle. It will be released immediately after the connection is terminated.
    serial_toolbars: HashMap<SessionId, serial_toolbar::BoundSerialToolbar>,
    /// The tool bar is detached from the device. For devices that have already been activated, a confirmation message still needs to be processed once.
    serial_requests: serial_toolbar::SerialRequests,
    /// When keywords trigger, only the bounded session state is retained, and the terminal text is not saved.
    keyword_triggers: keyword_triggers::KeywordTriggerRuntime,
    /// The SSH drag-and-drop interface only retains the fixed session and path that the user has just selected.
    pending_ssh_drop: Option<ssh_file_drop::PendingSshDrop>,
    /// Fingerprint verification and writing receipts share the same generation. The old dialog boxes cannot continue to new targets.
    host_key_generation: u64,
    /// The snapshot watcher in the Ready pane shares the cancel boundary with the pane; any subsequent updates will stop immediately when the cancel button is clicked.
    session_watch_cancellations: HashMap<SessionId, CancellationToken>,
    zmodem_ui: zmodem::ZmodemUiState,
    /// Only those input handlers that completely match the actual owner and generation numbers are used again.
    pane_input_handlers: HashMap<SessionId, PaneInputRegistration>,
    /// The read-only binding remains intact after the shell exits. Entering a handler for cancellation should not cause any historical operations to be lost.
    terminal_view_bindings: HashMap<SessionId, UiSessionBinding>,
    pane_input_binding_requests: HashMap<SessionId, terminal_open::PaneInputBindingRequest>,
    pane_input_binding_failures: HashSet<SessionId>,
    pane_input_binding_request_generation: u64,
    /// After the input binding is completed asynchronously, the focus can only be restored if both the original pane intention and focus conditions are still met.
    pending_pane_focus_intent: Option<PendingPaneFocusIntent>,
    pane_focus_intent_generation: u64,
    /// The Rail function explicitly centers the content, retaining the source only once. It reuses the user’s navigation generation, and does not create another focus state for the configured refocusing process.
    pending_tool_rail_placement_focus: Option<tool_panels::ToolRailPlacementFocusIntent>,
    /// Reuse the compact layout and active tools used in the previous frame when pressing buttons; it only draws the facts, without involving any budgeting or saving user settings.
    tool_rail_rendered_compact: (bool, Option<ToolRailToolId>),
    #[cfg(feature = "right-rail-acceptance")]
    right_rail_acceptance_active_override: bool,
    /// The complete UI binding is retained during the reconnection process. After reconnection, any old inputs must be rejected by the SessionService CAS.
    broadcast_session_ids: Option<Vec<UiSessionBinding>>,
    broadcast_generation: u64,
    pending_broadcast_generation: Option<u64>,
    /// The bulk draft, targets, and visibility are kept alive using Tab. They do not share the selection with the Agent or background sessions.
    workspace_broadcast: workspace_broadcast::WorkspaceBroadcastRuntime,
    pending_key_commits: VecDeque<PendingKeyCommit>,
    key_commit_generation: u64,
    /// Only the keymap generated by current settings will be retained. Any incomplete chord prefixes will be cleared during configuration replacement.
    keybinding_runtime: keybindings::RootKeybindingRuntime,
    /// The command and tag notifications are held by the window, and the cancel resource is not changed. The navigation does not alter the captured target.
    plugin_commands: plugin_commands::PluginCommandState,
    /// The "chord" prefix is used to bind to a specific GPUI focus handle, preventing connections between controls within the same scope.
    keybinding_focus: keybinding_focus::KeybindingFocusTracker<FocusHandle>,
    /// The suggested candidates are only stored in the bridging controller. The cached context is used solely for binding purposes and verifying the CAS version.
    terminal_command_suggestions: command_suggestions::TerminalCommandSuggestionBridge,
    /// Wait for the session FIFO to become idle before initiating a read-only Shell detection, to avoid detecting user inputs that have not yet been completed.
    pending_suggestion_snapshot: Option<(command_suggestions::TerminalSuggestionSnapshotJob, bool)>,
    terminal_command_contexts: HashMap<SessionId, CachedTerminalCommandContext>,
    /// The command text is only advanced by the ACK from the FIFO that has the same binding. It does not derive the rendered content from the terminal.
    command_line_projection: command_line_projection::CommandLineProjection,
    suggestion_menu: Option<Entity<command_suggestions::TerminalCommandSuggestionMenu>>,
    suggestion_menu_binding: Option<UiSessionBinding>,
    _suggestion_menu_subscription: Option<gpui_kit::Subscription>,
    focus_handle: FocusHandle,
    /// The independent focus boundary of the narrow window workbench drawer; the previous focus is saved in the “Root” directory, allowing for precise restoration after closing the drawer.
    compact_drawer_focus_handle: FocusHandle,
    compact_drawer_return_focus: Option<FocusHandle>,
    compact_host_drawer_open: bool,
    compact_tool_drawer_open: bool,
    /// In the short window, the focus terminal tool is in a temporary drawer state. The user's
    /// manual folding preferences are not modified. The current window singleton setting is used to
    /// maintain a temporary label identity; this is symmetric to the shared SFTP workbench label.
    /// It does not persist to the workspace snapshot.
    preferences_tab_id: TabId,
    preferences_tab_open: bool,
    preferences_tab_generation: u64,
    /// Batchly disable the persistent batches that have been recorded with the specified tags. Only after all the persistent tags are disabled can the gate control be triggered to be turned off.
    preferences_close_after_batch: Option<Vec<TabId>>,
    /// Whether the user is currently using the shared SFTP workspace before opening or navigating to the settings tab. When the settings are closed, it is recommended to revert back to the original workspace instead of accidentally returning to the terminal.
    preferences_return_to_sftp_workbench: bool,
    /// The host editor uses a separate modal focus boundary; disabling this option only restores the focus, without switching the workspace or re-establishing the session.
    connections_modal_focus_handle: FocusHandle,
    connections_modal_open: bool,
    /// When navigating from the host-side editing interface to the settings section (such as Profile Management), the interface will temporarily pause. The form draft remains intact until the user returns to the settings section or closes the interface.
    connections_modal_suspended_for_preferences: bool,
    /// External authentication notifications and host editing share the same root mask and focus boundary. They are not displayed in the left sidebar subtree.
    connection_prompt_modal_open: bool,
    connections_modal_return_focus: Option<FocusHandle>,
    connections_modal_generation: u64,
    /// The central workspace at the beginning of the group renaming process; it becomes invalid immediately after leaving the connection page or explicit navigation, to prevent late save receipt from hijacking the navigation.
    group_rename_return_surface: Option<CenterPanel>,
    /// The confirmation for operations/files is only valid for the current feature owner. The form template and its submission remain owned by that entity.
    root_confirmation_owner: Option<RootConfirmationOwner>,
    root_confirmation_operations_view: Option<Entity<crate::features::operations::OperationsView>>,
    root_confirmation_file_pane: Option<Entity<crate::features::files::FilesPane>>,
    root_confirmation_editor: Option<Entity<FileEditorWorkspace>>,
    root_confirmation_return_focus: Option<FocusHandle>,
    root_confirmation_generation: u64,
    /// The popover of the clip editor only saves the focus lifecycle; the draft and saved states are still held by the unique CommandsView.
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
    /// The asynchronous snapshot of command blocks is isolated from the text reading process, based on the tool entity and pane generation.
    command_block_runtime: command_blocks::CommandBlockRuntime,
    center_panel: CenterPanel,
    theme_mode: ThemeMode,
    terminal_metrics: TerminalMetrics,
    terminal_scrollback: usize,
    files_pane: Option<Entity<crate::features::files::FilesPane>>,
    sftp_panel: Option<Entity<crate::features::files::FilesPane>>,
    /// The right rail provides a file view mode (list or tree) that reflects users' preferences, thereby avoiding the situation where creating a new SFTP panel always reverts to the list view.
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
    /// The proxy panel only reads the information associated with the actual UI SSH panel. It does not attempt to determine the target from the operation page or any other tabs.
    proxy_panel: Option<Entity<crate::features::operations::proxy_panel::ProxyApplicationPanel>>,
    _proxy_panel_event_subscription: Option<gpui_kit::Subscription>,
    proxy_runtime: proxy_runtime::ProxyRuntime,
    /// For the first-time use of SSH automatic proxy, it is recommended to keep the original binding. Explicit retries will only be applied to those cases where the application issues a one-time permission.
    initial_proxy_notice: Option<proxy_runtime::InitialProxyNotice>,
    /// Each disposable exec pane is associated with a specific container target. The target is only refreshed after the process reaches a final state or is confirmed to have been closed.
    container_exec_refresh_targets: HashMap<PaneId, ContainerExecRefreshTarget>,
    agents_panel: Option<Entity<crate::features::agents::AgentsPanel>>,
    /// Tags only reflect the current state of the panel; PTY and Agent targets do not regenerate or rebind upon changes in the configuration.
    agent_panel_tab_id: Option<TabId>,
    retained_agent_panels: HashMap<Option<TabId>, tab_agent_panels::RetainedAgentPanel>,
    /// Only notify the Agent Panel when there are changes to the candidate semantics, afin to avoid unnecessary redrawing of the candidate panel due to updates in the terminal display.
    agent_target_candidate: CachedAgentTargetCandidate,
    /// The Agent panel is located on the right rail. Folding only hides the view, without terminating the session or entities.
    right_dock_collapsed: bool,
    agent_terminal_tools: Option<Entity<crate::features::terminal_tools::TerminalToolsView>>,
    _agent_terminal_tools_event_subscription: Option<gpui_kit::Subscription>,
    /// Search for canvas hosts outside of the tool entities; any changes in local visibility must be synchronized with the refresh of the Root’s mount projections.
    _agent_terminal_tools_observer_subscription: Option<gpui_kit::Subscription>,
    /// The tools in the right rail are folded independently, to avoid interfering with the visibility of the central terminal tools.
    updates_panel: Entity<crate::features::updates::UpdatesPanel>,
    _updates_observer_subscription: gpui_kit::Subscription,
    /// Quick Open overlay is always mounted; its view owns modal focus and renders zero-size while closed.
    quick_open_view: Option<Entity<crate::features::quick_open::QuickOpenView>>,
    /// Quick Open cannot be safely read during the sub-entity event callbacks. The Root uses mirror states to block any late-generated inputs from reaching the destination.
    quick_open_modal_open: bool,
    /// The control initiated by a non-terminal is independent of the command target; the terminal focus is still restored through the session incarnation gate.
    quick_open_return_focus: Option<FocusHandle>,
    _quick_open_event_subscription: Option<gpui_kit::Subscription>,
    /// MCP panel only observes and controls the desktop composition root's shared runtime owner.
    mcp_runtime_panel: Option<Entity<crate::features::mcp_runtime::McpRuntimePanel>>,
    selected_agent_session_id: Option<kerminal_domain::identity::AgentSessionId>,
    agent_terminal_session_id: Option<SessionId>,
    agent_terminal_snapshot: Option<RenderSnapshot>,
    agent_terminal_size: Option<TerminalSize>,
    /// The actual lifecycle is retrieved from the SessionService projection. “None” indicates that the new binding is still being confirmed.
    agent_terminal_lifecycle: Option<SessionLifecycle>,
    /// After clicking on the Agent PTY, the focus identity is retained, and the current Pane in the central workspace is not borrowed.
    focused_agent_terminal: bool,
    agent_terminal_visible: bool,
    /// It’s an explicit, one-time focus intention. The asynchronous first frame must still match the user’s original focus and target before it can be consumed.
    pending_agent_focus_intent: Option<agent_terminal::PendingAgentFocusIntent>,
    /// The bottom tools are only hidden for the Entity; sessions, event subscriptions, and
    /// background tasks continue to be maintained by the Root. The dimensions of agents that have
    /// been added to the queue but not yet confirmed are recorded to avoid re-enqueueing RPCs of
    /// the same size during layout repainting.
    pending_agent_resizes: HashMap<SessionId, TerminalSize>,
    /// The same failure size will not be retried automatically upon redrawing. Any changes in size or changes in the assigned handler will cause this setting to be reset. It will be cleared when the application is closed, along with the associated handler.
    failed_session_resizes: HashMap<SessionId, TerminalSize>,
    agent_watch_generation: u64,
    agent_watch_cancellation: CancellationToken,
    agent_needs_snapshot: bool,
    selected_host_id: Option<HostId>,
    /// For extended host options, it is not necessary to select those that only support built-in SSH. Tool contributions can still be used to maintain their stable status.
    selected_plugin_host_id: Option<HostId>,
    _files_pane_subscriptions: Option<workspace_files::FilesPaneSubscriptions>,
    _sftp_panel_subscriptions: Option<workspace_files::FilesPaneSubscriptions>,
    _editor_event_subscription: Option<gpui_kit::Subscription>,
    _preferences_event_subscription: gpui_kit::Subscription,
    _connections_event_subscription: Option<gpui_kit::Subscription>,
    _connections_editor_observer: Option<gpui_kit::Subscription>,
    host_navigation: Option<Entity<HostNavigation>>,
    _host_navigation_event_subscription: Option<gpui_kit::Subscription>,
    /// The unique Root verifies the identity and receives resource acknowledgments. The selector itself does not initiate sessions.
    split_target_picker: Entity<split_target_picker::SplitTargetPicker>,
    /// Each time it is opened, a separate request identity is used. The closing and selection of old popovers should not affect new requests from the same source.
    split_target_picker_generation: u64,
    /// Multiple split pane options can be initiated in serial mode based on ACK; only one candidate resource slot of the controller is occupied at a time.
    split_open_batch: Option<split_target_picker::PendingSplitBatch>,
    /// The summary of the data written after the batch split pane termination; failures are automatically discarded, allowing for precise cleanup to avoid residual states.
    split_batch_abort_status: Option<SharedString>,
    _split_target_picker_event_subscription: gpui_kit::Subscription,
    _agent_event_subscription: Option<gpui_kit::Subscription>,
    _updates_event_subscription: gpui_kit::Subscription,
    workspace_session_state: Option<kerminal_application::workspace::WorkspaceSessionLoad>,
    workspace_session_error: Option<SharedString>,
    /// Failed to save or verify the data as read-only. It’s important to prevent this situation from occurring, so that we can still restore the data if necessary.
    workspace_persistence_error: Option<SharedString>,
    /// The user can explicitly hide the currently saved recovery layer. If there is a new save failure or exit occurs, this layer will automatically reappear.
    workspace_persistence_notice_dismissed: bool,
    /// Only one read-only check is allowed; the receipt must still match the persistent state at the time of initiation.
    workspace_persistence_readback_in_flight: bool,
    /// The verified v3 typed reducer and the running state pane jointly determine recovery, layout, and persistence.
    workspace_controller: Option<WorkspaceController>,
    workspace_runtime: WorkspaceRuntime,
    /// For non-terminal workspace tabs, the file panel and restoration state are maintained based on the specified TabId.
    workspace_files: workspace_files::WorkspaceFileRuntime,
    /// Merge the editor’s projection during the period when resources are occupied or when the gate is released. Then, coordinate the main navigation after the gate is re-enabled.
    editor_navigation_sync_pending: bool,
    /// The file entry includes clear information about the source of the files. The activity transfer tags will not interfere with the functionality of the shared SFTP interface.
    files_workspace_selection: workspace_files::FilesWorkspaceSelection,
    /// The shared SFTP workbench maintains identity within the usage window, without accessing workspace documents or independently transferring resource lifecycle.
    sftp_workbench_tab_id: TabId,
    sftp_workbench_tab_open: bool,
    /// The workbench will only be closed after all batch operations have received successful responses. Any failed batches will be retained for reattempts by the original target.
    sftp_workbench_close_after_batch: Option<Vec<TabId>>,
    /// The intention of creating a new form is handled by the central navigation or picker. The focus change in the connection confirmation modal retains this SFTP intention.
    surface_navigation_generation: u64,
    /// The host and panel credentials are retained only after an explicit request is made in the sidebar. Any changes in navigation or replacements of requests will immediately render these credentials ineffective.
    pending_sidebar_container: Option<sidebar_containers::SidebarContainerRequest>,
    pending_sftp_navigation: Option<connections::SftpNavigationRequest>,
    pending_plugin_host_open: Option<plugin_hosts::PendingPluginHostOpen>,
    /// Shared access involves sharing the latest intentions and identities with independent transmissions. Old pre-checks cannot override the status of subsequent requests.
    latest_sftp_request_id: Option<String>,
    pending_sftp_transfer_navigation: Option<connections::SftpNavigationRequest>,
    /// The special creation process for the Workbench selector can be carried out after the selection is made; however, this one-time action will not be restored upon window reconstruction.
    pending_sftp_host_creation: Option<connections::PendingSftpHostCreation>,
    /// Both sides select their respective frozen sources; the individual connection confirmation channels on the reuse connection panel are processed in sequence.
    pending_file_sftp_selections: VecDeque<connections::FileSftpSelectionRequest>,
    active_file_sftp_selection: Option<connections::FileSftpSelectionRequest>,
    /// The visible retry entry for orphan sessions only reflects the actual resource owners retained in the WorkspaceRuntime.
    workspace_orphan_cleanup_panel:
        Option<Entity<workspace_orphan_cleanup::WorkspaceOrphanCleanupPanel>>,
    _workspace_orphan_cleanup_subscription: Option<gpui_kit::Subscription>,
    /// Workplace tags and recursive split pane entities are held based on stable TabIds. Saving or switching only updates their projections.
    workspace_tabs_view: Entity<WorkspaceTabs>,
    _workspace_tabs_subscription: gpui_kit::Subscription,
    _workspace_tabs_create_subscription: gpui_kit::Subscription,
    /// The name editing does not trigger any business events. We should observe any changes in the tag entities, and ensure that the dashboard automatically adjusts the title bar width according to the edited state.
    _workspace_tabs_observer_subscription: gpui_kit::Subscription,
    /// The visual progress is independent of the terminal and panel layout. Short frames will not change the persisted size intentions.
    workbench_motion: Entity<workbench_motion::WorkbenchMotion>,
    /// The Size Entity is only responsible for window layout; the persistence of settings is still handled by the sole settings CAS owner in Preferences.
    workbench_sidebar_resizable_state: Entity<ResizableState>,
    /// The width of the side panel is taken into consideration when determining the position of the title bar. Only after confirming the resizing once in the Kit phase will the Root be notified to recalculate the pixel widths.
    _workbench_sidebar_resize_subscription: gpui_kit::Subscription,
    /// The width of the panel before the side bar is folded; it will be restored after the new layout is measured when it is unfolded, to avoid recalculating the proportions of the outer groups.
    workbench_sidebar_restore_width: Option<gpui_kit::Pixels>,
    /// The width of the right Dock before the sidebar switch; the target value is retained when the Dock is unmounted temporarily.
    workbench_dock_restore_width: Option<gpui_kit::Pixels>,
    workbench_sidebar_restore_pending: bool,
    workbench_dock_restore_pending: bool,
    workbench_layout_restore_generation: u64,
    /// Only the latest user intentions and relevant data are associated with the results. No changes are made to the settings or any state machines involved.
    workbench_layout_intent: Option<workbench::PendingWorkbenchLayout>,
    /// Failed to retain the old request independently; messages in normal status and watchers cannot hide unresolved layout writes.
    workbench_layout_save_error: Option<SharedString>,
    /// The logical height remains unchanged when mounted. The effective height of the narrow window is not replaced with the target height. It needs to be re-mounted when hidden.
    workbench_top_restore_height: Option<gpui_kit::Pixels>,
    workbench_top_restore_pending: bool,
    /// The logical height for restoring at the bottom is retained. The effective height of the narrow window is not replaced with the target value. It will be re-mounted when hidden.
    workbench_bottom_restore_height: Option<gpui_kit::Pixels>,
    workbench_bottom_restore_pending: bool,
    /// Folding only hides the list of hosts. When expanded, the same ResizableState is used to restore the user-friendly layout.
    host_sidebar_collapsed: bool,
    /// Once the secondary window experiences a folding of its sidebar or a gesture related to panel size, it will maintain its own layout independently, and will not be overwritten by the initial delay or the main window's broadcast.
    secondary_workbench_layout_customized: bool,
    /// When the right-side dock is folded, the group is not rendered temporarily, but its size and tool entity remain intact.
    workbench_dock_resizable_state: Entity<ResizableState>,
    /// The tools and terminals on the left side share a set of recoverable sizes. Preferences are only submitted during actual resizing operations.
    workbench_left_tool_resizable_state: Entity<ResizableState>,
    /// The height of the upper tool is retained by Root. When the window becomes shorter, it temporarily clamps down without replacing the user’s original dimensions.
    workbench_top_resizable_state: Entity<ResizableState>,
    /// The height of the tools at the bottom is retained by Root. When the window becomes shorter, these tools temporarily clamp down on the window without replacing the user’s original dimensions.
    workbench_bottom_resizable_state: Entity<ResizableState>,
    /// The tool status of each host is held by the same Root. Any changes in the docking mechanism do not replicate/rebuild the feature entity.
    tool_rail_state: workbench::ToolRailPanelState,
    /// Workbench `+` allows for the creation/import of controlled switches and active pop-up menu items. This feature supports both drag-and-drop operations and direct click-based interaction.
    create_host_menu_open: bool,
    suppress_next_create_host_click: bool,
    create_host_menu: Option<Entity<gpui_kit::component::menu::PopupMenu>>,
    /// During the drag-and-drop operation of the real-time toolbar, the source items, weak
    /// references to preview entities, and subscriptions are released. When the drag-and-drop
    /// operation ends normally or is canceled, these elements are immediately reclaimed along with
    /// the preview entities, preventing contamination of subsequent tags, hosts, or split pane
    /// drag-and-drop operations.
    active_toolbar_drag: Option<workbench::ActiveToolbarDrag>,
    context_panel: Option<Entity<crate::features::context::ContextPanel>>,
    _context_panel_event_subscription: Option<gpui_kit::Subscription>,
    logs_view: Option<Entity<crate::features::commands::LogsView>>,
    _logs_fill_subscription: Vec<gpui_kit::Subscription>,
    /// Record the pane where the output is being exported asynchronously, to prevent the creation of duplicate snapshot files due to rapid consecutive writes.
    export_in_flight: HashSet<PaneId>,
    /// The headless first draw regression only records the targets actually handed over to
    /// LogsView, and does not participate in scheduling or production processes. The resident
    /// fields are written in conjunction with `cfg!(test)` to prevent `src` from having
    /// test-specific attributes; this record is not read during production.
    #[cfg_attr(not(test), allow(dead_code))]
    projected_logs_target_for_test: Option<crate::features::commands::LogsTarget>,
    tool_rail_operations_views:
        BTreeMap<ToolRailToolId, Entity<crate::features::operations::OperationsView>>,
    _tool_rail_operations_subscriptions: BTreeMap<ToolRailToolId, gpui_kit::Subscription>,
    /// The session records during operation are attached to the regular terminal pane via the tmux panel; no persistent workspace snapshots are written.
    runtime_tmux_attachments: HashMap<PaneId, operations::RuntimeTmuxAttachment>,
    /// The Fixed Ports panel maintains its own independent proxy server, thereby avoiding any sharing of selection and operation details with the full operations page.
    tool_rail_proxy_panels: BTreeMap<
        ToolRailToolId,
        Entity<crate::features::operations::proxy_panel::ProxyApplicationPanel>,
    >,
    _tool_rail_proxy_panel_subscriptions: BTreeMap<ToolRailToolId, gpui_kit::Subscription>,
    /// The content on the right rail is switched based on the stable TabId, and the width of the drawer is still held by the shared state.
    tab_tool_contents_tab_id: Option<TabId>,
    retained_tab_tool_contents: HashMap<Option<TabId>, tab_tool_contents::RetainedTabToolContents>,
    /// The manual terminal reconnects by using the pane incarnation, attempting to hold onto the receipt for late arrivals at the gate.
    session_reconnect: session_reconnect::SessionReconnectController,
    workspace_renders: HashMap<TabId, Entity<workspace_render::WorkspaceRender>>,
    /// The content view is kept alive based on the Page/Tab identity. The failure to close still occurs due to the resources owned by the host.
    content_host: crate::plugins::content::ContentHost,
    /// The extended restart confirmation chain only retains one ongoing session snapshot. The page entity is now held by the settings dialog box.
    extensions_restart_pending: bool,
    plugin_tools: crate::plugins::tools::PluginTools,
    plugin_tab_close_deadlines: BTreeMap<TabId, std::time::Instant>,
    active_content_scope: Option<crate::plugins::content::ContentScope>,
    content_window_active: bool,
    /// For native acceptance purposes: It indicates the number of times the observer is activated or deactivated during the window’s operation. This data is not used for regular production processes.
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    acceptance_activation_events: usize,
    #[cfg_attr(not(any(test, feature = "right-rail-acceptance")), allow(dead_code))]
    acceptance_deactivation_events: usize,
    content_failures: BTreeMap<crate::plugins::content::ContentScope, SharedString>,
    // The page does not have a label controller for recovery receipts. It must be independently confirmed to be activated, displayed, and focused on before it can be mounted.
    ready_content_pages: HashSet<String>,
    workspace_render_subscriptions: HashMap<TabId, gpui_kit::Subscription>,
    /// Each real pane uses its own tool view, to avoid dragging/saving events that borrow the temporary state of the Tab.
    workspace_tools: HashMap<SessionId, Entity<crate::features::terminal_tools::TerminalToolsView>>,
    workspace_tool_subscriptions: HashMap<SessionId, gpui_kit::Subscription>,
    /// The link index is updated only when the visible pane snapshot is accepted. When the pane is closed, it is reclaimed along with the running state.
    terminal_link_discovery_caches: HashMap<PaneId, TerminalLinkDiscoveryCache>,
    /// Increasing the generation when retrying or closing the same PaneId prevents the old asynchronous notification from re-binding to the replaced resources.
    workspace_restore_generations: HashMap<PaneId, u64>,
    /// It only serves to temporarily store the Echo Probe identity for the newly created local pane during the current acceptance process. Normal restores will not generate any markers.
    #[cfg(feature = "acceptance-metrics")]
    pending_fresh_terminal_probes: HashMap<PaneId, u64>,
    workspace_restore_cancellations: HashMap<PaneId, CancellationToken>,
    /// Each pending resource operation associated with the Split/Close Reducer is identified as a “panel” entity.
    workspace_resource_operations: HashMap<PaneId, WorkspaceResourceOperationEntry>,
    /// Before confirming the popover, the terminal tab captures the focus once. Canceling or a successful Close event will consume the same request generation.
    pending_close_tab_confirmation_focus: Option<workspace_close::PendingCloseTabConfirmationFocus>,
    /// For those batch confirmations whose focus tickets are retained according to the freeze intent, they will be kept until the last resource is acknowledged. If the attempt fails, the process will be retried without re-capturing the resources involved.
    pending_close_batch_confirmation_focus:
        Option<workspace_close::PendingCloseBatchConfirmationFocus>,
    pending_close_batch_focus: Option<workspace_close::PendingCloseBatchFocus>,
    /// The workspace only retains one frozen request after the source verification is completed; generation prevents late queries from being re-issued to the original intent.
    transfer_close_guard_generation: u64,
    pending_transfer_close_guard: Option<workspace_close::PendingTransferCloseGuard>,
    /// When there is available storage, it is advisable to wait for the initial classification and sorting process to complete before proceeding. This prevents users from creating new workspaces that might overwrite already loaded data.
    workspace_load_pending: bool,
    /// An external activation can only execute once at a time, thereby avoiding the need for repeated temporary connections due to concurrent executions.
    pending_external_activations: Vec<ExternalActivation>,
    external_ssh_attempts: HashMap<PaneId, external_auth::ExternalSshAttempt>,
    pending_external_password_offers: VecDeque<(PaneId, u64)>,
    pending_external_password_retry: Option<external_auth::ExternalPasswordRetryTicket>,
    pending_quit_intent: Option<QuitIntent>,
    /// The prepared version is still usable; the original errors can be saved independently until the user cancels or the cleanup is actually performed.
    quit_preparation_failure: Option<SharedString>,
    quit_ready_emitted: bool,
    quit_ready_intent: Option<QuitIntent>,
    host_lifecycle: RootHostLifecycle,
    /// It is set only when canceling cleanup events for the desktop. The “Stopping” method is also used for workpaces that can still be canceled during the saving preparation phase.
    host_shutdown_requested: bool,
    /// When the projection stops for the first time, the previous input focus is reset. After that, the keyboard focus remains on the “Retry” button.
    host_shutdown_view_shown: bool,
    /// The reason for the host failure is independent of the status of regular tasks. The late receipt cannot erase the original diagnostic information required for safe exit.
    host_failure_message: Option<SharedString>,
    /// The executor only reflects the number of tasks being processed and the number of managed tasks. Clearing tasks cannot replace the host resource cleanup process.
    application_task_snapshot: kerminal_application::executor::ApplicationTaskSnapshot,
    failed_quit_intent: Option<QuitIntent>,
    update_install_guard: UpdateInstallGuard,
    pending_update_install: Option<UpdateInstallRequest>,
    /// The installation handle for the secondary window does not have the main window panel status. If it fails, you need to use the original handle directly for retrying.
    delegated_update_install: bool,
    terminal_color_scheme: TerminalColorScheme,
    cursor_blink_enabled: bool,
    cursor_blink_phase_visible: bool,
    /// Host signal monitoring and visual alerts have the same lifespan as windows; generation prevents older timers from being closed when newer feedback is available.
    host_signal_task: Option<gpui_kit::Task<()>>,
    visual_bells: HashMap<SessionId, u64>,
    visual_bell_generation: u64,
    /// Independent terminal pane entities that are kept alive per session, isolating the rendering radius of flashing, ringing, and single-pane snapshots.
    terminal_pane_views: HashMap<SessionId, Entity<crate::terminal_canvas::TerminalPaneView>>,
    /// The unique window-level clock is released along with the Root. It remains visible during blur conditions and does not trigger invalid repaints.
    cursor_blink_task: Option<gpui_kit::Task<()>>,
    /// Cancel the plugin UI receiving loop when the window is released, to prevent background requests from waiting for a closed window.
    plugin_ui_task: Option<gpui_kit::Task<()>>,
    pending_palette_update: Option<(TerminalPalette, usize, u64)>,
    palette_update_running: bool,
    /// Only the most recent settings are allowed to be published, while previous modifications fail and cannot override subsequent successful changes made by users.
    palette_update_generation: u64,
    _appearance_subscription: gpui_kit::Subscription,
    /// When a native window becomes inactive, the dragging and combining operations immediately stop. This does not depend on future mouse events or repaints, allowing the background gestures to terminate properly.
    _terminal_activation_subscription: gpui_kit::Subscription,
    /// When the window geometry changes, it is necessary to check the host of the shared segment entities before the next frame.
    _window_bounds_subscription: gpui_kit::Subscription,
}

impl RootView {
    /// Dirty records are stored on the original container’s execution target. Even after switching to another target, the data from the original container still does not get updated.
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

    /// Assign a unique generation for each cancel operation; coordinate with the caller to cancel the old tasks before replacing them. Successful retries will be handled by the caller.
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

    /// Only asynchronous acknowledgments with the same recovery token are accepted. This prevents the re-release of old PTYs after they have been closed or retried.
    pub(super) fn workspace_restore_is_current(&self, pane_id: &PaneId, generation: u64) -> bool {
        self.workspace_restore_generations.get(pane_id) == Some(&generation)
            && self
                .workspace_restore_cancellations
                .get(pane_id)
                .is_some_and(|token| !token.is_cancelled())
    }

    /// When the pane is canceled or abandoned, all unfinished tasks are invalidated, and their executor subtasks are released. Only the acceptance markers corresponding to the canceled generation are cleared.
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

    /// The window identity is used for reading the routing information when the desktop is closed, thereby avoiding any speculation regarding the window’s role based on persistent services.
    ///
    /// @author kongweiguang
    pub fn window_role(&self) -> WindowRole {
        self.window_role
    }

    /// The new window will follow the same theme settings as the main window, thereby avoiding the need to temporarily change the global theme to its default value during initialization.
    ///
    /// @author kongweiguang
    pub fn window_theme_mode(&self) -> ThemeMode {
        self.theme_mode
    }

    /// The snapshot of the settings that have been applied to the main window before the first frame is inherited by the new sub-window. This ensures that the latest layout baseline is used, thereby avoiding flickering at the first frame and unnecessary recalculations.
    ///
    /// @author kongweiguang
    pub fn window_settings_snapshot(&self) -> Option<SettingsSnapshot> {
        let mut snapshot = self.settings_snapshot.clone()?;
        snapshot.workbench_layout = self.current_workbench_layout_intent();
        Some(snapshot)
    }

    /// injected into the same window coordinator. The state is accessible only by the GPUI thread, without introducing any additional runtime components.
    ///
    /// @author kongweiguang
    pub fn set_window_coordinator(
        &mut self,
        coordinator: std::rc::Rc<std::cell::RefCell<WindowCoordinator>>,
    ) {
        self.window_coordinator = Some(coordinator);
    }

    /// For coordinated use by multiple windows: Receives setting changes submitted by other windows, refreshes the snapshot and revision of this window, without overwriting the dirty drafts in this window.
    ///
    /// @author kongweiguang
    pub fn sync_external_preferences(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested {
            return;
        }
        self.preferences_panel
            .update(cx, |panel, cx| panel.sync_from_peer_window(cx));
    }

    /// For coordinated use by multiple windows: It receives changes to hosts/group submitted by other windows, and updates the host navigation panel as well as the connection panel that hasn’t been edited yet.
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

    /// Only the actual Canvas grid is placed in the pane FIFO; the running state size can only be
    /// submitted after receiving a PTY ACK. If the same failed size persists, the system will ask
    /// the user to adjust the layout or rebind it before attempting again, to avoid endless redraws
    /// caused by failure notifications.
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

    /// The Canvas of the Agent also follows the rules set by PTY ACK. Failed operations are not automatically resent through repainting; only when the size or model is changed can the issue be resolved.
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

    /// It’s sufficient to simply trigger the repaint mechanism. The actual number of rows and columns should be determined based on the bounds of each visible Canvas object.
    pub(super) fn resize_active_terminal(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
    }
}

impl EventEmitter<RootViewEvent> for RootView {}

impl Drop for RootView {
    /// When the root view is destroyed, all subscription tokens still held by it are canceled, preventing the backend from waiting for windows that have been closed.
    fn drop(&mut self) {
        self.plugin_commands.cancel();
        self.agent_watch_cancellation.cancel();
        for cancellation in self.workspace_restore_cancellations.values() {
            cancellation.cancel();
        }
    }
}

impl Render for RootView {
    /// After the actual distribution, only the stop projection is drawn, to avoid re-submitting
    /// tasks for each frame in regular sub-views. The confirmation and saving preparation phase
    /// retains the original interaction. The workspace and agent search are both displayed on their
    /// respective canvases; only the focus of the real canvas covers the Kit Tab navigation. The
    /// agent panel swaps the displayed entities based on active labels, preventing the use of
    /// drafts and CLI across different labels. Other tools in the right rail also switch displays
    /// based on labels. The hidden operation view is disabled, but its filtering and selection
    /// features remain intact. The group message bar shares the left and right indentation with the
    /// terminal; the sending results are only displayed in a popover, while candidates and existing
    /// panes are measured from the remaining stable height. Containers are only mounted via the
    /// fixed right rail; any failure in exiting preparation prompts are retained in the workspace,
    /// without falsifying the service has stopped. The central text is delegated to the content
    /// host; both full-screen and independent window placeholders retain the original RDP entities.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.host_shutdown_requested {
            self.reconcile_agent_panel_for_tab(window, cx);
            self.reconcile_tab_tool_contents(window, cx);
            self.sync_pending_root_confirmation(window, cx);
        }
        // Single-convergence RDP mode with full-screen status: Shuts down immediately, while the normal mode covers the situation where the popover has just been opened.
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
            // Only empty workpaces can borrow the Workspace focus handle of Root; any existing input, menu, or terminal focuses will remain intact.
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
                        // The read-only history does not have a pane input entity. The cleanup tasks have been completed by the workbench. The active terminals have been processed at the sub-level.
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
            // The capture phase occurs before the Editor/File sub-control. It stops the Escape action only when the component confirms that it still has control over the Tab/Group drag operations.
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
