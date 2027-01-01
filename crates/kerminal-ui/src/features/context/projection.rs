//! The type of security display in the Context Inspector is associated with the rules defined by the Agent.
//!
//! @author kongweiguang

use std::fmt;

use kerminal_application::{
    agents::AgentSessionView,
    sessions::{CommandBlockSnapshot, CommandBlockState, CommandBlockText},
};

use crate::terminal_canvas::{
    TerminalLinkCandidateId, TerminalLinkSnapshot, TerminalLinkSnapshotIdentity, TerminalLinkSource,
};
use kerminal_domain::{
    agents::{AgentSessionStatus, AgentTargetLiveStatus},
    identity::{AgentSessionId, HostId, PaneId, SessionId, TabId},
    sessions::SessionLifecycle,
};

/// The merge status of the snapshot and the actual pane in operation; damaged/missing entries will not be interpreted as successful.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextProjectionStatus {
    NoWorkspace,
    Restoring,
    Ready,
    Partial,
    Unavailable,
}

/// The connection target type is an allowlist enumeration. This prevents commands, environment variables, or error messages from being mistaken for security metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextConnectionKind {
    Terminal,
    Local,
    Ssh,
    Rdp,
    Telnet,
    Serial,
    Container,
    FileWorkspace,
    Unsupported,
}

/// The target connection status only describes the resource’s lifecycle, without providing any information regarding infrastructure errors or user terminal outputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextConnectionStatus {
    Ready,
    Starting,
    Restoring,
    Closing,
    Failed,
    Offline,
}

/// Tab summary that can be navigated via ToolRail; does not copy the file content or the original JSON of unknown workspaces.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextTabSummary {
    pub tab_id: TabId,
    pub title: String,
    pub kind: ContextConnectionKind,
    pub machine_id: Option<String>,
    pub active: bool,
}

/// The RDP information comes solely from the active content entities. It does not contain any local paths to credentials, images, or shared directories.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ContextRdpProjection {
    pub(crate) host_id: HostId,
    pub(crate) host_name: String,
    pub(crate) endpoint: Option<String>,
    pub(crate) phase: crate::features::rdp::view::RdpViewPhase,
    pub(crate) resolution: Option<(u16, u16)>,
    pub(crate) rtt_ms: Option<u32>,
    pub(crate) cert_sha256: Option<String>,
    pub(crate) cert_subject: Option<String>,
    pub(crate) clipboard_ready: bool,
    pub(crate) shared_folder_names: Vec<String>,
}

/// Summary of the target object involved in the current activity. Does not include commands, authentication information, or raw configurations that cannot be verified.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextTargetSummary {
    pub kind: ContextConnectionKind,
    pub label: String,
    pub host_id: Option<HostId>,
    pub container_id: Option<String>,
    pub reference: Option<String>,
    pub(crate) rdp: Option<ContextRdpProjection>,
}

/// The source of the path and its credibility are displayed separately, thereby avoiding the situation where the saved CWD value is used as the current shell’s real-time directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextLocationSource {
    LiveShellIntegration,
    PersistedCurrentDirectory,
    ConfiguredStartDirectory,
    WorkspaceFile,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextLocationConfidence {
    High,
    Medium,
    Low,
    Unknown,
}

/// The location column only displays valid, known paths. If there is no real-time source, it indicates that the path comes from persistent state or startup configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextLocationSummary {
    pub path: Option<String>,
    pub source: ContextLocationSource,
    pub confidence: ContextLocationConfidence,
}

/// The security summary of the focus pane; does not contain environment variables, commands, terminal snapshots, or transport credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextPaneSummary {
    pub pane_id: PaneId,
    pub tab_id: TabId,
    pub session_id: Option<SessionId>,
    pub title: String,
    pub kind: ContextConnectionKind,
    pub host_id: Option<HostId>,
    pub target_ref: Option<String>,
    pub status: ContextConnectionStatus,
    pub cwd: Option<String>,
    pub shell: Option<String>,
    pub columns: u16,
    pub rows: u16,
}

/// The number of resources in the running state of the workspace comes only from the actual Root pane/tab mapping, and is not derived from the snapshot text.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContextRuntimeSummary {
    pub tab_count: usize,
    pub pane_count: usize,
    pub ready_pane_count: usize,
    pub pending_pane_count: usize,
    pub failed_pane_count: usize,
    pub latency_ms: Option<u64>,
    pub tmux_attached: Option<bool>,
}

/// It is marked by Root as to whether each source has been actually accessed. Results that have not yet been collected are denoted differently from those that have been successfully retrieved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextSourceStatus {
    Available,
    Loading,
    Stale,
    Unavailable,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextSourceSummary {
    pub source: String,
    pub status: ContextSourceStatus,
    pub updated_at: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextDiagnosticSeverity {
    Info,
    Warning,
    Error,
}

/// The diagnosis consists solely of security classifications and fixed instructions. Passing through infrastructure errors or terminal text is prohibited.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextDiagnosticSummary {
    pub id: String,
    pub code: String,
    pub summary: String,
    pub severity: ContextDiagnosticSeverity,
}

