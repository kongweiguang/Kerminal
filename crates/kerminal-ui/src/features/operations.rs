//! The status boundaries of the operation and maintenance workbench and the contracts between different components.
//!
//! @author kongweiguang

mod actions;
mod compose_yaml;
mod confirmations;
mod container_delete;
mod container_mutation;
mod container_panel;
mod forms;
pub mod proxy_panel;
mod quickref;
mod render;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../tests/acceptance/features/operations/right_rail_acceptance.rs"]
mod right_rail_acceptance;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../tests/acceptance/features/operations/right_rail_acceptance_containers.rs"]
mod right_rail_acceptance_containers;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../tests/acceptance/features/operations/right_rail_acceptance_forwarding.rs"]
mod right_rail_acceptance_forwarding;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../tests/acceptance/features/operations/right_rail_acceptance_lifecycle.rs"]
mod right_rail_acceptance_lifecycle;
mod state;

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{Context, Entity, EventEmitter, Pixels, Point, ScrollHandle};
use kerminal_application::{
    ApplicationTaskExecutor,
    operations::{OperationsService, PortForwardDefinition, TmuxCapability},
    preferences::ThemeMode,
    sessions::UiSessionBinding,
};
use kerminal_domain::{
    files::FileEndpoint,
    identity::{HostId, PaneId},
    operations::{
        ComposeAction, ComposeProjectTarget, ContainerInspect, ContainerRuntime, ContainerStats,
        ContainerSummary, ContainerTarget, ForwardKind, ServerInfoSnapshot, ServerInfoTarget,
        TmuxPane, TmuxPaneCapture, TmuxSession, TmuxTarget, TmuxWindow,
    },
};
use tokio_util::sync::CancellationToken;

use crate::ui_motion::{TargetDataEntrance, motion_allowed};

use self::{
    forms::OperationsInputs,
    state::{
        DirtyOperationTargets, LatestRequestState, SectionPhase, SectionSelection, SectionState,
        ServerInfoHistory, ServerInfoPanel, TmuxMutationFeedback, TmuxMutationIdentity,
        defer_tmux_feedback, take_deferred_tmux_feedback,
    },
};

pub(crate) use compose_yaml::COMPOSE_YAML_PREVIEW_MAX_BYTES;
use container_panel::ContainerPanelActionTicket;
pub use container_panel::{
    ContainerPanelContext, ContainerPanelUnavailableReason, ContainerReadKind,
};
pub use state::ContainerMutationRequest;

/// The fixed items must be equivalent to the host list to confirm the target. Failures and those still being read should be returned separately to the sidebar request.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SidebarContainerReveal {
    Waiting,
    Opened,
    Unavailable,
}

/// The Root is the conclusion of the current pane context; Unavailable and Absent must be distinguished. The former prohibits the selection of hosts for fallback purposes.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ActiveOperationsPaneTarget {
    Absent,
    Unavailable,
    Local,
    Ssh(HostId),
}

/// The fallback option is only used when there is no active pane context. For existing panes, regardless of whether they are local, not ready, or not authorized, the fallback request will be rejected first.
///
/// @author kongweiguang
pub(crate) fn resolve_tool_rail_operation_target(
    pane_target: ActiveOperationsPaneTarget,
    selected_host_id: Option<HostId>,
) -> ToolRailOperationTarget {
    match pane_target {
        ActiveOperationsPaneTarget::Absent => selected_host_id
            .map_or(ToolRailOperationTarget::Unavailable, |host_id| {
                ToolRailOperationTarget::Ssh { host_id }
            }),
        ActiveOperationsPaneTarget::Unavailable => ToolRailOperationTarget::Unavailable,
        ActiveOperationsPaneTarget::Local => ToolRailOperationTarget::Local,
        ActiveOperationsPaneTarget::Ssh(host_id) => ToolRailOperationTarget::Ssh { host_id },
    }
}

/// Fixing the right rail will clearly distinguish between no targets, local pane, and SSH HostId; "None" will no longer implicitly represent the local machine.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolRailOperationTarget {
    Unavailable,
    Local,
    Ssh { host_id: HostId },
}

/// The forwarding is only applied to the explicitly specified SSH targets; the fully managed pages will use the hosts selected by the user. The Local/Unavailable targets are not included in the fallback list for SSH.
///
/// @author kongweiguang
pub(crate) fn resolve_forward_add_host(
    tool_rail_target: Option<&ToolRailOperationTarget>,
    selected_host_id: Option<&HostId>,
) -> Option<HostId> {
    match tool_rail_target {
        Some(ToolRailOperationTarget::Ssh { host_id }) => Some(host_id.clone()),
        Some(ToolRailOperationTarget::Unavailable | ToolRailOperationTarget::Local) => None,
        None => selected_host_id.cloned(),
    }
}

/// The container details only provide instructions for Ports; even if the host is specified by the resolver, the container session cannot be used as a target for an SSH tunnel.
///
/// @author kongweiguang
pub(crate) fn resolve_ports_panel_target(
    target: ToolRailOperationTarget,
    container_target: Option<&ContainerTarget>,
) -> ToolRailOperationTarget {
    if container_target.is_some() {
        ToolRailOperationTarget::Unavailable
    } else {
        target
    }
}

/// When there is no available SSH HostId, the prompt corresponding to main will be displayed depending on whether the container target is active or not. However, the forwarding and gate management remain unchanged.
///
/// @author kongweiguang
pub(crate) fn forward_unavailable_hint(
    container_target: Option<&ContainerTarget>,
) -> (&'static str, &'static str) {
    if container_target.is_some() {
        (
            "当前容器目标不支持直接创建 SSH 隧道。请切回宿主 SSH 主机管理端口转发。",
            "The current container target cannot create SSH tunnels directly. Switch back to the host SSH target to manage port forwarding.",
        )
    } else {
        ("请选择 SSH 主机。", "Select an SSH host.")
    }
}

/// The editing always refers to the original defined host. For new creations, only the snapshot taken when the form is opened is used; deliberately not accepting the current panel target that is prone to change.
///
/// @author kongweiguang
pub(crate) fn resolve_forward_form_host(
    edit_host_id: Option<&HostId>,
    add_host_snapshot: Option<&HostId>,
) -> Option<HostId> {
    edit_host_id.or(add_host_snapshot).cloned()
}

/// Only forms that are still open and bound to a valid SSH host can be submitted. Any hidden or lost snapshots must be prevented from being written to.
///
/// @author kongweiguang
pub(crate) fn forward_form_can_save(form_open: bool, host_id: Option<&HostId>) -> bool {
    form_open && host_id.is_some()
}

impl ToolRailOperationTarget {
    /// Service inputs only support SSH hosts as targets. Both “Unavailable” and “Local” options cannot act as targets for other remote hosts.
    ///
    /// @author kongweiguang
    fn host_id(&self) -> Option<HostId> {
        match self {
            Self::Ssh { host_id } => Some(host_id.clone()),
            Self::Unavailable | Self::Local => None,
        }
    }
}

/// The panel only sends requests that require processing by the workspace or file service. The Root is responsible for assigning ownership of Tabs/Panes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OperationsEvent {
    /// The root mode coordinator re-projects the unique operation confirmation status. It does not copy any target or business prerequisites.
    RootConfirmationChanged,
    /// If the tunnel fails, a brief notification will be sent to the workspace to avoid repeating the results in each line or heading.
    ForwardError { message: String },
    OpenContainerFilesRequested {
        container_panel_context: Option<ContainerPanelContext>,
        target: ContainerTarget,
        path: String,
    },
    ContainerExecRequested {
        container_panel_context: Option<ContainerPanelContext>,
        target: ContainerTarget,
        command: Vec<String>,
    },
    ContainerLogsRequested {
        container_panel_context: Option<ContainerPanelContext>,
        target: ContainerTarget,
        name: String,
    },
    ContainerPinRequested {
        context: Option<ContainerPanelContext>,
        target: ContainerTarget,
        container: Box<ContainerSummary>,
    },
    OpenComposeConfigRequested {
        container_panel_context: Option<ContainerPanelContext>,
        endpoint: FileEndpoint,
        selection_name: String,
        root_path: Option<String>,
    },
    /// Use case for reusing files in the YAML preview within a page; request_id is only used for receipt isolation and does not grant any new target permissions.
    ComposeYamlPreviewRequested {
        context: Option<ContainerPanelContext>,
        request_id: u64,
        endpoint: FileEndpoint,
    },
    ContainerMutationRequested {
        context: ContainerPanelContext,
        request: ContainerMutationRequest,
    },
    ComposeMutationRequested {
        context: ContainerPanelContext,
        target: ComposeProjectTarget,
        action: ComposeAction,
    },
    ContainerReadRequested {
        context: ContainerPanelContext,
        target: ContainerTarget,
        kind: ContainerReadKind,
    },
    ContainerRefreshRequested {
        context: ContainerPanelContext,
        runtime: ContainerRuntime,
    },
    SendTmuxQuickrefRequested {
        pane_id: PaneId,
        binding: UiSessionBinding,
        target: TmuxTarget,
        session_id: String,
        text: String,
        kind: TmuxQuickrefKind,
    },
    TmuxAttachRequested {
        target: TmuxTarget,
        session_id: String,
        session_name: String,
        terminal: Option<TmuxAttachTerminalBinding>,
    },
    /// Request that the original terminal queue, which is frozen when the Root button is clicked, receives one default separation shortcut key.
    TmuxDetachCurrentRequested {
        target: TmuxTarget,
        terminal: TmuxAttachTerminalBinding,
    },
    /// After the authority `list_sessions` session is refreshed, notify Root to check the additional status during operation. Sessions that have been manually disconnected or terminated will be automatically cleared.
    TmuxSnapshotUpdated {
        target: TmuxTarget,
        snapshot_generation: u64,
        sessions: Vec<TmuxSession>,
    },
}

/// The Root routing mechanism distinguishes between tmux shortcuts and shell commands, ensuring that control characters are treated as special characters rather than ordinary text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TmuxQuickrefKind {
    Command,
    Shortcut,
}

/// Root confirmed that the tmux pane is visible, focused, and ready. The operation panel only carries the projection information, without attempting to parse the current terminal itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TmuxQuickrefTerminalBinding {
    pub pane_id: PaneId,
    pub binding: UiSessionBinding,
}

/// It refers to the current local target or SSH terminal target for the Root projection. The mutually exclusive variant prevents confusion between the “profile” and “host” targets.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TmuxAttachTarget {
    Local { profile_id: Option<String> },
    Ssh { host_id: HostId },
}

impl TmuxAttachTarget {
    /// Convert the trusted target into an input for the operations service. The local profile will use the actual binding value instead of default values.
    ///
    /// @author kongweiguang
    pub fn to_tmux_target(&self) -> TmuxTarget {
        match self {
            Self::Local { profile_id } => TmuxTarget {
                profile_id: profile_id.clone(),
                ..TmuxTarget::default()
            },
            Self::Ssh { host_id } => TmuxTarget {
                host_id: Some(host_id.clone()),
                ..TmuxTarget::default()
            },
        }
    }

    /// Return the host that is required to align with the sidebar target; the local machine must remain at `None`, and no other selected remote hosts can be borrowed.
    ///
    /// @author kongweiguang
    pub fn host_id(&self) -> Option<&HostId> {
        match self {
            Self::Local { .. } => None,
            Self::Ssh { host_id } => Some(host_id),
        }
    }

    /// Compare the host/profile information of the panes, while maintaining the socket scope of the caller. This helps prevent the attach operation from being redirected to another pane.
    ///
    /// @author kongweiguang
    pub fn matches_tmux_target(&self, target: &TmuxTarget) -> bool {
        let bound = self.to_tmux_target();
        target.validate().is_ok()
            && target.host_id == bound.host_id
            && target.profile_id == bound.profile_id
    }
}

/// Host-level TMUX queries do not grant write privileges to the terminal; the attach control must have a precise pane target binding.
///
/// @author kongweiguang
pub(super) fn tmux_attach_binding_matches_target(
    binding_target: Option<&TmuxAttachTarget>,
    target: &TmuxTarget,
) -> bool {
    binding_target.is_some_and(|binding| binding.matches_tmux_target(target))
}

/// It represents the current terminal identity used by Root for tmux attach operations. This allows for precise restoration to the original pane without the need to create a new tab.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TmuxAttachTerminalBinding {
    pub pane_id: PaneId,
    pub target: TmuxAttachTarget,
    pub binding: UiSessionBinding,
    pub working_directory: Option<String>,
}

/// The process of attaching to a tmux session involves separate decisions regarding which target to read from either the `owner` or `host/profile` configuration.
///
/// Switching panes between the same host only changes the owner: It is necessary to increment the
/// session generation and revoke the freeze confirmation, detach intent, and late write-back
/// visibility. However, the session list as well as the details of the window/pane/capture are
/// still bound to the same `TmuxTarget`, allowing for direct reuse. Reading and accessing details
/// are only reset when the target identity changes or becomes invalid, to avoid displaying old
/// target data or requests across different targets. Whether reading can be performed immediately
/// after resetting depends on the visibility and initialization status of the system.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TmuxAttachTransition {
    pub(super) owner_changed: bool,
    pub(super) reset_reads: bool,
    pub(super) load_sessions: bool,
}

/// Separate the changes to the owner from those to the data targets, so that sessions and details of the same tmux server are not cleared when panes are switched.
///
/// @author kongweiguang
fn plan_tmux_attach_transition(
    current: Option<&TmuxAttachTerminalBinding>,
    next: Option<&TmuxAttachTerminalBinding>,
    previous_target: &TmuxTarget,
    next_target: &TmuxTarget,
    target_available: bool,
    phase: SectionPhase,
    can_read: bool,
) -> TmuxAttachTransition {
    let owner_changed = match (current, next) {
        (Some(current), Some(next)) => {
            current.pane_id != next.pane_id
                || current.target != next.target
                || current.binding != next.binding
        }
        (None, None) => false,
        _ => true,
    };
    let target_changed = previous_target != next_target;
    let reset_reads = target_changed || !target_available;
    // Only when the device is mounted for the first time or recovered from being unavailable, and only when it is visible and initialized, will it actively read the data. Hidden panels will wait until they are activated before being read.
    let load_sessions =
        target_available && can_read && (reset_reads || phase == SectionPhase::NotLoaded);
    TmuxAttachTransition {
        owner_changed,
        reset_reads,
        load_sessions,
    }
}

/// The separation request freezes the tmux session, allowing for querying of target locations and identifying visible terminals. It is not required that the pane has ever executed the `attach` command before.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct TmuxDetachIntent {
    target: TmuxTarget,
    terminal: TmuxAttachTerminalBinding,
}

/// The instant attach ticket only binds the target of this connection, the session ID, and the terminal identity. This eliminates the coupling with the RPC for the details list.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct TmuxPendingAttachTicket {
    target: TmuxTarget,
    session_id: String,
    terminal: TmuxAttachTerminalBinding,
}

/// Fallback will be used to display the saved host names first, followed by the subtitle. By default, common tags will be used for fallback purposes, to avoid exposing the bare UUID `HostId`.
///
/// @author kongweiguang
pub(super) fn desensitized_host_label(
    display_name: Option<&str>,
    subtitle: Option<&str>,
) -> String {
    if let Some(name) = display_name.map(str::trim).filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    if let Some(subtitle) = subtitle.map(str::trim).filter(|sub| !sub.is_empty()) {
        return subtitle.to_owned();
    }
    crate::locale::text("SSH 主机", "SSH host").to_string()
}

/// When returning to the fixed container panel, the list will only be re-fetched if there are no loaded containers, no pending write operations, and no dirty flags associated with the target container.
///
/// @author kongweiguang
fn should_reload_containers_on_activate(
    phase: SectionPhase,
    needs_mutation_refresh: bool,
    is_dirty: bool,
) -> bool {
    phase == SectionPhase::NotLoaded
        || (phase != SectionPhase::Loading && (needs_mutation_refresh || is_dirty))
}

/// The "detach" operation only applies to the binding of panes, transports, and the entire UI session. The working directory is not involved in the process of storing credentials.
///
/// @author kongweiguang
fn tmux_detach_terminal_matches(
    expected: &TmuxAttachTerminalBinding,
    current: &TmuxAttachTerminalBinding,
) -> bool {
    expected.pane_id == current.pane_id
        && expected.target == current.target
        && expected.binding == current.binding
}

/// The separation request must still hit the tmux service target and the terminal generation should
/// be fully visible. Changes in the working directory do not affect the writing destination; any
/// changes to pane, transport, owner, or generation will be rejected.
///
/// @author kongweiguang
fn tmux_detach_intent_matches_current(
    intent: &TmuxDetachIntent,
    target: &TmuxTarget,
    terminal: &TmuxAttachTerminalBinding,
) -> bool {
    &intent.target == target
        && tmux_detach_terminal_matches(&intent.terminal, terminal)
        && terminal.target.matches_tmux_target(target)
}

/// Separate keys can be sent only when the target and pane exactly match, and there are no duplicate requests or concurrent write operations occurring.
///
/// @author kongweiguang
fn tmux_detach_intent_can_send(
    intent: &TmuxDetachIntent,
    target: &TmuxTarget,
    terminal: &TmuxAttachTerminalBinding,
    detach_request_pending: bool,
    busy: bool,
) -> bool {
    !detach_request_pending && !busy && tmux_detach_intent_matches_current(intent, target, terminal)
}

impl EventEmitter<OperationsEvent> for OperationsView {}

/// The actual capacity of the Ops page is divided into different regions. Switching between regions only changes the current view, without requiring any reconfiguration of services, connections, or ongoing requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationsSection {
    ServerInfo,
    Containers,
    Tmux,
    PortForwards,
}

/// The automatic refresh cycle for server resources. In manual mode, only the first time the data was loaded and any manually initiated refreshes are retained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServerInfoRefreshInterval {
    Manual,
    OneSecond,
    ThreeSeconds,
    FiveSeconds,
    TenSeconds,
    ThirtySeconds,
    SixtySeconds,
    FiveMinutes,
}

impl ServerInfoRefreshInterval {
    /// Provide limited product cycle options to avoid any arbitrary values causing pressure on remote probes.
    pub(super) const OPTIONS: [Self; 8] = [
        Self::Manual,
        Self::OneSecond,
        Self::ThreeSeconds,
        Self::FiveSeconds,
        Self::TenSeconds,
        Self::ThirtySeconds,
        Self::SixtySeconds,
        Self::FiveMinutes,
    ];

    /// A compact way of writing fixed numbers and units, to avoid changing the width of the right rail selector when switching languages; manual items will still be localized according to the language setting.
    pub(super) const fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::Manual => ("手动", "Manual"),
            Self::OneSecond => ("1s", "1s"),
            Self::ThreeSeconds => ("3s", "3s"),
            Self::FiveSeconds => ("5s", "5s"),
            Self::TenSeconds => ("10s", "10s"),
            Self::ThirtySeconds => ("30s", "30s"),
            Self::SixtySeconds => ("60s", "60s"),
            Self::FiveMinutes => ("5min", "5min"),
        }
    }

    /// When hidden, the periodic sampling is stopped, allowing any existing drivers to wait for a visibility signal to activate again. The repaint mechanism is responsible for updating the display in real time.
    ///
    /// @author kongweiguang
    pub(super) fn period(self, panel_active: bool) -> Option<Duration> {
        if !panel_active {
            return None;
        }
        let configured = match self {
            Self::Manual => return None,
            Self::OneSecond => Duration::from_secs(1),
            Self::ThreeSeconds => Duration::from_secs(3),
            Self::FiveSeconds => Duration::from_secs(5),
            Self::TenSeconds => Duration::from_secs(10),
            Self::ThirtySeconds => Duration::from_secs(30),
            Self::SixtySeconds => Duration::from_secs(60),
            Self::FiveMinutes => Duration::from_secs(300),
        };
        Some(configured)
    }
}

/// The minimum setting for the automatic sampling driver’s snapshot; changes to this setting will wake up the same serial task.
#[derive(Clone)]
struct ServerMonitorConfiguration {
    revision: u64,
    server_generation: u64,
    immediate_revision: u64,
    manual_refresh_revision: u64,
    consecutive_failures: u32,
    panel_active: bool,
    server_section_visible: bool,
    interval: ServerInfoRefreshInterval,
    wake: CancellationToken,
}

/// The details of the read status are separated from the result snapshot. Even when refreshing or canceling, the last successful result for the same target can still be displayed.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DetailReadPhase {
    #[default]
    Idle,
    Loading,
    Ready,
    Cancelled,
    Failed,
}

/// Details of the projection retain the snapshot based on precise targets; only when the target changes, old data is discarded. Failures and cancellations are not disguised as empty results.
///
/// @author kongweiguang
pub(super) struct DetailReadState<Target, Value> {
    target: Option<Target>,
    data: Option<Value>,
    phase: DetailReadPhase,
    feedback: Option<String>,
}

impl<Target, Value> Default for DetailReadState<Target, Value> {
    /// The empty details have never been read from any source. This avoids the need to require the domain projection to implement default values.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            target: None,
            data: None,
            phase: DetailReadPhase::Idle,
            feedback: None,
        }
    }
}

impl<Target: PartialEq, Value> DetailReadState<Target, Value> {
    /// The new target will clear the projection; the same target will refresh and retain the recognizable old snapshots until the new receipt arrives.
    ///
    /// @author kongweiguang
    pub(super) fn begin(&mut self, target: Target) {
        if self.target.as_ref() != Some(&target) {
            self.data = None;
        }
        self.target = Some(target);
        self.phase = DetailReadPhase::Loading;
        self.feedback = None;
    }

    /// Only those acknowledgments that are currently being processed and still in the read state will be accepted. Any errors will result in the retention of the last successful outcome of that target.
    ///
    /// @author kongweiguang
    pub(super) fn complete(&mut self, target: &Target, result: Result<Value, String>) -> bool {
        if self.target.as_ref() != Some(target) || self.phase != DetailReadPhase::Loading {
            return false;
        }
        match result {
            Ok(data) => {
                self.data = Some(data);
                self.phase = DetailReadPhase::Ready;
                self.feedback = None;
            }
            Err(message) => {
                self.phase = DetailReadPhase::Failed;
                self.feedback = Some(message);
            }
        }
        true
    }

    /// Cancel only during actual reading, while retaining the snapshot and precise target for the user to explicitly retry.
    ///
    /// @author kongweiguang
    pub(super) fn cancel(&mut self, message: String) -> bool {
        if self.phase != DetailReadPhase::Loading {
            return false;
        }
        self.phase = DetailReadPhase::Cancelled;
        self.feedback = Some(message);
        true
    }

    /// When the target becomes invalid or there are changes during runtime, all related details should be discarded to avoid displaying outdated data for invalid objects.
    ///
    /// @author kongweiguang
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    /// The query status is used by the UI to determine whether it is still in the waiting state. Reading projections does not expose any sensitive fields.
    ///
    /// @author kongweiguang
    pub(super) fn phase(&self) -> DetailReadPhase {
        self.phase
    }

    /// Only read-only access is allowed for the last successfully created snapshot, to avoid rendering or use cases bypassing the result state when writing data.
    ///
    /// @author kongweiguang
    pub(super) fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    /// The reasons for cancellation or failure are presented in the same detail area, while maintaining the display boundary for domain errors.
    ///
    /// @author kongweiguang
    pub(super) fn feedback(&self) -> Option<&str> {
        self.feedback.as_deref()
    }

    /// The read target is verified against the authoritative list. Retry details are only retained if the target still exists.
    ///
    /// @author kongweiguang
    pub(super) fn target(&self) -> Option<&Target> {
        self.target.as_ref()
    }

    /// Differentiate between states where data has not been requested yet, and those where data is being loaded but has not yet been successfully retrieved.
    ///
    /// @author kongweiguang
    pub(super) fn has_state(&self) -> bool {
        self.target.is_some()
    }
}

/// The logs and resource snapshots of the same container belong to different read targets and cannot be reused interchangeably.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContainerOutputTarget {
    pub(super) target: ContainerTarget,
    pub(super) kind: ContainerOutputKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContainerOutputKind {
    Logs,
    Stats,
}

/// Retain the structure of the resource snapshot and the original data. The display layer cannot reverse-parse the metrics from the localized summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ContainerOutputData {
    Logs(String),
    Stats(ContainerStats),
}

impl ContainerOutputData {
    /// The complete operation and maintenance workbench continues to use the original summary. The monitoring on the right rail displays the main metric partitions drawn from the same snapshot.
    pub(super) fn display_text(&self) -> String {
        match self {
            Self::Logs(output) => output.clone(),
            Self::Stats(stats) => format!(
                "CPU {} · {} {} / {} · {} {} · {} {} · PIDs {}",
                stats.cpu_percent.as_deref().unwrap_or("—"),
                crate::locale::text("内存", "memory"),
                stats.memory_usage.as_deref().unwrap_or("—"),
                stats.memory_percent.as_deref().unwrap_or("—"),
                crate::locale::text("网络", "network"),
                stats.network_io.as_deref().unwrap_or("—"),
                crate::locale::text("磁盘", "disk"),
                stats.block_io.as_deref().unwrap_or("—"),
                stats.pids.as_deref().unwrap_or("—"),
            ),
        }
    }

    /// Only resources with read access to branches are allowed to obtain structured data. Logs cannot be used as empty metric snapshots.
    pub(super) fn stats(&self) -> Option<&ContainerStats> {
        match self {
            Self::Stats(stats) => Some(stats),
            Self::Logs(_) => None,
        }
    }
}

/// For tmux, it's necessary to distinguish between situations where the "server is unavailable" and those where zero sessions are found.
#[derive(Clone, Debug)]
pub(super) struct TmuxSnapshot {
    pub(super) capability: TmuxCapability,
    pub(super) sessions: Vec<TmuxSession>,
}

/// The windows, panes, and captured results associated with a specific session are only displayed during that session.
#[derive(Default)]
pub(super) struct TmuxDetailState {
    pub(super) session_id: Option<String>,
    pub(super) session_name: Option<String>,
    pub(super) windows: Option<Vec<TmuxWindow>>,
    pub(super) windows_loading: bool,
    pub(super) windows_error: Option<String>,
    pub(super) panes: Option<Vec<TmuxPane>>,
    pub(super) panes_loading: bool,
    pub(super) panes_error: Option<String>,
    pub(super) capture: Option<TmuxPaneCapture>,
    pub(super) capture_loading: bool,
    pub(super) capture_error: Option<String>,
    pub(super) pane_target_window_id: Option<String>,
    pub(super) capture_target_pane_id: Option<String>,
    pub(super) generation: u64,
    pub(super) cancellation: Option<CancellationToken>,
    capture_request: LatestRequestState,
}

impl TmuxDetailState {
    /// When the panel is hidden, only the currently ongoing TMUX operations will be terminated. A clear retry message will be provided for the corresponding operations.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_pending_reads(&mut self) {
        let mut list_read_cancelled = false;
        if self.windows_loading || self.panes_loading {
            if let Some(cancellation) = self.cancellation.take() {
                cancellation.cancel();
            }
            let message = crate::locale::text(
                "读取已取消，可再次点击当前 session 的“窗口 / 分屏”重试。",
                "Read cancelled; click this session's “Windows / panes” action to retry.",
            )
            .to_string();
            if self.windows_loading {
                self.windows_loading = false;
                self.windows_error = Some(message.clone());
            }
            if self.panes_loading {
                self.panes_loading = false;
                self.panes_error = Some(
                    crate::locale::text(
                        "分屏读取已取消，可再次点击当前窗口重试。",
                        "Pane list cancelled; click the current window to retry.",
                    )
                    .to_string(),
                );
            }
            self.generation = self.generation.wrapping_add(1).max(1);
            list_read_cancelled = true;
        }
        if self.capture_loading {
            self.capture_request.cancel_pending();
            self.capture_loading = false;
            self.capture_error = Some(
                crate::locale::text(
                    "输出捕获已取消，可再次点击该 pane 的“捕获 200 行”重试。",
                    "Capture cancelled; click this pane's “Capture 200 lines” action to retry.",
                )
                .to_string(),
            );
        }
        if list_read_cancelled {
            self.cancellation = None;
        }
    }
}