/// It is necessary to distinguish between two states of indexes: “actually empty” and “source not yet connected”. This helps prevent the display of fake empty lists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContextArtifactIndexState {
    Available,
    Partial,
    Loading,
    Stale,
    NotConnected,
    Unavailable,
}

/// Discoverable items that can be safely displayed only retain the allowlist category, title, and time. The text, prompt, or output segments are not saved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextArtifactSummary {
    pub category: ContextArtifactCategory,
    pub title: String,
    pub observed_at: Option<String>,
}

/// The Context only displays a limited number of findings that are recorded by trusted shell integration events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextArtifactCategory {
    Link,
    Command,
}

/// The data and source status of the Artifact index are represented independently. When the value is “Unavailable”, all entries must be empty.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextArtifactIndex {
    pub state: ContextArtifactIndexState,
    pub entries: Vec<ContextArtifactSummary>,
}

impl ContextArtifactIndex {
    /// When there is no valid security index producer available, it is explicitly marked as “unconnected”. In other words, such producers are not considered as having any items found.
    pub fn not_connected() -> Self {
        Self {
            state: ContextArtifactIndexState::NotConnected,
            entries: Vec::new(),
        }
    }
}

/// The links that can be displayed only retain the security tags and candidate IDs within the snapshot that cannot be guessed from the URI.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ContextTerminalLinkSummary {
    pub(crate) id: TerminalLinkCandidateId,
    pub(crate) source: TerminalLinkSource,
    pub(crate) label: std::sync::Arc<str>,
}

/// The link cache separates identities from visible states. Old candidates can be displayed as disabled, but cannot be opened across snapshots.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ContextTerminalLinkIndex {
    pub(crate) state: ContextArtifactIndexState,
    pub(crate) identity: Option<TerminalLinkSnapshotIdentity>,
    pub(crate) entries: Vec<ContextTerminalLinkSummary>,
}

impl fmt::Debug for ContextTerminalLinkIndex {
    /// The snapshot identity includes the session owner; the diagnosis only outputs the source status and the number of items, without revealing any binding or candidate information.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ContextTerminalLinkIndex")
            .field("state", &self.state)
            .field("has_identity", &self.identity.is_some())
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

impl ContextTerminalLinkIndex {
    /// When there is no actual connection to the producer, it should be explicitly indicated as not connected. It’s not possible to present an empty result after scanning, as that would be incorrect.
    pub(crate) fn not_connected() -> Self {
        Self {
            state: ContextArtifactIndexState::NotConnected,
            identity: None,
            entries: Vec::new(),
        }
    }

    /// When the current pane already has a readable viewport, and the index has not been committed yet, the loading status will be displayed.
    pub(crate) fn loading() -> Self {
        Self {
            state: ContextArtifactIndexState::Loading,
            identity: None,
            entries: Vec::new(),
        }
    }

    /// When the terminal target is still unreadable, clearly indicate that the link index is unavailable.
    pub(crate) fn unavailable() -> Self {
        Self {
            state: ContextArtifactIndexState::Unavailable,
            identity: None,
            entries: Vec::new(),
        }
    }