/// Each capability retains the last successful snapshot and error status. Faults in Docker/tmux will not affect the server or forwarding processes.
pub struct OperationsView {
    operations: Arc<OperationsService>,
    executor: ApplicationTaskExecutor,
    host_target: Option<HostId>,
    /// None represents the complete operation and maintenance page; the fixed right rail is explicitly blocked from falling back using the "Unavailable" status.
    tool_rail_target: Option<ToolRailOperationTarget>,
    /// Ports only uses the precise container identity to distinguish between the main ones; it does not authorize the SSH host of that container to create tunnels.
    tool_rail_container_target: Option<ContainerTarget>,
    /// Used only for titles and promotional texts; the actual target is still independently determined by HostId/typed target.
    host_display_names: HashMap<HostId, gpui_kit::SharedString>,
    host_subtitles: HashMap<HostId, gpui_kit::SharedString>,
    /// When ToolRail is hidden, low-frequency server samples are still retained. However, high-frequency queries and subscription operations are stopped.
    active: bool,
    runtime: ContainerRuntime,
    /// The container runtime, along with the host, forms the request generation that determines the list of containers. Changes to the runtime do not affect other components of the system.
    container_generation: u64,
    target_generation: u64,
    /// In tmux, view generations can be switched between using the “host pane” method. However, notifications related to late mutations cannot be updated, resulting in a UI that shows incorrect information.
    tmux_view_generation: u64,
    /// The server information panel currently only displays the hosts or containers that have been explicitly queried. None of the selected hosts or containers are inferred automatically from the selected tab.
    server_info_target: ServerInfoTarget,
    server_generation: u64,
    server: SectionState<ServerInfoSnapshot>,
    server_info_panel: ServerInfoPanel,
    server_history: ServerInfoHistory,
    server_network_filter: render::server::ServerNetworkFilter,
    server_process_sort: render::server::ServerProcessSort,
    /// The detailed information area and disk filtering status, which are collapsed by default in the system monitoring panel, are available for direct use by the render layer.
    pub(in crate::features::operations) server_cpu_cores_expanded: bool,
    pub(in crate::features::operations) server_system_details_expanded: bool,
    pub(in crate::features::operations) server_disk_filter: state::ServerDiskFilter,
    pub(in crate::features::operations) server_net_expanded: bool,
    pub(in crate::features::operations) server_processes_expanded: bool,
    server_refresh_interval: ServerInfoRefreshInterval,
    server_monitor_revision: u64,
    server_monitor_immediate_revision: u64,
    /// After the user manually refreshes the data, the value is incremented to reset the background driver’s timing mechanism, thereby avoiding sudden collisions with periodic ticks.
    server_monitor_manual_refresh_revision: u64,
    /// The number of consecutive sampling failures, used to calculate the exponential backoff duration for monitoring drivers.
    server_consecutive_failures: u32,
    server_monitor_started: bool,
    server_monitor_cancellation: CancellationToken,
    server_monitor_wake: CancellationToken,
    containers: SectionState<Vec<ContainerSummary>>,
    /// List navigation and filtering are retained in the host view. User selections across panes are not recreated for the same host.
    container_host: render::container_panel::ContainerHostPresentation,
    /// The scrolling position before leaving the container list; this position is restored when returning to the list, preventing the browser from scrolling back to the top of a very long list.
    container_list_scroll: Option<Point<Pixels>>,
    /// Leave the scrolling position at the Compose project page; the container details will be restored when returning to the project, or if they are temporarily unavailable.
    container_project_scroll: Option<Point<Pixels>>,
    /// The unique rolling handle of the operation and maintenance text; it explicitly resets or restores the recording position when the page or target is switched.
    operations_scroll: ScrollHandle,
    /// The page preview fixed request endpoint is used to avoid late content from other projects or hosts overwriting the current YAML.
    compose_yaml: compose_yaml::ComposeYamlPreviewState,
    /// Preview the content in the YAML format. The source page is used for the back button and to return to the original page/tab.
    compose_yaml_origin: state::ComposeYamlOrigin,
    /// The full scope of Compose operations remains intact. Even after the removal, the entry point for re-starting the service remains visible. No attempts are made to guess the path based on containers with the same name.
    compose_projects: Vec<ComposeProjectTarget>,
    /// Confirm the removal of the original host/runtime/directory/config sequences. During the transition to the target environment, these confirmations will be revoked.
    compose_pending_down: Option<ComposeProjectTarget>,
    /// During the root-level confirmation, the current container context is frozen. Ultimately, the write operation still requires the Root to perform another gate operation on the live context.
    compose_pending_context: Option<ContainerPanelContext>,
    /// The final submission only involves the processing of those one-time bills that have been registered for confirmation.
    confirmed_compose_down: Option<(ContainerPanelContext, ComposeProjectTarget)>,
    /// The command response and the refresh of the host list are recorded separately. Repeated writing is prohibited until verification is completed.
    container_mutations: container_mutation::ContainerMutationTracker,
    /// Confirm that the content has a separate focus handle. The root layer is responsible for saving and restoring the original workspace focus.
    confirmation_focus: Option<gpui_kit::FocusHandle>,
    tmux: SectionState<TmuxSnapshot>,
    forwards: SectionState<Vec<kerminal_application::operations::ManagedPortForwardSnapshot>>,
    /// When the write operation acknowledgment for the target is not displayed, it is necessary to re-read the authoritative status.
    dirty_targets: DirtyOperationTargets,
    /// The four fixed data areas each retain only one instance of the “first successful result
    /// after the target change”. They do not copy the list contents, nor are they involved in any
    /// data display or request processing mechanisms.
    server_data_entrance: TargetDataEntrance,
    container_data_entrance: TargetDataEntrance,
    tmux_data_entrance: TargetDataEntrance,
    forward_data_entrance: TargetDataEntrance,
    /// The Revision Watcher is canceled along with the view; waiting and reading are still tracked by the application executor.
    forward_watch_cancellation: CancellationToken,
    forward_watch_started: bool,
    forward_watch_generation: u64,
    busy: bool,
    /// The write operation uses a separate cancel token; only after receiving the actual receipt can success or failure be reported.
    mutation_cancellation: Option<CancellationToken>,
    status: Option<String>,
    /// Differentiate between regular success notifications and error/verification-related notifications, to avoid displaying success cards permanently at the bottom of the full dashboard.
    status_is_success: bool,
    /// The latest write-back submitted during the hiding period is temporarily stored by host/runtime. It will be reported and read-back when it returns, without affecting any other targets currently in use.
    deferred_container_feedback: VecDeque<(Option<HostId>, ContainerRuntime, String)>,
    /// Write receipts for operations that are completed after leaving the original tmux target.
    /// These receipts are temporarily stored based on the complete target and the identity of the
    /// operation. When returning to that target, they are consumed once. If the target is switched
    /// to another pane during the same process, the results are displayed directly. Failures,
    /// cancellations, or unknown results are not silently discarded.
    deferred_tmux_feedback: VecDeque<TmuxMutationFeedback>,
    /// The number of unshown results that are discarded from the queue due to overlap with other
    /// identities or capacity limitations. Discarded results must be explicitly visible, otherwise
    /// users won’t be aware that some results have been removed by the bounded policy.
    deferred_tmux_feedback_losses: state::TmuxFeedbackLosses,
    container_output: DetailReadState<ContainerOutputTarget, ContainerOutputData>,
    container_inspect: DetailReadState<ContainerTarget, ContainerInspect>,
    /// “None” indicates a traditional operation and maintenance page. Fixed container tools must possess precise context information necessary for each round of re-projection by the Root entity.
    container_panel_context: Option<ContainerPanelContext>,
    /// The last selected block on the read-only details page. The content is retrieved as needed, without any background polling for updates.
    container_info_tab: ContainerReadKind,
    container_inspect_request: LatestRequestState,
    container_output_request: LatestRequestState,
    container_search: String,
    container_delete_confirmation: Option<container_delete::ContainerDeleteConfirmation>,
    container_output_target_label: Option<String>,
    tmux_details: TmuxDetailState,
    /// Expanding and using shortcut commands does not affect the selected object or connection status of the tmux service.
    tmux_panel: render::tmux::TmuxPanelPresentation,
    /// The snapshot is incremented after each successful update by the authority `list_sessions`, to prevent the accidental deletion of old snapshots that may affect the newly created tmux session state.
    tmux_snapshot_generation: u64,
    tmux_current_session_id: Option<String>,
    tmux_current_session_name: Option<String>,
    /// Quickly submit content only to the currently active tmux pane within the Root environment. The data will not be written to the target device unless explicitly specified.
    tmux_quickref_binding: Option<TmuxQuickrefTerminalBinding>,
    /// The `tmux attach` command only writes the current session information to the root shell or SSH pane on the target machine.
    tmux_attach_binding: Option<TmuxAttachTerminalBinding>,
    /// The instant attach tickets issued here are used for backoff verification purposes, without the need to explicitly open detailed windows for inquiries.
    tmux_pending_attach: Option<TmuxPendingAttachTicket>,
    /// Root is performing verification operations, and separating keys that are being pressed simultaneously to prevent duplicate clicks. If the attempt fails, the pending notification can be cleared, and the process can be retried.
    tmux_detach_pending: Option<TmuxDetachIntent>,
    tmux_pending_kill: Option<String>,
    tmux_rename_target: Option<String>,
    /// The pop-up window fixes the host/profile/socket and the view generation. Keys and buttons cannot be moved to later terminals for switching.
    tmux_dialog_context: Option<(TmuxTarget, u64)>,
    /// The outer "Option" tag is used to create a pop-up window that displays the captured directory. The inner "None" indicates that no current working directory is inherited during the opening of the pop-up window.
    tmux_create_cwd_snapshot: Option<Option<String>>,
    /// Renaming and confirmation of termination retain the current session identity; refreshing does not allow the old ID to be interpreted as a later-created session.
    tmux_dialog_session: Option<TmuxSession>,
    tmux_quickref_open: bool,
    tmux_create_form_open: bool,
    forward_kind: ForwardKind,
    /// The original definitions remain unchanged and serve as the basis for CAS configuration. Forms do not allow for changes in the host assignment.
    forward_edit_expected: Option<PortForwardDefinition>,
    /// When editing, it records whether the original tunnel is still active or has been stopped. This prevents forced activation of a paused tunnel by default.
    forward_edit_was_active: bool,
    /// After editing, the temporarily running instance becomes a newly defined manageable entity. The original ID is still used for precisely stopping the old instance.
    forward_edit_transient_id: Option<String>,
    /// When the Add Form is opened, the SSH host will be frozen. Any changes to the target column later on must remain consistent with this initial configuration.
    forward_add_host_expected: Option<HostId>,
    /// Form-level errors, such as failed endpoint validation or port conflicts after saving, are retained with the form for easy correction.
    pub(super) forward_form_error: Option<String>,
    /// The unknown storage retains the original transaction ID and expected content. No further writes are allowed before verification.
    forward_save_pending: Option<PortForwardDefinition>,
    /// Confirm the deletion of the freeze definition and the target generation. Objects that are switched or modified later cannot be deleted after the expiration of this confirmation period.
    forward_pending_delete: Option<(PortForwardDefinition, u64)>,
    theme_mode: ThemeMode,
    compact_layout: bool,
    section_selection: SectionSelection,
    initialized: bool,
    inputs: Option<OperationsInputs>,
    /// The SOCKS application panel only reads snapshot data in the running state. The specific session binding is injected by the Root.
    proxy_panel: Option<Entity<proxy_panel::ProxyApplicationPanel>>,
    proxy_panel_observer: Option<gpui_kit::Subscription>,
}

impl OperationsView {
    /// Operational actions that have not yet been completed, as well as editable forms, cannot be discarded along with the read-only panel cache.
    ///
    /// @author kongweiguang
    pub(crate) fn window_transfer_blocked(&self, cx: &gpui_kit::App) -> bool {
        self.busy
            || self.mutation_cancellation.is_some()
            || self.compose_pending_down.is_some()
            || self.compose_pending_context.is_some()
            || self.confirmed_compose_down.is_some()
            || self.container_delete_confirmation.is_some()
            || self
                .container_mutations
                .blocks_scope(&self.host_target, self.runtime)
            || !self.deferred_container_feedback.is_empty()
            || !self.deferred_tmux_feedback.is_empty()
            || self.deferred_tmux_feedback_losses != 0
            || self.tmux_detach_pending.is_some()
            || self.tmux_pending_kill.is_some()
            || self.tmux_rename_target.is_some()
            || self.tmux_create_form_open
            || self.forward_save_pending.is_some()
            || self.forward_pending_delete.is_some()
            || self
                .inputs
                .as_ref()
                .is_some_and(|inputs| inputs.window_transfer_blocked(cx))
            || self
                .proxy_panel
                .as_ref()
                .is_some_and(|panel| panel.read(cx).window_transfer_blocked())
    }

    /// Only the use cases and task executors created by the composite root are injected; the input entities are initialized only after the actual window appears.
    ///
    /// @author kongweiguang
    pub fn new(operations: Arc<OperationsService>, executor: ApplicationTaskExecutor) -> Self {
        Self {
            operations,
            executor,
            host_target: None,
            tool_rail_target: None,
            tool_rail_container_target: None,
            host_display_names: HashMap::new(),
            host_subtitles: HashMap::new(),
            active: true,
            runtime: ContainerRuntime::Docker,
            container_generation: 1,
            target_generation: 1,
            tmux_view_generation: 1,
            server_info_target: ServerInfoTarget::Local,
            server_generation: 1,
            server: SectionState::new(),
            server_info_panel: ServerInfoPanel::default(),
            server_history: ServerInfoHistory::default(),
            server_network_filter: Default::default(),
            server_process_sort: Default::default(),
            server_cpu_cores_expanded: false,
            server_system_details_expanded: false,
            server_disk_filter: state::ServerDiskFilter::default(),
            server_net_expanded: false,
            server_processes_expanded: false,
            server_refresh_interval: ServerInfoRefreshInterval::ThreeSeconds,
            server_monitor_revision: 1,
            server_monitor_immediate_revision: 1,
            server_monitor_manual_refresh_revision: 0,
            server_consecutive_failures: 0,
            server_monitor_started: false,
            server_monitor_cancellation: CancellationToken::new(),
            server_monitor_wake: CancellationToken::new(),
            containers: SectionState::new(),
            container_host: Default::default(),
            container_list_scroll: None,
            container_project_scroll: None,
            operations_scroll: ScrollHandle::new(),
            compose_yaml: Default::default(),
            compose_yaml_origin: state::ComposeYamlOrigin::default(),
            compose_projects: Vec::new(),
            compose_pending_down: None,
            compose_pending_context: None,
            confirmed_compose_down: None,
            container_mutations: Default::default(),
            confirmation_focus: None,
            tmux: SectionState::new(),
            forwards: SectionState::new(),
            dirty_targets: DirtyOperationTargets::default(),
            server_data_entrance: TargetDataEntrance::default(),
            container_data_entrance: TargetDataEntrance::default(),
            tmux_data_entrance: TargetDataEntrance::default(),
            forward_data_entrance: TargetDataEntrance::default(),
            forward_watch_cancellation: CancellationToken::new(),
            forward_watch_started: false,
            forward_watch_generation: 0,
            busy: false,
            mutation_cancellation: None,
            status: None,
            status_is_success: false,
            deferred_container_feedback: VecDeque::new(),
            deferred_tmux_feedback: VecDeque::new(),
            deferred_tmux_feedback_losses: 0,
            container_output: DetailReadState::default(),
            container_inspect: DetailReadState::default(),
            container_panel_context: None,
            container_info_tab: ContainerReadKind::Inspect,
            container_inspect_request: LatestRequestState::default(),
            container_output_request: LatestRequestState::default(),
            container_search: String::new(),
            container_delete_confirmation: None,
            container_output_target_label: None,
            tmux_details: TmuxDetailState::default(),
            tmux_panel: Default::default(),
            tmux_snapshot_generation: 0,
            tmux_current_session_id: None,
            tmux_current_session_name: None,
            tmux_quickref_binding: None,
            tmux_attach_binding: None,
            tmux_pending_attach: None,
            tmux_detach_pending: None,
            tmux_pending_kill: None,
            tmux_rename_target: None,
            tmux_dialog_context: None,
            tmux_create_cwd_snapshot: None,
            tmux_dialog_session: None,
            tmux_quickref_open: false,
            tmux_create_form_open: false,
            forward_kind: ForwardKind::Local,
            forward_edit_expected: None,
            forward_edit_was_active: false,
            forward_edit_transient_id: None,
            forward_add_host_expected: None,
            forward_form_error: None,
            forward_save_pending: None,
            forward_pending_delete: None,
            theme_mode: ThemeMode::System,
            compact_layout: false,
            section_selection: SectionSelection::dashboard(),
            initialized: false,
            inputs: None,
            proxy_panel: None,
            proxy_panel_observer: None,
        }
    }

    /// Clear the current panel feedback message. This is useful when using the “Close Compact Error Bar” button or performing an explicit reset operation.
    ///
    /// @author kongweiguang
    pub(super) fn clear_status(&mut self, cx: &mut Context<Self>) {
        if self.status.is_none() && !self.status_is_success {
            return;
        }
        self.status = None;
        self.status_is_success = false;
        cx.notify();
    }

    /// Obtain the masked host name. The saved name, subtitle, and generic tag will be used sequentially, ensuring that the actual UUID remains confidential.
    ///
    /// @author kongweiguang
    pub(super) fn host_display_label(&self, host_id: &HostId) -> String {
        desensitized_host_label(
            self.host_display_names
                .get(host_id)
                .map(|name| name.as_ref()),
            self.host_subtitles.get(host_id).map(|sub| sub.as_ref()),
        )
    }