    /// Only those shared scanners that have been verified are considered as candidates for mapping. The URI addresses remain in the root cache, while the context information includes only the candidate ID and security tags.
    ///
    /// @author kongweiguang
    pub(crate) fn from_snapshot(snapshot: &TerminalLinkSnapshot, is_current: bool) -> Self {
        Self {
            state: terminal_link_state(is_current, snapshot.partial),
            identity: Some(snapshot.identity.clone()),
            entries: snapshot
                .candidates
                .iter()
                .map(|candidate| ContextTerminalLinkSummary {
                    id: candidate.id(),
                    source: candidate.source(),
                    label: std::sync::Arc::from(candidate.label()),
                })
                .collect(),
        }
    }
}

/// The expired status is given priority over partial scans, to avoid reporting old links as still valid and clickable.
///
/// @author kongweiguang
pub(super) fn terminal_link_state(is_current: bool, is_partial: bool) -> ContextArtifactIndexState {
    if !is_current {
        ContextArtifactIndexState::Stale
    } else if is_partial {
        ContextArtifactIndexState::Partial
    } else {
        ContextArtifactIndexState::Available
    }
}

/// The link can only be opened when the session owner/generation, snapshot revision, and viewport are all exactly the same.
///
/// @author kongweiguang
pub(crate) fn terminal_link_identity_matches(
    identity: &TerminalLinkSnapshotIdentity,
    current_binding: &kerminal_application::sessions::UiSessionBinding,
    current_session_id: &SessionId,
    current_revision: u64,
    current_scrollback_offset: usize,
    current_size: kerminal_domain::sessions::TerminalSize,
) -> bool {
    &identity.binding == current_binding
        && identity.binding.session_id.as_str() == current_session_id.as_str()
        && identity.revision == current_revision
        && identity.scrollback_offset == current_scrollback_offset
        && identity.size == current_size
}

/// The OSC 133 snapshot only exposes the number of bounded blocks, completion status, and exit code. The actual content of the trusted command is not displayed in the Context.
///
/// @author kongweiguang
pub(super) fn command_block_artifact_index(
    snapshot: &CommandBlockSnapshot,
) -> ContextArtifactIndex {
    let entries = snapshot
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let text_status = match &block.command {
                CommandBlockText::Known(_) => "正文已过滤",
                CommandBlockText::Unknown(_) => "正文不可用",
            };
            let state_status = match block.state {
                CommandBlockState::Running => "运行中".to_owned(),
                CommandBlockState::Finished {
                    exit_code: Some(code),
                } => format!("退出码 {code}"),
                CommandBlockState::Finished { exit_code: None } => "已结束".to_owned(),
                CommandBlockState::Unknown(_) => "结果未知".to_owned(),
            };
            ContextArtifactSummary {
                category: ContextArtifactCategory::Command,
                title: format!("命令块 {} · {text_status} · {state_status}", index + 1),
                observed_at: None,
            }
        })
        .collect();
    ContextArtifactIndex {
        state: ContextArtifactIndexState::Partial,
        entries,
    }
}

/// Root refers to the read-only workspace context projected based on the actual pane/tab/target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ContextWorkspaceProjection {
    pub(crate) status: ContextProjectionStatus,
    pub(crate) subject_title: String,
    pub(crate) machine_id: Option<String>,
    pub(crate) selected_host_id: Option<HostId>,
    pub(crate) tabs: Vec<ContextTabSummary>,
    pub(crate) active_tab_id: Option<TabId>,
    pub(crate) active_target: Option<ContextTargetSummary>,
    pub(crate) location: ContextLocationSummary,
    pub(crate) active_pane: Option<ContextPaneSummary>,
    pub(crate) runtime: ContextRuntimeSummary,
    pub(crate) sources: Vec<ContextSourceSummary>,
    pub(crate) diagnostics: Vec<ContextDiagnosticSummary>,
    pub(crate) terminal_links: ContextTerminalLinkIndex,
}

impl ContextWorkspaceProjection {
    /// When there is no available workspace to read from, it indicates that the workspace is clearly unavailable, rather than creating a successful empty snapshot with no changes.
    pub(crate) fn unavailable() -> Self {
        Self {
            status: ContextProjectionStatus::NoWorkspace,
            subject_title: "当前工作区".to_owned(),
            machine_id: None,
            selected_host_id: None,
            tabs: Vec::new(),
            active_tab_id: None,
            active_target: None,
            location: ContextLocationSummary {
                path: None,
                source: ContextLocationSource::Unavailable,
                confidence: ContextLocationConfidence::Unknown,
            },
            active_pane: None,
            runtime: ContextRuntimeSummary::default(),
            sources: vec![ContextSourceSummary {
                source: "工作区".to_owned(),
                status: ContextSourceStatus::Unavailable,
                updated_at: None,
            }],
            diagnostics: Vec::new(),
            terminal_links: ContextTerminalLinkIndex::not_connected(),
        }
    }
}

/// The agent's lifecycle only displays the security status of the agent, without revealing any details about the startup commands, launch arguments, or working directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextAgentLifecycle {
    Running,
    ReadyToResume,
    Exited,
    Stale,
    RecoveryPending,
    Archived,
}

/// It shows the precise binding relationship between the Agent and the current pane. The “StaleTarget” status indicates that the current pane cannot replace the old target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextAgentAssociation {
    Bound,
    StaleTarget,
    ClosedTarget,
}

/// Agent security summary associated with the current workspace target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextAgentSummary {
    pub agent_session_id: AgentSessionId,
    pub title: String,
    pub provider: String,
    pub lifecycle: ContextAgentLifecycle,
    pub association: ContextAgentAssociation,
    pub updated_at: String,
}

/// It only matches based on the current pane’s active session or stale bindings within the same pane/tab. No other targets are considered.
pub(crate) fn associated_agent_summaries(
    projection: &ContextWorkspaceProjection,
    views: &[AgentSessionView],
) -> Vec<ContextAgentSummary> {
    let Some(pane) = projection.active_pane.as_ref() else {
        return Vec::new();
    };

    let mut matches = views
        .iter()
        .filter(|view| view.session.status != AgentSessionStatus::Archived)
        .filter_map(|view| {
            let binding = view.session.target.as_ref()?;
            let association = match binding.live_status {
                AgentTargetLiveStatus::Ready
                    if pane.session_id.is_some()
                        && binding.terminal_session_id.as_ref() == pane.session_id.as_ref()
                        && binding
                            .pane_id
                            .as_ref()
                            .is_none_or(|id| id == &pane.pane_id)
                        && binding.tab_id.as_ref().is_none_or(|id| id == &pane.tab_id) =>
                {
                    ContextAgentAssociation::Bound
                }
                AgentTargetLiveStatus::Stale
                    if binding.pane_id.as_ref() == Some(&pane.pane_id)
                        && binding.tab_id.as_ref() == Some(&pane.tab_id)
                        && binding
                            .target_kind
                            .as_deref()
                            .is_none_or(|kind| kind == connection_kind_key(pane.kind))
                        && binding.target_ref.as_deref().is_none_or(|target_ref| {
                            pane.target_ref.as_deref() == Some(target_ref)
                        }) =>
                {
                    ContextAgentAssociation::StaleTarget
                }
                AgentTargetLiveStatus::Closed
                    if binding.pane_id.as_ref() == Some(&pane.pane_id)
                        && binding.tab_id.as_ref() == Some(&pane.tab_id) =>
                {
                    ContextAgentAssociation::ClosedTarget
                }
                AgentTargetLiveStatus::Unbound
                | AgentTargetLiveStatus::Ready
                | AgentTargetLiveStatus::Stale
                | AgentTargetLiveStatus::Closed => return None,
            };

            Some(ContextAgentSummary {
                agent_session_id: view.session.agent_session_id.clone(),
                title: safe_context_text(&view.session.title),
                provider: view.session.agent_id.as_str().to_owned(),
                lifecycle: agent_lifecycle(view),
                association,
                updated_at: safe_context_text(&view.session.updated_at),
            })
        })
        .collect::<Vec<_>>();

    matches.sort_by(|left, right| {
        association_rank(right.association)
            .cmp(&association_rank(left.association))
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.agent_session_id.cmp(&right.agent_session_id))
    });
    matches
}

/// The title of the agent comes from the session file that can be written by users. After removing control characters and shortening the length, it can then be displayed in the native UI.
pub(super) fn safe_context_text(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(256)
        .collect()
}

/// The domain lifecycle is represented using Inspector semantics. There is no need to use Terminal Presence to determine whether the recovery was successful.
pub(super) fn agent_lifecycle(view: &AgentSessionView) -> ContextAgentLifecycle {
    if view.session.status == AgentSessionStatus::Archived {
        return ContextAgentLifecycle::Archived;
    }
    if view.resume_recovery.is_some() {
        return ContextAgentLifecycle::RecoveryPending;
    }
    if view.session.status == AgentSessionStatus::Stale {
        return ContextAgentLifecycle::Stale;
    }
    match view.terminal.as_ref().map(|terminal| terminal.lifecycle) {
        Some(SessionLifecycle::Running | SessionLifecycle::Starting) => {
            ContextAgentLifecycle::Running
        }
        Some(SessionLifecycle::Exited | SessionLifecycle::Closed | SessionLifecycle::Failed)
        | Some(SessionLifecycle::Closing) => ContextAgentLifecycle::Exited,
        None => ContextAgentLifecycle::ReadyToResume,
    }
}

/// The sorting priority only affects the display of summaries, and has no impact on target selection or changes to the agent’s lifecycle.
fn association_rank(association: ContextAgentAssociation) -> u8 {
    match association {
        ContextAgentAssociation::Bound => 3,
        ContextAgentAssociation::StaleTarget => 2,
        ContextAgentAssociation::ClosedTarget => 1,
    }
}

/// When establishing a persistent binding between targetKind, use the stable old wire tag. Do not serialize domain enumerations.
fn connection_kind_key(kind: ContextConnectionKind) -> &'static str {
    match kind {
        ContextConnectionKind::Terminal => "terminal",
        ContextConnectionKind::Local => "local",
        ContextConnectionKind::Ssh => "ssh",
        ContextConnectionKind::Rdp => "rdp",
        ContextConnectionKind::Telnet => "telnet",
        ContextConnectionKind::Serial => "serial",
        ContextConnectionKind::Container => "container",
        ContextConnectionKind::FileWorkspace => "fileWorkspace",
        ContextConnectionKind::Unsupported => "unsupported",
    }
}

/// After clicking, the Root will navigate to the stable workspace identity. No calls or target bindings are performed through the panel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContextNavigationTarget {
    Host(HostId),
    Tab(TabId),
    Pane(PaneId),
    Agent(AgentSessionId),
}