    /// Check whether the server monitoring is in a background silent refresh mode. If there are already snapshots, do not flash the header status indicator in gray.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn server_background_refreshing(&self) -> bool {
        self.server.is_background_loading()
    }

    /// Switched to view detailed information on CPU core utilization in system monitoring.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn toggle_server_cpu_cores_expanded(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.server_cpu_cores_expanded = !self.server_cpu_cores_expanded;
        cx.notify();
    }

    /// Switch the display mode of the system monitoring interface.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn toggle_server_system_details_expanded(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.server_system_details_expanded = !self.server_system_details_expanded;
        cx.notify();
    }

    /// Switch the system monitoring disk filtering range (primary volume / all mounted disks).
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_server_disk_filter(
        &mut self,
        filter: state::ServerDiskFilter,
        cx: &mut Context<Self>,
    ) {
        if self.server_disk_filter == filter {
            return;
        }
        self.server_disk_filter = filter;
        cx.notify();
    }

    /// Switch the system monitoring network interface details to display the status.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn toggle_server_net_expanded(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.server_net_expanded = !self.server_net_expanded;
        cx.notify();
    }

    /// Switches the display mode between the system monitoring process list.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn toggle_server_processes_expanded(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.server_processes_expanded = !self.server_processes_expanded;
        cx.notify();
    }

    /// Record the source from which the preview on the Compose YAML page was retrieved. The system supports returning to the original position using both a “Return” button and an escape mechanism.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn set_compose_yaml_origin(
        &mut self,
        origin: state::ComposeYamlOrigin,
    ) {
        self.compose_yaml_origin = origin;
    }

    /// Read the entry source used in the current Compose YAML preview.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn compose_yaml_origin(&self) -> state::ComposeYamlOrigin {
        self.compose_yaml_origin
    }

    /// Return to the source page or original project page via the Compose YAML preview interface. Also, synchronize the scrolling position back to its initial state.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn return_from_compose_yaml(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        match self.compose_yaml_origin {
            state::ComposeYamlOrigin::List => {
                self.back_to_container_list();
            }
            state::ComposeYamlOrigin::Overview => {
                self.container_host
                    .set_project_tab(render::container_panel::ComposeProjectTab::Overview);
                self.scroll_operations_to_top();
            }
            state::ComposeYamlOrigin::Containers => {
                self.container_host
                    .set_project_tab(render::container_panel::ComposeProjectTab::Containers);
                self.restore_container_project_scroll();
            }
        }
        self.compose_yaml_origin = state::ComposeYamlOrigin::Overview;
        cx.notify();
    }

    /// Newly created tunnels will be saved and launched by default. Editing operations will only affect existing tunnels that are currently running. Tunnels that have been stopped or failed will only be saved, without being launched.
    ///
    /// @author kongweiguang
    pub(super) fn default_start_after_forward_save(&self) -> bool {
        self.forward_edit_expected.is_none() || self.forward_edit_was_active
    }

    /// Read the visible and actionable error messages from the current forwarding table.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn forward_form_error(&self) -> Option<&str> {
        self.forward_form_error.as_deref()
    }

    /// Determine whether there are any ongoing write operations that can be canceled together.
    ///
    /// @author kongweiguang
    pub(super) fn can_cancel_mutation(&self) -> bool {
        self.mutation_cancellation.is_some()
    }

    /// Determine whether a cancel request has been sent for the ongoing write operation, to avoid double-clicking.
    ///
    /// @author kongweiguang
    pub(super) fn mutation_cancel_requested(&self) -> bool {
        self.mutation_cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    /// The instantaneous intention is only registered after the Root has placed the attach command
    /// and the return in the precise terminal FIFO. The binding is based on individual
    /// instantaneous attach tickets, rather than selecting from a detailed list. The fixed column
    /// is no longer white `list_windows`. The monotonic generation of the most recent authoritative
    /// `list_sessions` refresh is used to prevent race conditions when the Root attaches records
    /// and saves snapshots.
    ///
    /// @author kongweiguang
    pub(crate) fn tmux_snapshot_generation(&self) -> u64 {
        self.tmux_snapshot_generation
    }

    /// The fixed column accepts feedback through terminal output. There is no success prompt when insertion is completed, and queuing is not considered as a sign of connection completion.
    ///
    /// @author kongweiguang
    pub(crate) fn report_tmux_attach_queued(
        &mut self,
        target: &TmuxTarget,
        session_id: &str,
        session_name: &str,
        terminal: &TmuxAttachTerminalBinding,
        cx: &mut Context<Self>,
    ) {
        let pending = self.tmux_pending_attach.take();
        let current_target = self.tmux_target();
        let matches_pending = pending.as_ref().is_some_and(|ticket| {
            &ticket.target == target
                && ticket.session_id == session_id
                && &ticket.terminal == terminal
        });
        let current_context = target == &current_target
            && self.tmux_attach_binding.as_ref() == Some(terminal)
            && !session_id.trim().is_empty()
            && terminal.target.matches_tmux_target(target)
            && (matches_pending || self.tmux_details.session_id.as_deref() == Some(session_id));
        if current_context && self.is_fixed_tmux_view() {
            self.status = None;
            self.status_is_success = false;
        } else if current_context {
            self.status = Some(
                crate::locale::text(
                    format!("已将 tmux 会话“{session_name}”的连接命令提交到当前终端；请核对回显后刷新会话，确认连接状态。"),
                    format!(
                        "Queued the attach command for tmux session “{session_name}”; verify its terminal output, then refresh sessions to confirm the connection."
                    ),
                )
                .to_string(),
            );
            self.status_is_success = true;
        }
        cx.notify();
    }

    /// When Root refuses to establish a connection with tmux, or when a quick query is sent, the reason for refusal will be returned to the source panel. It no longer remains as an invisible global status message.
    ///
    /// @author kongweiguang
    pub(crate) fn report_tmux_action_rejected(
        &mut self,
        target: &TmuxTarget,
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.tmux_pending_attach = None;
        if self.active && &self.tmux_target() == target {
            self.status = Some(message);
            self.status_is_success = false;
            cx.notify();
        }
    }

    /// The currently focused terminal must be attached to the tmux session and able to receive separation commands before `Ctrl-b d` can be sent.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn tmux_detach_ready(&self) -> bool {
        self.current_tmux_attach_intent().is_some()
    }

    /// Only when the current terminal is explicitly attached to a tmux session and the target/pane matches the conditions specified, can `Ctrl-b d` be sent.
    ///
    /// @author kongweiguang
    fn current_tmux_attach_intent(&self) -> Option<TmuxDetachIntent> {
        if !self.tmux_target_available()
            || self.busy
            || (self.tmux_current_session_id.is_none() && self.tmux_current_session_name.is_none())
        {
            return None;
        }
        let target = self.tmux_target();
        let terminal = self.tmux_attach_binding.as_ref()?;
        let intent = TmuxDetachIntent {
            target,
            terminal: terminal.clone(),
        };
        tmux_detach_intent_can_send(
            &intent,
            &intent.target,
            terminal,
            self.tmux_detach_pending.is_some(),
            self.busy,
        )
        .then_some(intent)
    }

    /// The separation event first registers as a single pending event to prevent double-clicking. Then, the Root node freezes the owner process to verify its identity, and reports whether the process has been successfully added to the queue.
    ///
    /// @author kongweiguang
    fn request_tmux_detach_current(&mut self, cx: &mut Context<Self>) {
        let Some(intent) = self.current_tmux_attach_intent() else {
            return;
        };
        self.tmux_detach_pending = Some(intent.clone());
        cx.emit(OperationsEvent::TmuxDetachCurrentRequested {
            target: intent.target,
            terminal: intent.terminal,
        });
        cx.notify();
    }

    /// Before pressing the Root key, review the pending intent, current attachment status, target, and original generation. Reject any delayed events and switch to a new target.
    ///
    /// @author kongweiguang
    pub(crate) fn tmux_detach_request_is_current(
        &self,
        target: &TmuxTarget,
        terminal: &TmuxAttachTerminalBinding,
    ) -> bool {
        let Some(pending) = self.tmux_detach_pending.as_ref() else {
            return false;
        };
        let current = TmuxDetachIntent {
            target: target.clone(),
            terminal: terminal.clone(),
        };
        self.tmux_target_available()
            && !self.busy
            && (self.tmux_current_session_id.is_some() || self.tmux_current_session_name.is_some())
            && target == &self.tmux_target()
            && self
                .tmux_attach_binding
                .as_ref()
                .is_some_and(|current| tmux_detach_terminal_matches(terminal, current))
            && pending == &current
            && tmux_detach_intent_matches_current(pending, target, terminal)
    }

    /// When a request is successfully processed, no message indicating successful processing will be displayed. If the request fails, the reason for the failure will still be indicated. The processing of requests is not attempted to mimic actions performed by the server.
    ///
    /// @author kongweiguang
    pub(crate) fn report_tmux_detach_current_result(
        &mut self,
        target: &TmuxTarget,
        terminal: &TmuxAttachTerminalBinding,
        queued: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.tmux_detach_pending.clone() else {
            return;
        };
        if !tmux_detach_intent_matches_current(&pending, target, terminal) {
            return;
        }
        let current_context = target == &self.tmux_target()
            && self
                .tmux_attach_binding
                .as_ref()
                .is_some_and(|current| tmux_detach_terminal_matches(terminal, current));
        self.tmux_detach_pending = None;
        if !current_context {
            cx.notify();
            return;
        }
        if queued && self.is_fixed_tmux_view() {
            self.status = None;
            self.status_is_success = false;
        } else if queued {
            self.status = Some(
                crate::locale::text(
                    "已发送默认 tmux 分离快捷键 Ctrl+B,d；核对回显后请刷新会话。自定义 prefix 请在快捷键参考中查看。",
                    "Sent the default tmux detach shortcut Ctrl+B,d; verify the terminal output, then refresh sessions. For a custom prefix, use the shortcut reference.",
                )
                .to_string(),
            );
            self.status_is_success = true;
        } else {
            self.status = Some(
                crate::locale::text(
                    "未能向当前终端发送 tmux 分离快捷键；检查目标绑定后重试。",
                    "Could not send the tmux detach shortcut to the current terminal; check the target binding and retry.",
                )
                .to_string(),
            );
            self.status_is_success = false;
        }
        cx.notify();
    }

    /// When the language changes, any created forms will be refreshed automatically. No hidden panels will be initialized, and no input values will be replaced.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        if let Some(inputs) = self.inputs.as_ref() {
            inputs.refresh_locale(window, cx);
        }
    }

    /// Create a separate fixed partition view for multi-slot mounting on ToolRail; the instance status is independent, while services and executors are shared by the composite root.
    pub fn new_panel(
        operations: Arc<OperationsService>,
        executor: ApplicationTaskExecutor,
        section: OperationsSection,
    ) -> Self {
        let mut view = Self::new(operations, executor);
        view.section_selection = SectionSelection::fixed(section);
        view.active = false;
        view
    }

    /// The container panel targets are set up without initiating any I/O operations. The first read operation is triggered during the lifecycle of the panel after it becomes active.
    ///
    /// @author kongweiguang
    pub fn with_initial_container_panel_context(mut self, context: ContainerPanelContext) -> Self {
        self.apply_container_panel_context(context.clone());
        self.container_panel_context = Some(context);
        self
    }

    /// Update the host context of the terminal or file verified by Root. Any changes in identity will revoke previous confirmations, and any submitted writes will still wait for the original acknowledgment.
    ///
    /// @author kongweiguang
    pub fn set_container_panel_context(
        &mut self,
        context: ContainerPanelContext,
        cx: &mut Context<Self>,
    ) {
        if self.container_panel_context.as_ref() == Some(&context) {
            return;
        }
        let previous_container_scope = (self.host_target.clone(), self.runtime);
        // The unavailable branch only needs to switch the panel gate and retain the snapshot with
        // the same host. When restoring, the retained content should not be used as a new target
        // for replaying. If the host is indeed changed after restoration, reset_for_target will
        // clear the old data. It’s safer to skip this step to avoid incorrect replays.
        let previous_was_unavailable = matches!(
            self.container_panel_context,
            Some(ContainerPanelContext::Unavailable { .. })
        );
        if matches!(context, ContainerPanelContext::Unavailable { .. }) {
            // The panel may be temporarily unavailable due to connection issues, termination of the
            // terminal, or incompatible protocols. It is recommended to retain the navigation and
            // snapshots established with the host. When the panel becomes available again, the
            // original page will be restored, ensuring that the level of items/containers is not
            // lost during the focus change.
            let was_unavailable = matches!(
                self.container_panel_context,
                Some(ContainerPanelContext::Unavailable { .. })
            );
            if !was_unavailable && self.active {
                self.leave_container_page_scroll();
            } else {
                self.scroll_operations_to_top();
            }
            self.container_panel_context = Some(context.clone());
            self.apply_container_panel_context(context);
            self.container_delete_confirmation = None;
            self.compose_pending_down = None;
            self.compose_pending_context = None;
            self.confirmed_compose_down = None;
            cx.emit(OperationsEvent::RootConfirmationChanged);
            self.arm_container_data_entrance_if_changed(&previous_container_scope, cx);
            cx.notify();
            return;
        }
        let same_host = self
            .container_panel_context
            .as_ref()
            .is_some_and(|previous| container_panel::same_host_context_scope(previous, &context));
        if same_host {
            // Keep reading across panes or files with the same host. If not confirmed, the original identity remains unchanged. You must initiate the process again after switching.
            self.container_panel_context = Some(context);
            self.container_delete_confirmation = None;
            self.compose_pending_down = None;
            self.compose_pending_context = None;
            self.confirmed_compose_down = None;
            cx.emit(OperationsEvent::RootConfirmationChanged);
            cx.notify();
            return;
        }
        let preserve_container_snapshot =
            self.container_panel_context
                .as_ref()
                .is_some_and(|current| {
                    container_panel::same_container_info_identity(current, &context)
                });
        if preserve_container_snapshot {
            self.container_panel_context = Some(context);
            cx.notify();
            return;
        }

        self.container_panel_context = Some(context.clone());
        self.apply_container_panel_context(context.clone());
        let scope_changed = self
            .container_host
            .reset_for_target(self.host_target.as_ref(), self.runtime);
        self.target_generation = self.target_generation.wrapping_add(1).max(1);
        self.container_generation = self.container_generation.wrapping_add(1).max(1);
        self.container_inspect_request.cancel_pending();
        self.container_output_request.cancel_pending();
        if scope_changed {
            self.compose_yaml_origin = state::ComposeYamlOrigin::Overview;
            self.compose_yaml.invalidate();
            self.containers.reset(self.container_generation);
            self.container_inspect.reset();
            self.container_output.reset();
            self.container_output_target_label = None;
            self.compose_projects.clear();
            self.reset_operations_scroll();
        } else if matches!(
            self.container_host.page(),
            render::container_panel::ContainerHostPage::List
        ) {
            // When returning to the same host from a temporarily unavailable state, the list will be restored to its original position; the project page will also be restored to its correct position.
            self.container_project_scroll = None;
            self.restore_container_list_scroll();
        } else if matches!(
            self.container_host.page(),
            render::container_panel::ContainerHostPage::ComposeProject { .. }
        ) {
            self.restore_container_project_scroll();
        } else {
            self.scroll_operations_to_top();
        }
        if !scope_changed {
            self.cancel_interrupted_container_reads();
        }
        self.compose_pending_down = None;
        self.compose_pending_context = None;
        self.confirmed_compose_down = None;
        self.container_delete_confirmation = None;
        self.status = None;
        self.status_is_success = false;
        self.restore_deferred_container_feedback(&context);
        if !previous_was_unavailable {
            self.arm_container_data_entrance_if_changed(&previous_container_scope, cx);
        }
        cx.emit(OperationsEvent::RootConfirmationChanged);
        if self.active && self.initialized {
            self.reload_container_context(cx);
        }
        cx.notify();
    }

    /// Read-only access to the latest context provided by Root, used for precise comparison before the composite root performs any external actions.
    ///
    /// @author kongweiguang
    pub fn container_panel_context(&self) -> Option<&ContainerPanelContext> {
        self.container_panel_context.as_ref()
    }

    /// Before leaving the container page, record the positions separately for each item in the list. When entering the project or container page, the text will start from the top.
    fn leave_container_page_scroll(&mut self) {
        match self.container_host.page() {
            render::container_panel::ContainerHostPage::List => {
                self.container_list_scroll = Some(self.operations_scroll.offset());
                self.container_project_scroll = None;
            }
            render::container_panel::ContainerHostPage::ComposeProject { .. } => {
                self.container_project_scroll = Some(self.operations_scroll.offset());
            }
            render::container_panel::ContainerHostPage::Container { .. } => {}
        }
        self.operations_scroll.set_offset(Default::default());
    }

    /// When returning to the list of host containers, the previous position before leaving is restored; when the list becomes shorter, it is captured by GPUI within the valid range.
    fn restore_container_list_scroll(&mut self) {
        let offset = self.container_list_scroll.take().unwrap_or_default();
        self.operations_scroll.set_offset(offset);
    }

    /// When the container details return from the source project, the scrolling position of the project container tab is restored.
    fn restore_container_project_scroll(&mut self) {
        let offset = self.container_project_scroll.take().unwrap_or_default();
        self.operations_scroll.set_offset(offset);
    }

    /// When switching between pages within a project or leaving the project, it’s important to discard the old positions to prevent any offsets from being carried over to other pages or projects.
    fn clear_container_project_scroll(&mut self) {
        self.container_project_scroll = None;
    }

    /// Return to the list of host containers and restore the previous state before leaving.
    pub(super) fn back_to_container_list(&mut self) {
        self.container_host.navigate_to_list();
        self.compose_yaml_origin = state::ComposeYamlOrigin::Overview;
        self.container_project_scroll = None;
        self.restore_container_list_scroll();
    }

    /// When cutting at the top of a page or a block of data, it’s important to avoid inheriting the scrolling offset from the previous page.
    fn scroll_operations_to_top(&mut self) {
        self.operations_scroll.set_offset(Default::default());
    }

    /// When the host or runtime changes, discard the old list/project locations to avoid carrying the old positions to another target.
    fn reset_operations_scroll(&mut self) {
        self.container_list_scroll = None;
        self.container_project_scroll = None;
        self.operations_scroll.set_offset(Default::default());
    }

    /// When returning to the same host but the read ticket has become invalid, the Loading process is terminated. The last snapshot is retained, and the refresh function is re-enabled.
    fn cancel_interrupted_container_reads(&mut self) {
        if self.container_inspect.phase() == DetailReadPhase::Loading {
            self.container_inspect.cancel(
                crate::locale::text(
                    "容器详情读取已中断，请刷新。",
                    "The container details read was interrupted; refresh to retry.",
                )
                .to_string(),
            );
        }
        if self.container_output.phase() == DetailReadPhase::Loading {
            self.container_output.cancel(
                crate::locale::text(
                    "容器监控读取已中断，请刷新。",
                    "The container stats read was interrupted; refresh to retry.",
                )
                .to_string(),
            );
        }
        self.compose_yaml.cancel_pending_preview();
    }

    /// The fixed items in the sidebar will only be displayed in the details when they match the current host, runtime, and the latest list at the same time. The gate information is retrieved from the existing live-context.
    ///
    /// @author kongweiguang
    pub(crate) fn reveal_sidebar_container(
        &mut self,
        expected: &ContainerPanelContext,
        target: &ContainerTarget,
        cx: &mut Context<Self>,
    ) -> SidebarContainerReveal {
        if !self.active || self.container_panel_context.as_ref() != Some(expected) {
            return SidebarContainerReveal::Waiting;
        }
        let host_matches = match expected {
            ContainerPanelContext::Host { host_id, .. } => host_id == &target.host_id,
            ContainerPanelContext::WorkspaceHost { host_id, .. } => {
                target.host_id.as_ref() == Some(host_id)
            }
            _ => false,
        };
        if !host_matches || target.host_id.is_none() {
            return SidebarContainerReveal::Unavailable;
        }
        if self.runtime != target.runtime {
            self.select_runtime(target.runtime, cx);
            return SidebarContainerReveal::Waiting;
        }
        if self.container_host.set_include_stopped(true) {
            self.load_containers(cx);
            return SidebarContainerReveal::Waiting;
        }
        match self.containers.phase() {
            SectionPhase::NotLoaded | SectionPhase::Loading => SidebarContainerReveal::Waiting,
            SectionPhase::Failed | SectionPhase::Cancelled => SidebarContainerReveal::Unavailable,
            SectionPhase::Ready => {
                if !self
                    .containers
                    .data()
                    .is_some_and(|rows| rows.iter().any(|row| row.target == *target))
                {
                    return SidebarContainerReveal::Unavailable;
                }
                self.leave_container_page_scroll();
                self.container_host.select_container_for_inspection(
                    target.clone(),
                    Some(render::container_panel::HostContainerTab::Details),
                );
                self.container_info_tab = ContainerReadKind::Inspect;
                let ticket = self.container_action_ticket(Some(target.clone()));
                self.request_container_read(
                    target.clone(),
                    ContainerReadKind::Inspect,
                    &ticket,
                    cx,
                );
                cx.notify();
                SidebarContainerReveal::Opened
            }
        }
    }

    /// The latest acknowledgments related to the target will no longer be visible; any old feedback associated with the same host/runtime environment will be overwritten by the new acknowledgments.
    ///
    /// @author kongweiguang
    pub(super) fn remember_container_feedback(
        &mut self,
        host_id: Option<HostId>,
        runtime: ContainerRuntime,
        message: String,
    ) {
        self.deferred_container_feedback
            .retain(|(stored_host, stored_runtime, _)| {
                stored_host != &host_id || *stored_runtime != runtime
            });
        self.deferred_container_feedback
            .push_back((host_id, runtime, message));
        while self.deferred_container_feedback.len() > 8 {
            self.deferred_container_feedback.pop_front();
        }
    }

    /// Only when returning to the host management mode does the Host/runtime receipt consumption occur, to avoid mixing it with the details page of another container belonging to the same host.
    ///
    /// @author kongweiguang
    fn restore_deferred_container_feedback(&mut self, context: &ContainerPanelContext) {
        let host_id = match context {
            ContainerPanelContext::Host { host_id, .. } => host_id.clone(),
            ContainerPanelContext::WorkspaceHost { host_id, .. } => Some(host_id.clone()),
            _ => return,
        };
        let runtime = self.runtime;
        if let Some(index) =
            self.deferred_container_feedback
                .iter()
                .rposition(|(stored_host, stored_runtime, _)| {
                    stored_host == &host_id && *stored_runtime == runtime
                })
            && let Some((_, _, message)) = self.deferred_container_feedback.remove(index)
        {
            self.status = Some(message);
            self.status_is_success = false;
        }
    }

    /// After the authoritative read-back verification of the container target is completed, the corresponding temporary feedback is cleared to prevent residual entries from permanently blocking window migration.
    ///
    /// @author kongweiguang
    pub(super) fn clear_deferred_container_feedback(
        &mut self,
        host_id: &Option<HostId>,
        runtime: ContainerRuntime,
    ) {
        self.deferred_container_feedback
            .retain(|(stored_host, stored_runtime, _)| {
                stored_host != host_id || *stored_runtime != runtime
            });
    }

    /// Unified reset of Docker/Podman runtime states ensures consistent convergence during the rolling update process. This ensures that feedback, previewing, confirmation, and temporary storage of responses are all carried out smoothly.
    ///
    /// @author kongweiguang
    pub(super) fn reset_container_runtime_state(
        &mut self,
        runtime: ContainerRuntime,
        cx: &mut Context<Self>,
    ) {
        let previous_container_scope = (self.host_target.clone(), self.runtime);
        self.runtime = runtime;
        self.container_host
            .reset_for_target(self.host_target.as_ref(), runtime);
        self.compose_yaml_origin = state::ComposeYamlOrigin::Overview;
        self.compose_yaml.invalidate();
        self.reset_operations_scroll();
        self.container_generation = self.container_generation.wrapping_add(1).max(1);
        self.containers.reset(self.container_generation);
        self.compose_projects.clear();
        self.compose_pending_down = None;
        self.compose_pending_context = None;
        self.confirmed_compose_down = None;
        self.container_delete_confirmation = None;
        self.container_inspect_request.cancel_pending();
        self.container_output_request.cancel_pending();
        self.container_inspect.reset();
        self.container_output.reset();
        self.container_output_target_label = None;
        self.status = None;
        self.status_is_success = false;
        if let Some(context) = self.container_panel_context.clone() {
            self.restore_deferred_container_feedback(&context);
        }
        self.arm_container_data_entrance_if_changed(&previous_container_scope, cx);
        cx.emit(OperationsEvent::RootConfirmationChanged);
    }

    /// When returning to the current target, the pending write acknowledgments for that target are
    /// consumed. After concatenation, these entries are cleared, preventing duplicate display
    /// during subsequent returns. This also avoids storing old notifications in other
    /// profiles/sockets before resuming communication with the target. If the panel is hidden, its
    /// status may be cleared upon reset of the target, allowing it to be displayed again when
    /// needed. The discard count is also reset to zero, and any notifications are treated as
    /// explicit prompts rather than being re-received multiple times. Since the count isn’t tied to
    /// any specific target, notifications aren’t also sent to that target’s notification area.
    ///
    /// @author kongweiguang
    fn restore_deferred_tmux_feedback(&mut self) {
        if !self.active {
            return;
        }
        let target = self.tmux_target();
        let mut messages = take_deferred_tmux_feedback(&mut self.deferred_tmux_feedback, &target)
            .into_iter()
            .collect::<Vec<_>>();
        let losses = std::mem::take(&mut self.deferred_tmux_feedback_losses);
        // The target receipt and notification of loss are combined during the same consumption
        // process. Only one notification is sent for cases where the item is lost, and no repeated
        // notifications will be generated for multiple consumptions. Only the number of items lost
        // and the reasons for the loss are reported; the origin of the items is not included in the
        // notifications. The lost items are not re-allocated to the current target instead of being
        // ignored.
        if losses > 0 {
            messages.push(state::tmux_feedback_loss_notice(losses));
        }
        let Some(message) = messages
            .into_iter()
            .reduce(|joined, message| format!("{joined}\n{message}"))
        else {
            return;
        };
        self.status = Some(match self.status.take() {
            Some(previous) if !previous.is_empty() => format!("{previous}\n{message}"),
            _ => message,
        });
    }

    /// There is no description for the success confirmation under a compact layout, but the old
    /// code will explicitly clear the status within the generation gate. After switching to the
    /// delivery channel, the "Clear residual waiting/cancel prompt" semantics must still be
    /// maintained for None. Otherwise, the "Cancel requested" status will remain permanently after
    /// the actual completion at the remote end, which contradicts the real final state. The status
    /// of None is only cleared when the current visible target is consistent with the frozen
    /// target: when the target has left, the status belongs to a new target and cannot be cleared
    /// on its behalf. The status of the hidden panel will naturally be cleared as the target is
    /// reset, so no further handling is required.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn apply_tmux_mutation_receipt(
        &mut self,
        frozen_target: &TmuxTarget,
        identity: TmuxMutationIdentity,
        message: Option<String>,
    ) {
        match message {
            Some(message) => self.apply_tmux_mutation_feedback(frozen_target, identity, message),
            None => {
                if self.active && &self.tmux_target() == frozen_target {
                    self.status = None;
                }
            }
        }
    }

    /// When writing the receipt, only the visible panels that still display the same target are
    /// updated. If the target has been removed, the panel is hidden, or the target no longer exists
    /// during the current query, the data is temporarily stored based on the complete target and
    /// the identity of the operator. Once the data is re-displayed, it will still match the
    /// original target, or be displayed again after the target is retrieved. Changing the pane with
    /// the same target simply changes the view generation level; the notifications are still
    /// written immediately, and are not lost due to generation level suppression. Overflow on the
    /// temporary storage side or overwriting by the same identity is recorded through the shared
    /// count mechanism. The results will be explicitly reported when the panel is consumed next
    /// time, and will not be silently discarded.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn apply_tmux_mutation_feedback(
        &mut self,
        frozen_target: &TmuxTarget,
        identity: TmuxMutationIdentity,
        message: String,
    ) {
        // The status of the hidden panel will be cleared during subsequent target resets. It is
        // recommended to save the changes temporarily before redisplaying them, afin preventing any
        // hints that might not be visible from users from being silently discarded as if they had
        // been displayed.
        if self.active && &self.tmux_target() == frozen_target {
            self.status = Some(message);
            return;
        }
        defer_tmux_feedback(
            &mut self.deferred_tmux_feedback,
            &mut self.deferred_tmux_feedback_losses,
            TmuxMutationFeedback {
                target: frozen_target.clone(),
                identity,
                message,
            },
        );
    }

    /// Let Root reject any exec commands, file-related events, and Compose configuration updates that are delayed due to the panel being hidden.
    ///
    /// @author kongweiguang
    pub(crate) fn container_panel_is_active(&self) -> bool {
        self.active
    }

    /// It freezes the target/context/runtime generation when the container row is created. The old UI listener cannot be bound to a new session.
    ///
    /// @author kongweiguang
    fn container_action_ticket(
        &self,
        target: Option<ContainerTarget>,
    ) -> ContainerPanelActionTicket {
        ContainerPanelActionTicket {
            context: self.container_panel_context.clone(),
            runtime: self.runtime,
            generation: self.container_generation,
            target,
        }
    }

    /// Check the documents again before the event triggers. The Host is limited by current runtime conditions; ContainerInfo can only be used to identify the unique target.
    ///
    /// @author kongweiguang
    fn container_action_ticket_is_current(
        &self,
        ticket: &ContainerPanelActionTicket,
        target: Option<&ContainerTarget>,
    ) -> bool {
        if !self.active
            || self.container_generation != ticket.generation
            || self.runtime != ticket.runtime
            || self.container_panel_context != ticket.context
            || ticket.target.as_ref() != target
        {
            return false;
        }
        match (self.container_panel_context.as_ref(), target) {
            (Some(ContainerPanelContext::Unavailable { .. }), _) => false,
            (Some(context @ ContainerPanelContext::Host { host_id, .. }), Some(target)) => {
                container_panel::host_context_matches_target(
                    context,
                    host_id.as_ref(),
                    self.runtime,
                    target,
                )
            }
            (
                Some(context @ ContainerPanelContext::WorkspaceHost { host_id, .. }),
                Some(target),
            ) => container_panel::host_context_matches_target(
                context,
                Some(host_id),
                self.runtime,
                target,
            ),
            (Some(ContainerPanelContext::ContainerInfo { target: bound, .. }), Some(target)) => {
                bound == target
            }
            (Some(ContainerPanelContext::Host { .. }), None) => true,
            (Some(ContainerPanelContext::WorkspaceHost { .. }), None) => true,
            (Some(ContainerPanelContext::ContainerInfo { .. }), None) => false,
            (None, Some(target)) => {
                self.host_target == target.host_id && self.runtime == target.runtime
            }
            (None, None) => !self.section_selection.is_fixed(),
        }
    }

    /// The Compose YAML preview is a read-only result. It can be updated across tabs on the same host, but write operations still require precise tickets.
    ///
    /// @author kongweiguang
    fn container_read_ticket_is_current(&self, ticket: &ContainerPanelActionTicket) -> bool {
        self.active
            && self.container_generation == ticket.generation
            && self.runtime == ticket.runtime
            && ticket.target.is_none()
            && container_panel::same_read_context_scope(
                self.container_panel_context.as_ref(),
                ticket.context.as_ref(),
            )
    }

    /// The manual refresh of the dedicated panel is controlled through Root live gate. For those dashboards that are not bound to any specific targets, they still use their own explicit targeting mechanisms to determine what to display.
    ///
    /// @author kongweiguang
    fn request_container_panel_refresh(
        &mut self,
        runtime: ContainerRuntime,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        if !self.container_action_ticket_is_current(ticket, None) {
            return;
        }
        match self.container_panel_context.clone() {
            Some(context @ ContainerPanelContext::Host { .. }) => {
                cx.emit(OperationsEvent::ContainerRefreshRequested { context, runtime });
            }
            Some(context @ ContainerPanelContext::WorkspaceHost { .. }) => {
                cx.emit(OperationsEvent::ContainerRefreshRequested { context, runtime });
            }
            Some(ContainerPanelContext::ContainerInfo { target, .. }) => {
                if runtime == target.runtime
                    && let Some(context) = ticket.context.clone()
                {
                    cx.emit(OperationsEvent::ContainerReadRequested {
                        context,
                        target,
                        kind: self.container_info_tab,
                    });
                }
            }
            Some(ContainerPanelContext::Unavailable { .. }) => {}
            None => {
                if self.runtime != runtime {
                    self.select_runtime(runtime, cx);
                } else {
                    self.load_containers(cx);
                }
            }
        }
    }

    /// Only the host is allowed to manage containers within its own host/runtime environment. All writes related to ContainerInfo are rejected at the view layer.
    ///
    /// @author kongweiguang
    fn container_mutation_allowed(&self, target: &ContainerTarget) -> bool {
        if self.containers.phase() != SectionPhase::Ready
            || !self
                .containers
                .data()
                .is_some_and(|rows| rows.iter().any(|row| row.target == *target))
            || self
                .container_mutations
                .blocks_scope(&target.host_id, target.runtime)
        {
            return false;
        }
        match self.container_panel_context.as_ref() {
            Some(context @ ContainerPanelContext::Host { host_id, .. }) => {
                container_panel::host_context_matches_target(
                    context,
                    host_id.as_ref(),
                    self.runtime,
                    target,
                )
            }
            Some(context @ ContainerPanelContext::WorkspaceHost { host_id, .. }) => {
                container_panel::host_context_matches_target(
                    context,
                    Some(host_id),
                    self.runtime,
                    target,
                )
            }
            Some(ContainerPanelContext::Unavailable { .. })
            | Some(ContainerPanelContext::ContainerInfo { .. }) => false,
            None => {
                !self.section_selection.is_fixed()
                    && self.host_target == target.host_id
                    && self.runtime == target.runtime
            }
        }
    }

    /// The entries are checked against the complete Compose identity. Menus with the same name or outdated information cannot be saved in another directory.
    ///
    /// @author kongweiguang
    fn compose_mutation_allowed(&self, target: &ComposeProjectTarget) -> bool {
        self.active
            && self.containers.phase() == SectionPhase::Ready
            && self.host_target == target.host_id
            && self.runtime == target.runtime
            && self
                .compose_projects
                .iter()
                .any(|project| project == target)
            && !self
                .container_mutations
                .blocks_scope(&target.host_id, target.runtime)
            && matches!(
                self.container_panel_context,
                None | Some(ContainerPanelContext::Host { .. })
                    | Some(ContainerPanelContext::WorkspaceHost { .. })
            )
    }

    /// The current host still has unverified writes. Only the refresh entries are retained to restore the system to an operable state.
    ///
    /// @author kongweiguang
    fn container_write_scope_blocked(&self) -> bool {
        self.container_mutations
            .blocks_scope(&self.host_target, self.runtime)
    }

    /// The Host row must contain values within the current list range. ContainerInfo can only refer to containers that are uniquely identified in the context of the current operation.
    ///
    /// @author kongweiguang
    fn container_read_allowed(&self, target: &ContainerTarget) -> bool {
        match self.container_panel_context.as_ref() {
            Some(context @ ContainerPanelContext::Host { host_id, .. }) => {
                container_panel::host_context_matches_target(
                    context,
                    host_id.as_ref(),
                    self.runtime,
                    target,
                ) && self
                    .containers
                    .data()
                    .is_some_and(|rows| rows.iter().any(|row| row.target == *target))
            }
            Some(context @ ContainerPanelContext::WorkspaceHost { host_id, .. }) => {
                container_panel::host_context_matches_target(
                    context,
                    Some(host_id),
                    self.runtime,
                    target,
                ) && self
                    .containers
                    .data()
                    .is_some_and(|rows| rows.iter().any(|row| row.target == *target))
            }
            Some(ContainerPanelContext::ContainerInfo { target: bound, .. }) => bound == target,
            Some(ContainerPanelContext::Unavailable { .. }) => false,
            None => {
                !self.section_selection.is_fixed()
                    && self.host_target == target.host_id
                    && self.runtime == target.runtime
                    && self
                        .containers
                        .data()
                        .is_some_and(|rows| rows.iter().any(|row| row.target == *target))
            }
        }
    }

    /// After the Root completes the check of the live session, the View will verify that the host context has been unlocked before submitting any changes to the lifecycle.
    ///
    /// @author kongweiguang
    pub(crate) fn submit_container_mutation_for_context(
        &mut self,
        context: &ContainerPanelContext,
        request: ContainerMutationRequest,
        cx: &mut Context<Self>,
    ) {
        if !self.active
            || self.container_panel_context.as_ref() != Some(context)
            || !self.container_mutation_allowed(&request.target)
        {
            return;
        }
        self.mutate_container(request, cx);
    }

    /// After the Root completes the checks and confirms that everything is ready, the View will only accept Compose operations within the same context.
    ///
    /// @author kongweiguang
    pub(crate) fn submit_compose_mutation_for_context(
        &mut self,
        context: &ContainerPanelContext,
        target: ComposeProjectTarget,
        action: ComposeAction,
        cx: &mut Context<Self>,
    ) {
        let confirmed_down = action != ComposeAction::Down
            || self.confirmed_compose_down.take().is_some_and(
                |(confirmed_context, confirmed_target)| {
                    confirmed_context == *context && confirmed_target == target
                },
            );
        if !confirmed_down
            || !self.active
            || self.container_panel_context.as_ref() != Some(context)
            || !matches!(
                context,
                ContainerPanelContext::Host { .. } | ContainerPanelContext::WorkspaceHost { .. }
            )
            || self.host_target != target.host_id
            || self.runtime != target.runtime
            || !self.compose_mutation_allowed(&target)
        {
            if self.active && self.container_panel_context.as_ref() == Some(context) {
                self.status = Some(
                    crate::locale::text(
                        "Compose 目标或列表状态已变化，请刷新后重新选择。",
                        "The Compose target or list changed. Refresh and select it again.",
                    )
                    .to_string(),
                );
                cx.notify();
            }
            return;
        }
        self.execute_compose(target, action, cx);
    }

    /// After the Root reads the details and applies the live-context gate, the View still verifies the target and its visibility before invoking the service.
    ///
    /// @author kongweiguang
    pub(crate) fn submit_container_read_for_context(
        &mut self,
        context: &ContainerPanelContext,
        target: ContainerTarget,
        kind: ContainerReadKind,
        cx: &mut Context<Self>,
    ) {
        if !self.active
            || self.container_panel_context.as_ref() != Some(context)
            || !self.container_read_allowed(&target)
        {
            return;
        }
        self.submit_container_read(target, kind, cx);
    }

    /// After passing through the Root live gate, the runtime will be switched and the host list will be read. Old panel events cannot be restarted, and hidden queries cannot be executed.
    ///
    /// @author kongweiguang
    pub(crate) fn submit_container_refresh_for_context(
        &mut self,
        context: &ContainerPanelContext,
        runtime: ContainerRuntime,
        cx: &mut Context<Self>,
    ) {
        let host_id = match self.container_panel_context.as_ref() {
            Some(ContainerPanelContext::Host { host_id, .. }) => host_id.as_ref(),
            Some(ContainerPanelContext::WorkspaceHost { host_id, .. }) => Some(host_id),
            _ => return,
        };
        if !self.active
            || self.container_panel_context.as_ref() != Some(context)
            || host_id != self.host_target.as_ref()
        {
            return;
        }
        if self.runtime != runtime {
            self.reset_container_runtime_state(runtime, cx);
        }
        self.load_containers(cx);
    }

    /// Start exactly one type of reading based on the block selected in the read-only page, without requesting the full list of hosts.
    ///
    /// @author kongweiguang
    pub(super) fn submit_container_read(
        &mut self,
        target: ContainerTarget,
        kind: ContainerReadKind,
        cx: &mut Context<Self>,
    ) {
        if !self.active || !self.container_read_allowed(&target) {
            return;
        }
        if matches!(
            self.container_panel_context,
            Some(ContainerPanelContext::ContainerInfo { .. })
        ) {
            self.container_info_tab = kind;
        }
        match kind {
            ContainerReadKind::Inspect => self.inspect_container(target, cx),
            ContainerReadKind::Stats => self.inspect_container_output(target, false, cx),
            ContainerReadKind::Logs => self.inspect_container_output(target, true, cx),
        }
    }

    /// Project the container panel context onto existing hosts and ToolRail target fields. Do not select additional targets from the left column.
    ///
    /// @author kongweiguang
    fn apply_container_panel_context(&mut self, context: ContainerPanelContext) {
        if let ContainerPanelContext::ContainerInfo { target, .. } = &context {
            self.runtime = target.runtime;
        }
        let host_id = match &context {
            ContainerPanelContext::Unavailable { .. } => None,
            ContainerPanelContext::Host { host_id, .. } => host_id.clone(),
            ContainerPanelContext::WorkspaceHost { host_id, .. } => Some(host_id.clone()),
            ContainerPanelContext::ContainerInfo { target, .. } => target.host_id.clone(),
        };
        self.tool_rail_target = Some(match &context {
            ContainerPanelContext::Unavailable { .. } => ToolRailOperationTarget::Unavailable,
            ContainerPanelContext::Host {
                host_id: Some(host_id),
                ..
            }
            | ContainerPanelContext::WorkspaceHost { host_id, .. }
            | ContainerPanelContext::ContainerInfo {
                target:
                    ContainerTarget {
                        host_id: Some(host_id),
                        ..
                    },
                ..
            } => ToolRailOperationTarget::Ssh {
                host_id: host_id.clone(),
            },
            ContainerPanelContext::Host { host_id: None, .. }
            | ContainerPanelContext::ContainerInfo {
                target: ContainerTarget { host_id: None, .. },
                ..
            } => ToolRailOperationTarget::Local,
        });
        self.host_target = host_id;
    }

    /// The current fixed container tool only refreshes the list of hosts or the details of a single container selected on the details page.
    ///
    /// @author kongweiguang
    fn reload_container_context(&mut self, cx: &mut Context<Self>) {
        match self.container_panel_context.as_ref() {
            Some(ContainerPanelContext::Host { .. }) => self.load_containers(cx),
            Some(ContainerPanelContext::WorkspaceHost { .. }) => self.load_containers(cx),
            Some(ContainerPanelContext::ContainerInfo { target, .. }) => {
                self.submit_container_read(target.clone(), self.container_info_tab, cx);
            }
            Some(ContainerPanelContext::Unavailable { .. }) => {}
            None => self.load_containers(cx),
        }
    }

    /// Set the target explicitly to prevent ToolRail from querying the local machine first before switching to the selected SSH host during panel creation.
    pub fn with_initial_host_target(mut self, host_id: Option<HostId>) -> Self {
        self.host_target = host_id.clone();
        self.server_info_target = host_id.map_or(ServerInfoTarget::Local, |host_id| {
            ServerInfoTarget::Ssh { host_id }
        });
        self
    }

    /// When the ToolRail is mounted for the first time, it retains the target source to prevent initialization of no targets as Local.
    ///
    /// @author kongweiguang
    pub fn with_initial_tool_rail_target(mut self, target: ToolRailOperationTarget) -> Self {
        self.host_target = target.host_id();
        self.server_info_target = self
            .host_target
            .clone()
            .map_or(ServerInfoTarget::Local, |host_id| ServerInfoTarget::Ssh {
                host_id,
            });
        self.tool_rail_target = Some(target);
        self
    }

    /// The first frame of Ports carries a container prompt, and at the same time, the submitted target is marked as unavailable, to prevent the first frame from borrowing the host or selecting the sidebar option.
    ///
    /// @author kongweiguang
    pub(crate) fn with_initial_ports_container_target(
        mut self,
        target: ToolRailOperationTarget,
        container_target: ContainerTarget,
    ) -> Self {
        let target = resolve_ports_panel_target(target, Some(&container_target));
        self.host_target = target.host_id();
        self.server_info_target = self
            .host_target
            .clone()
            .map_or(ServerInfoTarget::Local, |host_id| ServerInfoTarget::Ssh {
                host_id,
            });
        self.tool_rail_target = Some(target);
        self.tool_rail_container_target = Some(container_target);
        self
    }

    /// ToolRail provides width settings based on fixed slots. This operation only adjusts the rendering state, without triggering any actual data reading or task reordering.
    ///
    /// @author kongweiguang
    pub fn set_compact_layout(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact_layout == compact {
            return;
        }
        self.compact_layout = compact;
        cx.notify();
    }

    /// Inject the proxy panel held and subscribed by Root, ensuring that the workspace session binding is not guessed by the operation page.
    pub fn with_proxy_panel(mut self, panel: Entity<proxy_panel::ProxyApplicationPanel>) -> Self {
        self.proxy_panel = Some(panel);
        self
    }

    /// Provides shortcut keys for switching between partitions in the complete workbench. Allows undo the deletion of old rows when leaving the container area.
    ///
    /// @author kongweiguang
    pub fn select_section(&mut self, section: OperationsSection, cx: &mut Context<Self>) {
        if section == OperationsSection::Containers && self.container_panel_context.is_none() {
            return;
        }
        if self.section_selection.select(section) {
            self.scroll_operations_to_top();
            if section != OperationsSection::Containers {
                self.container_delete_confirmation = None;
            }
            self.server.cancel_pending();
            if section == OperationsSection::ServerInfo {
                self.request_immediate_server_sample();
            }
            self.publish_server_monitor_configuration();
            if self.active && self.initialized {
                self.start_visible_services(cx);
                self.reload_non_server(cx);
            } else if !self.section_selection.watches_forwards() {
                self.stop_forward_watch();
            }
            cx.notify();
        }
    }

    /// Cleanup only pauses new samples and cancels those that have not been confirmed. The original
    /// target’s ongoing reads are processed normally, avoiding errors caused by repeated switching
    /// between states. When tmux is in a fixed state or during ongoing reads, focus is restored
    /// without additional refreshes. Changes that have not been checked against the original target
    /// still need to be read.
    ///
    /// @author kongweiguang
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if !active {
            self.container_delete_confirmation = None;
            self.compose_pending_down = None;
            self.compose_pending_context = None;
            self.confirmed_compose_down = None;
            self.forward_pending_delete = None;
            // When hiding, the frame requests for maintaining the fixed data area are immediately stopped; any targets that have not been consumed will be reserved for use during the hiding period.
            self.settle_fixed_data_entrance();
            cx.emit(OperationsEvent::RootConfirmationChanged);
        }
        if active {
            self.request_immediate_server_sample();
            // The receipt for the write operations performed during the hiding period is displayed here. If the same target is redisplayed, no write operation will be performed again.
            self.restore_deferred_tmux_feedback();
            if (self.is_fixed_containers_view() || !self.section_selection.is_fixed())
                && let Some(context) = self.container_panel_context.clone()
            {
                self.restore_deferred_container_feedback(&context);
            }
        }
        self.publish_server_monitor_configuration();
        if !active {
            self.stop_forward_watch();
        } else if self.initialized {
            self.start_visible_services(cx);
            let should_reload_non_server = if self.is_fixed_tmux_view() {
                self.tmux.phase() == state::SectionPhase::NotLoaded
                    || (self.tmux.phase() != state::SectionPhase::Loading
                        && self.dirty_targets.tmux_is_dirty(&self.tmux_target()))
            } else if self.is_fixed_containers_view() {
                self.container_panel_needs_reload_on_activate()
            } else {
                true
            };
            if should_reload_non_server {
                self.reload_non_server(cx);
            }
        }
        cx.notify();
    }

    /// The periodic changes only rearrange the next sampling operation; they do not trigger any
    /// concurrent requests or reconfigure the panel settings. When a continuous failure occurs and
    /// the system pauses, users can resume the process by selecting either the current automatic
    /// cycle or any other cycle. This will immediately restart the sampling process.
    ///
    /// @author kongweiguang
    pub(super) fn set_server_refresh_interval(
        &mut self,
        interval: ServerInfoRefreshInterval,
        cx: &mut Context<Self>,
    ) {
        let resuming_from_failure_pause = interval != ServerInfoRefreshInterval::Manual
            && actions::server_monitor_paused_after_failures(self.server_consecutive_failures);
        if self.server_refresh_interval == interval && !resuming_from_failure_pause {
            return;
        }
        self.server_refresh_interval = interval;
        if interval != ServerInfoRefreshInterval::Manual {
            self.server_consecutive_failures = 0;
            if resuming_from_failure_pause {
                self.request_immediate_server_sample();
            }
        }
        self.publish_server_monitor_configuration();
        if self.active && self.initialized && self.server_section_visible() {
            self.start_server_monitor(cx);
        }
        cx.notify();
    }

    /// The final state of a container may modify the resources within the image. Only the host/runtime at the time of creation is marked; rereading is only performed when the current target matches the original value.
    pub fn mark_container_target_dirty(
        &mut self,
        host_id: Option<HostId>,
        runtime: ContainerRuntime,
        cx: &mut Context<Self>,
    ) {
        self.dirty_targets
            .mark_container_dirty(host_id.clone(), runtime);
        if self.host_target == host_id && self.runtime == runtime {
            self.load_containers(cx);
        } else {
            cx.notify();
        }
    }

    /// The root view explicitly passes in the host; the hidden view only records the target and cancels the old request. After activation, the new target is read again.
    ///
    /// @author kongweiguang
    pub fn set_host_target(&mut self, host_id: Option<HostId>, cx: &mut Context<Self>) {
        self.set_target_context(host_id, None, None, cx);
    }

    /// Determine the target for fixed consumption in the right rail; both Local and Unavailable will no longer be effective even if the host is set to None.
    ///
    /// @author kongweiguang
    pub fn set_tool_rail_target(
        &mut self,
        target: ToolRailOperationTarget,
        cx: &mut Context<Self>,
    ) {
        let host_id = target.host_id();
        self.set_target_context(host_id, Some(target), None, cx);
    }

    /// Generations cover hosts in a container-like manner; updates for the same generation target and prompts are implemented, rejecting late receipts from old objects.
    ///
    /// @author kongweiguang
    pub(crate) fn set_tool_rail_target_with_container_target(
        &mut self,
        target: ToolRailOperationTarget,
        container_target: Option<ContainerTarget>,
        cx: &mut Context<Self>,
    ) {
        let target = resolve_ports_panel_target(target, container_target.as_ref());
        let host_id = target.host_id();
        self.set_target_context(host_id, Some(target), container_target, cx);
    }

    /// Obtain the data status of the right rail for each block; the complete workbench does not incorporate local animations.
    ///
    /// @author kongweiguang
    fn data_entrance(&self, section: OperationsSection) -> &TargetDataEntrance {
        match section {
            OperationsSection::ServerInfo => &self.server_data_entrance,
            OperationsSection::Containers => &self.container_data_entrance,
            OperationsSection::Tmux => &self.tmux_data_entrance,
            OperationsSection::PortForwards => &self.forward_data_entrance,
        }
    }

    /// Only the current fixed generation is allowed to modify its entry status, to prevent other panels from switching the generation level.
    ///
    /// @author kongweiguang
    fn data_entrance_mut(&mut self, section: OperationsSection) -> &mut TargetDataEntrance {
        match section {
            OperationsSection::ServerInfo => &mut self.server_data_entrance,
            OperationsSection::Containers => &mut self.container_data_entrance,
            OperationsSection::Tmux => &mut self.tmux_data_entrance,
            OperationsSection::PortForwards => &mut self.forward_data_entrance,
        }
    }

    /// When the target identity changes significantly, registration is required to enter the game again. However, if the same target switches to another pane or simply refreshes its information, no additional action is necessary.
    ///
    /// Only fixed generations participate; the hidden panels still record the generation, but the
    /// successful results are consumed in a static manner. When re-displayed, animations that span
    /// across hidden periods will not be replaid.
    ///
    /// @author kongweiguang
    fn arm_fixed_data_entrance(
        &mut self,
        section: OperationsSection,
        has_target: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.section_selection.is_fixed() || self.section_selection.active() != section {
            return;
        }
        let allow_motion = motion_allowed(cx.reduce_motion());
        self.data_entrance_mut(section)
            .target_changed(has_target, allow_motion, Instant::now());
    }

    /// The first valid successful result of the current target has been consumed; failures, cancellations, and old generations will not be called.
    ///
    /// Even if the data is successfully hidden during the hiding period, it still needs to be consumed. This helps prevent the existing data from being darkened again after it reappears on the screen.
    ///
    /// @author kongweiguang
    pub(super) fn complete_fixed_data_entrance(
        &mut self,
        section: OperationsSection,
        cx: &mut Context<Self>,
    ) {
        if !self.section_selection.is_fixed() || self.section_selection.active() != section {
            return;
        }
        let entrance = self.data_entrance(section);
        let epoch = entrance.epoch();
        let animate = self.active
            && entrance.awaiting_result()
            && entrance.allows_motion()
            && motion_allowed(cx.reduce_motion());
        self.data_entrance_mut(section)
            .ready(epoch, Instant::now(), animate);
    }

    /// The fixed container only has an replaceable list of data when the host context is provided by Root.
    ///
    /// @author kongweiguang
    fn container_data_entrance_has_target(&self) -> bool {
        match self.container_panel_context.as_ref() {
            Some(ContainerPanelContext::Host { host_id, .. }) => host_id == &self.host_target,
            Some(ContainerPanelContext::WorkspaceHost { host_id, .. }) => {
                Some(host_id) == self.host_target.as_ref()
            }
            Some(
                ContainerPanelContext::ContainerInfo { .. }
                | ContainerPanelContext::Unavailable { .. },
            )
            | None => false,
        }
    }

    /// The container's target identity has changed, and it has been registered for entry. No replay is performed during context switching or normal refreshes within the same host.
    ///
    /// @author kongweiguang
    fn arm_container_data_entrance_if_changed(
        &mut self,
        previous_scope: &(Option<HostId>, ContainerRuntime),
        cx: &mut Context<Self>,
    ) {
        if previous_scope == &(self.host_target.clone(), self.runtime) {
            return;
        }
        self.arm_fixed_data_entrance(
            OperationsSection::Containers,
            self.container_data_entrance_has_target(),
            cx,
        );
    }

    /// The fixed data area returns local transparency based on the current sampling value; the non-fixed workbenches remain fully displayed throughout.
    ///
    /// @author kongweiguang
    pub(super) fn fixed_data_entrance_opacity(&self) -> f32 {
        if !self.section_selection.is_fixed() {
            return 1.0;
        }
        self.data_entrance(self.section_selection.active())
            .opacity(Instant::now())
    }

    /// Only requests for subsequent frames are made when the right rail is currently playing, to avoid unnecessary background polling.
    ///
    /// @author kongweiguang
    pub(super) fn fixed_data_entrance_is_running(&self, now: Instant) -> bool {
        self.section_selection.is_fixed()
            && self
                .data_entrance(self.section_selection.active())
                .is_running(now)
    }

    /// When the animation effect is reduced, the objects immediately take their positions. However, those targets that have not been consumed remain available, waiting to be decided as the first valid candidate.
    ///
    /// @author kongweiguang
    pub(super) fn settle_fixed_data_entrance(&mut self) {
        if self.section_selection.is_fixed() {
            self.data_entrance_mut(self.section_selection.active())
                .settle();
        }
    }

    /// When there are changes in the target source, identity, or container, cancel the immediate intention and reuse the generation process. Reject any old target late receipts.
    ///
    /// @author kongweiguang
    fn set_target_context(
        &mut self,
        host_id: Option<HostId>,
        tool_rail_target: Option<ToolRailOperationTarget>,
        container_target: Option<ContainerTarget>,
        cx: &mut Context<Self>,
    ) {
        if self.host_target == host_id
            && self.tool_rail_target == tool_rail_target
            && self.tool_rail_container_target == container_target
        {
            return;
        }
        // The change in target identity may affect four fixed data regions simultaneously. It is necessary to freeze the old identity first, so that any actual changes can be registered properly.
        let previous_container_scope = (self.host_target.clone(), self.runtime);
        let previous_tmux_target = self.tmux_target();
        let previous_tmux_available = self.tmux_target_available();
        let previous_server_target = self.server_info_target.clone();
        let previous_available = self.operation_target_available();
        let previous_forward_host =
            resolve_forward_add_host(self.tool_rail_target.as_ref(), self.host_target.as_ref());
        self.host_target = host_id;
        self.tool_rail_target = tool_rail_target;
        self.tool_rail_container_target = container_target;
        self.server_info_target =
            self.host_target
                .as_ref()
                .map_or(ServerInfoTarget::Local, |host_id| ServerInfoTarget::Ssh {
                    host_id: host_id.clone(),
                });
        self.server_generation = self.server_generation.wrapping_add(1).max(1);
        self.target_generation = self.target_generation.wrapping_add(1).max(1);
        self.tmux_view_generation = self.tmux_view_generation.wrapping_add(1).max(1);
        self.container_generation = self.container_generation.wrapping_add(1).max(1);
        self.server.reset(self.server_generation);
        self.server_history.clear();
        self.server_consecutive_failures = 0;
        self.containers.reset(self.container_generation);
        self.compose_yaml_origin = state::ComposeYamlOrigin::Overview;
        self.compose_projects.clear();
        self.compose_pending_down = None;
        self.forward_pending_delete = None;
        self.tmux.reset(self.target_generation);
        self.forwards.reset(self.target_generation);
        self.sync_proxy_forward_projection(cx);
        self.clear_target_details();
        let next_tmux_target = self.tmux_target();
        let next_tmux_available = self.tmux_target_available();
        self.dirty_targets.mark_tmux_dirty(next_tmux_target.clone());
        if previous_tmux_target != next_tmux_target
            || previous_tmux_available != next_tmux_available
        {
            self.arm_fixed_data_entrance(OperationsSection::Tmux, next_tmux_available, cx);
        }
        // The complete operation page does not include a subsequent binding setter to clear the
        // status. This can be consumed here. The fixed tmux Root production order will also
        // immediately call the binding setter. If it advances the owner, the status will be cleared
        // first. To avoid consuming and clearing notifications at the same time, the fixed views
        // should be handed over to the binding setter or re-allocated before rendering.
        if !self.is_fixed_tmux_view()
            && (previous_tmux_target != next_tmux_target
                || (!previous_tmux_available && next_tmux_available))
        {
            self.restore_deferred_tmux_feedback();
        }
        let next_available = self.operation_target_available();
        if previous_server_target != self.server_info_target || previous_available != next_available
        {
            self.arm_fixed_data_entrance(OperationsSection::ServerInfo, next_available, cx);
        }
        let next_forward_host =
            resolve_forward_add_host(self.tool_rail_target.as_ref(), self.host_target.as_ref());
        if previous_forward_host != next_forward_host {
            self.arm_fixed_data_entrance(
                OperationsSection::PortForwards,
                next_available && next_forward_host.is_some(),
                cx,
            );
        }
        self.arm_container_data_entrance_if_changed(&previous_container_scope, cx);
        cx.emit(OperationsEvent::RootConfirmationChanged);
        self.publish_server_monitor_configuration();
        if self.active && self.initialized {
            self.start_visible_services(cx);
            self.reload_non_server(cx);
        }
    }

    /// The “None” status in the dashboard still refers to the local machine. The fixed tools can only be read through the explicit pane or using the HostId parameter.
    ///
    /// @author kongweiguang
    pub(super) fn operation_target_available(&self) -> bool {
        self.tool_rail_target
            .as_ref()
            .is_none_or(|target| !matches!(target, ToolRailOperationTarget::Unavailable))
    }

    /// When creating a new SSH forwarding configuration, it is necessary to specify a unique HostId. Any saved definitions will still be associated with the original host.
    ///
    /// @author kongweiguang
    pub(super) fn can_add_forward(&self) -> bool {
        resolve_forward_add_host(self.tool_rail_target.as_ref(), self.host_target.as_ref())
            .is_some()
    }

    /// Form submission only accepts the fixed HostId of the currently opened form. This prevents the use of empty forms or forms that have been closed and are then reused with outdated targets.
    ///
    /// @author kongweiguang
    pub(super) fn can_save_forward(&self) -> bool {
        forward_form_can_save(
            self.inputs
                .as_ref()
                .is_some_and(|inputs| inputs.forward_form_open),
            self.forward_form_host_id().as_ref(),
        )
    }

    /// Return to the page where you can edit the baseline host, or select the host that was captured when the “Add” option was used. This prevents reading the current selection, thereby maintaining the integrity of the form’s functionality.
    ///
    /// @author kongweiguang
    pub(super) fn forward_form_host_id(&self) -> Option<HostId> {
        resolve_forward_form_host(
            self.forward_edit_expected
                .as_ref()
                .map(|definition| &definition.config.host_id),
            self.forward_add_host_expected.as_ref(),
        )
    }

    /// The header of the panel displays the actual target. When there are no available targets, a guide is provided, and the placeholder Local value is not displayed as the result.
    ///
    /// @author kongweiguang
    pub(super) fn tool_rail_target_label(&self) -> String {
        match self.tool_rail_target.as_ref() {
            Some(ToolRailOperationTarget::Unavailable) => crate::locale::text(
                "无目标 · 选择 SSH 主机或恢复当前终端",
                "No target · select an SSH host or restore the current terminal",
            )
            .to_string(),
            Some(ToolRailOperationTarget::Local) => {
                crate::locale::text("本机终端", "Local terminal").to_string()
            }
            Some(ToolRailOperationTarget::Ssh { host_id }) => format!(
                "SSH · {}",
                self.host_display_names
                    .get(host_id)
                    .map(|name| name.to_string())
                    .unwrap_or_else(|| host_id.as_str().to_owned())
            ),
            None => self.host_target.as_ref().map_or_else(
                || crate::locale::text("本机", "Local").to_string(),
                |host_id| format!("SSH · {}", host_id.as_str()),
            ),
        }
    }

    /// Only when the current snapshot is ready can connections be made based on the session ID. When the Root consumer processes events, it is necessary to recheck to prevent outdated events from becoming invalid due to refreshes.
    ///
    /// @author kongweiguang
    pub(crate) fn tmux_session_attach_allowed(
        &self,
        target: &TmuxTarget,
        session_id: &str,
    ) -> bool {
        self.active
            && !self.busy
            && self.tmux_detach_pending.is_none()
            && self.tmux_target_available()
            && target == &self.tmux_target()
            && self.tmux.phase() == state::SectionPhase::Ready
            && self.tmux.data().is_some_and(|snapshot| {
                snapshot.sessions.iter().any(|session| {
                    session.id == session_id && session.target_ref == snapshot.capability.target_ref
                })
            })
    }

    /// The "attach" operation requires both precise pane binding and the same host/profile. The query function cannot replace the writing authorization process.
    ///
    /// @author kongweiguang
    pub(super) fn tmux_attach_ready(&self) -> bool {
        tmux_attach_binding_matches_target(
            self.tmux_attach_binding
                .as_ref()
                .map(|binding| &binding.target),
            &self.tmux_target(),
        )
    }

    /// Receive the name of the current directory from the Root; updating the display name does not trigger any switching or re-establishing of sessions.
    ///
    /// @author kongweiguang
    pub fn set_host_display_names(
        &mut self,
        names: HashMap<HostId, gpui_kit::SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.host_display_names == names {
            return;
        }
        self.host_display_names = names;
        cx.notify();
    }

    /// The host endpoint serves only as a read-only display mechanism. Any updates to the text will not result in the reformation of requests, changes in targets, or overwriting of unsubmitted drafts.
    /// @author kongweiguang
    pub(crate) fn set_host_subtitles(
        &mut self,
        subtitles: HashMap<HostId, gpui_kit::SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.host_subtitles != subtitles {
            self.host_subtitles = subtitles;
            cx.notify();
        }
    }

    /// The current tmux tag is based on the true persistent binding of the focused pane. It does not use the selected row in the panel to represent the connected session.
    /// @author kongweiguang
    pub(crate) fn set_tmux_current_session_id(
        &mut self,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.tmux_current_session_id != session_id {
            self.tmux_current_session_id = session_id;
            cx.notify();
        }
    }

    /// The current tmux name and ID are only permanently bound to the focused pane verified by the
    /// root. The name is used to ensure compatibility with sessions whose IDs change within the
    /// same target, and it does not participate in write operations.
    ///
    /// @author kongweiguang
    pub(crate) fn set_tmux_current_session_name(
        &mut self,
        session_name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.tmux_current_session_name != session_name {
            self.tmux_current_session_name = session_name;
            cx.notify();
        }
    }

    /// Only the running snapshot of the current target is synchronized. The binding of the Root session and the recovery lifecycle of the asynchronous leaf nodes are retained.
    ///
    /// @author kongweiguang
    pub(super) fn sync_proxy_forward_projection(&self, cx: &mut Context<Self>) {
        let Some(panel) = self.proxy_panel.clone() else {
            return;
        };
        let host_id = self.host_target.clone();
        let forwards = self
            .forwards
            .data()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                Some(kerminal_application::operations::PortForwardSnapshot {
                    forward: item.forward.clone(),
                    actual_bind: item.actual_bind.clone()?,
                    proxy_url: item.proxy_url.clone(),
                    proxy_application: item.proxy_application?,
                    failure_code: item.failure_code,
                })
            })
            .collect();
        panel.update(cx, move |panel, cx| {
            panel.set_host_forwards(host_id, forwards, cx);
        });
    }

    /// Changes in the theme only trigger the repaint of the semantic color palette, without affecting the operational goals or the currently executing use cases.
    pub fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        cx.notify();
    }

    /// Receive the pane and owner/generation snapshot from the Root; no meaningless repainting will occur if they are equal.
    pub fn set_tmux_quickref_binding(
        &mut self,
        binding: Option<TmuxQuickrefTerminalBinding>,
        cx: &mut Context<Self>,
    ) {
        if self.tmux_quickref_binding == binding {
            return;
        }
        self.tmux_quickref_binding = binding;
        cx.notify();
    }

    /// The changes in the pane only take effect at the owner level; the session and details are reset only when there are changes or failures in the host/profile targets.
    ///
    /// Different panes on the same SSH host share the tmux server. The loaded list and details can
    /// still be displayed. The view generation must continue to increase, ensuring that the
    /// confirmation, detach, and late mutation receipts of the old pane cannot overwrite the UI of
    /// the new focus. The write operation is still handled by the original worker, and it will not
    /// be canceled or replayed due to the switching of panes. Its feedback is temporarily stored in
    /// the frozen target and supplemented in the final step. It does not disappear along with the
    /// suppressed views.
    ///
    /// @author kongweiguang
    pub fn set_tmux_attach_binding(
        &mut self,
        binding: Option<TmuxAttachTerminalBinding>,
        cx: &mut Context<Self>,
    ) {
        if self.tmux_attach_binding == binding {
            return;
        }
        let current_binding = self.tmux_attach_binding.clone();
        let previous_target = self.tmux_target();
        let previous_available = self.tmux_target_available();
        self.tmux_attach_binding = binding;
        let next_target = self.tmux_target();
        let next_available = self.tmux_target_available();
        let transition = plan_tmux_attach_transition(
            current_binding.as_ref(),
            self.tmux_attach_binding.as_ref(),
            &previous_target,
            &next_target,
            next_available,
            self.tmux.phase(),
            self.active && self.initialized,
        );
        if transition.owner_changed {
            self.tmux_detach_pending = None;
            self.tmux_pending_attach = None;
        }
        if self.is_fixed_tmux_view() && transition.owner_changed {
            self.tmux_view_generation = self.tmux_view_generation.wrapping_add(1).max(1);
            if transition.reset_reads {
                // When the target identity changes or becomes invalid, the old snapshot is no
                // longer relevant for the current query. Increase the generation level and
                // interrupt the details to prevent late acknowledgments from applying old sessions,
                // windows, or captures to the new target.
                self.target_generation = self.target_generation.wrapping_add(1).max(1);
                self.tmux.reset(self.target_generation);
                // The new target remains unverified until it is read for the first time. When leaving the old target, there is no need to retain any historical data related to “dirty” states.
                self.dirty_targets.mark_tmux_dirty(next_target.clone());
                self.tmux_details.cancel_pending_reads();
                let generation = self.tmux_details.generation.wrapping_add(1).max(1);
                self.tmux_details = TmuxDetailState {
                    generation,
                    ..TmuxDetailState::default()
                };
                self.clear_expanded_tmux_sessions();
            }
            self.clear_tmux_dialog();
            self.status = None;
            self.status_is_success = false;
            cx.emit(OperationsEvent::RootConfirmationChanged);
            // The availability recovery (for example, changing the target Local from unavailable to
            // ready) does not reset the read status. However, the old state was previously
            // considered “target unavailable”. Therefore, the first successful new result should
            // still be treated as a content replacement. The initial mount is absorbed by the
            // uninitialized baseline of the system itself. Regular refreshes with the same pane do
            // not affect this process.
            if previous_target != next_target || previous_available != next_available {
                self.arm_fixed_data_entrance(OperationsSection::Tmux, next_available, cx);
            }
            // After returning to the original target or switching to another target, attempt to
            // send another request to write the acknowledgment message that was received during the
            // exit/hide period. This action occurs after the status is cleared, ensuring that the
            // order of two-step operations does not cause the recently restored messages to be
            // overwritten. The restoration process is skipped during hiding, and can be processed
            // again when the object is displayed again.
            self.restore_deferred_tmux_feedback();
            if transition.load_sessions {
                self.load_tmux(cx);
            }
        }
        cx.notify();
    }

    /// The tmux is fixed to only serve the currently focused Ready local/SSH pane; the complete operation page still uses explicit targets.
    ///
    /// @author kongweiguang
    pub(super) fn tmux_target_available(&self) -> bool {
        if !self.is_fixed_tmux_view() {
            return true;
        }
        match self.tool_rail_target.as_ref() {
            Some(ToolRailOperationTarget::Ssh { host_id }) => {
                self.tmux_target().validate().is_ok()
                    && self.tmux_target().host_id.as_ref() == Some(host_id)
            }
            Some(ToolRailOperationTarget::Local) => self.tmux_attach_ready(),
            Some(ToolRailOperationTarget::Unavailable) | None => false,
        }
    }

    /// Determine whether the instance only displays the fixed toolbar panel of tmux, to avoid changing the explicit target semantics of the full operation page.
    ///
    /// @author kongweiguang
    fn is_fixed_tmux_view(&self) -> bool {
        self.section_selection.is_fixed()
            && self.section_selection.active() == OperationsSection::Tmux
    }

    /// Determine whether the instance only displays the fixed toolbar panel managed by the container.
    ///
    /// @author kongweiguang
    fn is_fixed_containers_view(&self) -> bool {
        self.section_selection.is_fixed()
            && self.section_selection.active() == OperationsSection::Containers
    }

    /// When the fixed container panel is redrawn, the pull operation is only initiated when it has
    /// not yet been loaded, needs to be checked for writes, or has dirty markers. This prevents all
    /// buttons from flashing and being disabled every time the right rail is switched on.
    ///
    /// @author kongweiguang
    fn container_panel_needs_reload_on_activate(&self) -> bool {
        match self.container_panel_context.as_ref() {
            Some(ContainerPanelContext::ContainerInfo { .. }) => match self.container_info_tab {
                ContainerReadKind::Inspect => {
                    self.container_inspect.phase() == DetailReadPhase::Idle
                }
                ContainerReadKind::Stats | ContainerReadKind::Logs => {
                    self.container_output.phase() == DetailReadPhase::Idle
                }
            },
            Some(ContainerPanelContext::Unavailable { .. }) => false,
            _ => should_reload_containers_on_activate(
                self.containers.phase(),
                self.container_mutations
                    .needs_refresh(&self.host_target, self.runtime),
                self.dirty_targets
                    .container_is_dirty(&self.host_target, self.runtime),
            ),
        }
    }

    /// The fixed panel only refreshes its cancelable sections; the entire dashboard refreshes all capabilities simultaneously without any overlapping.
    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        match self.section_selection.refresh_scope() {
            Some(OperationsSection::ServerInfo) => self.load_server(cx),
            Some(OperationsSection::Containers) => self.reload_container_context(cx),
            Some(OperationsSection::Tmux) => self.load_tmux(cx),
            Some(OperationsSection::PortForwards) => self.load_forwards(cx),
            None => {
                self.load_server(cx);
                self.load_containers(cx);
                self.load_tmux(cx);
                self.load_forwards(cx);
            }
        }
    }

    /// When it is activated or redisplayed, only the reading of the current partition and any applicable state subscriptions will be enabled.
    fn start_visible_services(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        if self.server_section_visible() {
            self.start_server_monitor(cx);
        }
        if self.section_selection.watches_forwards() {
            self.start_forward_watch(cx);
        } else {
            self.stop_forward_watch();
        }
    }

    /// Changes to sampling settings trigger a unique driver notification, preventing the need to start new polling tasks every time the cycle is changed.
    fn publish_server_monitor_configuration(&mut self) {
        self.server_monitor_revision = self.server_monitor_revision.wrapping_add(1).max(1);
        self.server_monitor_wake.cancel();
        self.server_monitor_wake = CancellationToken::new();
    }

    /// The recording must capture the state boundaries at the earliest possible moment. Even if the driver is busy, any hidden states during this process should still be captured.
    fn request_immediate_server_sample(&mut self) {
        self.server_monitor_immediate_revision = self
            .server_monitor_immediate_revision
            .wrapping_add(1)
            .max(1);
    }

    /// After the manual refresh is completed, the background timer for updating data is reset accordingly. This prevents any conflicts with the periodic tick cycles that occur right after the manual refresh.
    ///
    /// @author kongweiguang
    pub(super) fn notify_server_manual_refresh_completed(&mut self) {
        self.server_monitor_manual_refresh_revision = self
            .server_monitor_manual_refresh_revision
            .wrapping_add(1)
            .max(1);
        self.publish_server_monitor_configuration();
    }

    /// When the dashboard leaves the server partition, data collection will be paused. The fixed panel will always display information related to the current server partition.
    fn server_section_visible(&self) -> bool {
        self.operation_target_available()
            && self.section_selection.active() == OperationsSection::ServerInfo
    }

    /// Set the atomic snapshot and corresponding wake-up tokens to avoid missing the wake-up process because the driver only subscribes to new tokens after the configuration changes.
    fn server_monitor_configuration(&self) -> ServerMonitorConfiguration {
        ServerMonitorConfiguration {
            revision: self.server_monitor_revision,
            server_generation: self.server_generation,
            immediate_revision: self.server_monitor_immediate_revision,
            manual_refresh_revision: self.server_monitor_manual_refresh_revision,
            consecutive_failures: self.server_consecutive_failures,
            panel_active: self.active,
            server_section_visible: self.server_section_visible(),
            interval: self.server_refresh_interval,
            wake: self.server_monitor_wake.clone(),
        }
    }

    /// Automatic sampling is only responsible for server blocks. Other capabilities continue to use their own target generations and request states.
    fn reload_non_server(&mut self, cx: &mut Context<Self>) {
        match self.section_selection.refresh_scope() {
            Some(OperationsSection::ServerInfo) => {}
            Some(OperationsSection::Containers) => self.reload_container_context(cx),
            Some(OperationsSection::Tmux) => self.load_tmux(cx),
            Some(OperationsSection::PortForwards) => self.load_forwards(cx),
            None => {
                self.load_containers(cx);
                self.load_tmux(cx);
                self.load_forwards(cx);
            }
        }
    }

    /// When the host or runtime changes, both old details and the attach intent are released simultaneously to prevent any subsequent actions being taken on expired targets.
    ///
    /// @author kongweiguang
    fn clear_target_details(&mut self) {
        self.tmux_detach_pending = None;
        self.tmux_pending_attach = None;
        self.tmux_details.cancel_pending_reads();
        self.clear_expanded_tmux_sessions();
        self.container_inspect_request.cancel_pending();
        self.container_output_request.cancel_pending();
        self.container_inspect.reset();
        self.container_output.reset();
        self.container_delete_confirmation = None;
        self.container_output_target_label = None;
        self.status = None;
        self.status_is_success = false;
        let generation = self.tmux_details.generation.wrapping_add(1).max(1);
        self.tmux_details = TmuxDetailState {
            generation,
            ..TmuxDetailState::default()
        };
        self.clear_tmux_dialog();
    }

    /// When the panel is destroyed, the reading of tickets is canceled. Ordinary hidden requests are retained, and changes in targets result in the rejection of old results by each generation.
    ///
    /// @author kongweiguang
    fn cancel_panel_requests(&mut self) {
        self.server.cancel_pending();
        self.containers.cancel_pending();
        self.tmux.cancel_pending();
        self.forwards.cancel_pending();
        if self.container_inspect.phase() == DetailReadPhase::Loading {
            self.container_inspect_request.cancel_pending();
            self.container_inspect.cancel(
                crate::locale::text(
                    "容器详情读取已取消，可再次点击“概览”重试。",
                    "Container details cancelled; click “Overview” to retry.",
                )
                .to_string(),
            );
        }
        if self.container_output.phase() == DetailReadPhase::Loading {
            self.container_output_request.cancel_pending();
            self.container_output.cancel(
                crate::locale::text(
                    "容器输出读取已取消，可再次点击日志或资源按钮重试。",
                    "Container output cancelled; click Logs or Resources to retry.",
                )
                .to_string(),
            );
        }
        self.tmux_details.cancel_pending_reads();
    }
}

impl Drop for OperationsView {
    /// When the page is destroyed, cancels the driver, block reading, and long-term subscriptions; the shared executor continues to handle the cleanup tasks.
    fn drop(&mut self) {
        self.cancel_panel_requests();
        self.server_monitor_cancellation.cancel();
        self.server_monitor_wake.cancel();
        self.forward_watch_cancellation.cancel();
        if let Some(cancellation) = self.mutation_cancellation.take() {
            cancellation.cancel();
        }
        if let Some(cancellation) = self.tmux_details.cancellation.take() {
            cancellation.cancel();
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/operations_tmux_binding.rs"]
mod tmux_binding_tests;
