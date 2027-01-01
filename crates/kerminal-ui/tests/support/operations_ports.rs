//! Local port assembly for the pinned tmux setter regression.
//!
//! All ports explicitly reject real commands, SSH, sessions or forwarding resources; tests verify
//! interface side effects only through real `OperationsService` assembly and `OperationsView` state assertions.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        ConnectionIntent, RemoteConnectionLease, RemoteConnectionService,
        management::{
            HostDocumentRevision, HostDraft, HostGroupDeletionReceipt, HostGroupDraft,
            HostGroupSnapshot, HostManagementRepository, HostManagementService, ManagedHost,
        },
    },
    operations::{
        CommandExecutionLimits, CommandExecutionResult, CommandExecutionTarget, CommandInvocation,
        ContainerStageCleanupCapability, ContainerStageCleanupRequest, OperationsCommandExecutor,
        OperationsCommandStream, OperationsService, PortForwardRuntime, PortForwardRuntimeHandle,
        ServerInfoCollector, ServerInfoTier,
    },
    preferences::{ProfileDraft, ProfileRepository, ProfileRevision, VersionedProfile},
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionDeadline, SessionFilter,
        SessionRuntimeMetadata, SessionService, SessionSubscription, ShellCommandOutcome,
        ShellCommandRequest, TerminalCommandContext, TerminalInputEvent, TerminalPalette,
        TerminalSearchRequest, TerminalSearchResult, TerminalSelection, UiCommandLineRequest,
        UiSessionBinding,
    },
};
use kerminal_domain::{
    identity::{HostId, SessionId},
    operations::{PortForwardConfig, ServerInfoSnapshot, ServerInfoTarget},
    preferences::{ConfigRevision, TerminalProfile},
    sessions::{SessionInfo, TerminalSize},
};
use tokio_util::sync::CancellationToken;

// Local host snapshots are built on the test side and handed to the in-memory directory; re-exporting avoids tests writing another path dependency.
pub(super) use kerminal_application::connections::management::ManagedLocalHost;

/// Assemble the real use-case service but replace all I/O ports with explicit failures, so tests never touch SSH/tmux.
pub(super) fn operations_service() -> Arc<OperationsService> {
    operations_service_with_commands(Arc::new(RejectingExecutor))
}

/// Allow tests to replace only the tmux command port while other I/O still fails explicitly, ensuring async regressions go through the real use-case service.
///
/// @author kongweiguang
pub(super) fn operations_service_with_commands(
    commands: Arc<dyn OperationsCommandExecutor>,
) -> Arc<OperationsService> {
    let service = OperationsService::new(
        commands,
        Arc::new(UnusedSessions),
        Arc::new(NoRemote),
        Arc::new(NoProfiles),
        Arc::new(NoServerInfo),
        Arc::new(NoForwards),
    );
    Arc::new(service)
}

/// Assemble the real use-case service with an in-memory local-host directory; local profile targets must be resolved
/// through the production `HostManagementService::local_session_target`, not smuggled past with empty directories or fake profile IDs.
///
/// The directory registers only local hosts explicitly given by the caller; other read/write ports keep failing explicitly,
/// preventing tests from starting real shells, SSH or disk configuration.
///
/// @author kongweiguang
pub(super) fn operations_service_with_local_hosts(
    commands: Arc<dyn OperationsCommandExecutor>,
    local_hosts: Vec<ManagedLocalHost>,
) -> Arc<OperationsService> {
    let hosts = HostManagementService::new(Arc::new(MemoryLocalHosts { local_hosts }));
    let service = OperationsService::new(
        commands,
        Arc::new(UnusedSessions),
        Arc::new(NoRemote),
        Arc::new(NoProfiles),
        Arc::new(NoServerInfo),
        Arc::new(NoForwards),
    )
    .with_local_host_service(hosts);
    Arc::new(service)
}

/// Store only local hosts explicitly registered by the test; remote host directories, groups and all writes fail outright,
/// preventing local-profile regressions from casually touching the real config directory or bypassing resolution via default templates.
///
/// @author kongweiguang
struct MemoryLocalHosts {
    local_hosts: Vec<ManagedLocalHost>,
}

#[async_trait]
impl HostManagementRepository for MemoryLocalHosts {
    /// Local tmux reads only query the directory and never request the write gate.
    async fn ensure_host_writable(&self) -> AppResult<()> {
        unavailable()
    }

    /// The remote host directory stays empty so local regressions never stray into the SSH path.
    async fn list_hosts(&self) -> AppResult<std::sync::Arc<[ManagedHost]>> {
        Ok(std::sync::Arc::from([]))
    }

    /// Local targets never read remote hosts.
    async fn load_host(&self, _host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        Ok(None)
    }

    /// Return explicitly registered local host snapshots for production `local_session_target` to resolve shell and directory.
    async fn list_local_hosts(&self) -> AppResult<std::sync::Arc<[ManagedLocalHost]>> {
        Ok(std::sync::Arc::from(self.local_hosts.clone()))
    }

    /// Return local hosts by stable ID; absence is expressed as None and must never fall back to a default profile.
    async fn load_local_host(&self, host_id: &HostId) -> AppResult<Option<ManagedLocalHost>> {
        Ok(self
            .local_hosts
            .iter()
            .find(|host| &host.id == host_id)
            .cloned())
    }

    /// The local tmux regression never saves hosts.
    async fn save_host(
        &self,
        _host_id: HostId,
        _draft: HostDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        unavailable()
    }

    /// The local tmux regression never deletes hosts.
    async fn delete_host(
        &self,
        _host_id: &HostId,
        _expected_revision: &ConfigRevision,
    ) -> AppResult<ManagedHost> {
        unavailable()
    }

    /// The directory contains no groups.
    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        Ok(HostGroupSnapshot::default())
    }

    /// The local tmux regression never saves groups.
    async fn save_group(
        &self,
        _draft: HostGroupDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        unavailable()
    }

    /// The local tmux regression never deletes groups.
    async fn delete_group_and_reassign(
        &self,
        _group_id: String,
        _destination_group_id: Option<String>,
        _expected_group_revision: ConfigRevision,
        _expected_hosts: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        unavailable()
    }
}

/// Build a local host snapshot with a stable identity; callers use its `id` as the tmux local-profile target.
///
/// @author kongweiguang
pub(super) fn local_host_fixture(shell: &str, cwd: Option<&str>) -> ManagedLocalHost {
    ManagedLocalHost {
        id: HostId::new(),
        group_id: None,
        name: "fixture local host".to_owned(),
        shell: shell.to_owned(),
        args: Vec::new(),
        cwd: cwd.map(str::to_owned),
        environment_ref: None,
        sort_order: 0,
        created_at: "2026-01-01T00:00:00Z".to_owned(),
        updated_at: "2026-01-01T00:00:00Z".to_owned(),
        revision: ConfigRevision::from_sha256("local-host-revision-1".to_owned()),
        migration_origin: None,
    }
}

/// Answer only the in-memory command script for explicit tmux argv; any other command, streaming command or resource reservation keeps failing.
///
/// Drive probe/list/kill through the real `OperationsService` so tests do not degrade into calling only predicate functions;
/// list can return success/failure per host or per call order, and supports pausing the first list receipt to create a genuinely stale ticket.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct TmuxCommandScript {
    state: Arc<Mutex<TmuxCommandState>>,
    release: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

struct TmuxCommandState {
    probe: TmuxProbeReply,
    probe_replies: VecDeque<TmuxProbeReply>,
    list_replies: VecDeque<TmuxListReply>,
    host_list_replies: HashMap<HostId, TmuxListReply>,
    host_list_sequences: HashMap<HostId, VecDeque<TmuxListReply>>,
    kill_reply: TmuxKillReply,
    detach_reply: TmuxKillReply,
    list_gate: Option<tokio::sync::oneshot::Receiver<()>>,
    list_waiting: bool,
    probe_calls: usize,
    list_calls: usize,
    kill_calls: usize,
    detach_calls: usize,
}

/// Explicitly distinguish probe-unavailable, probe-port-failure and real successful lists, avoiding treating missing capability as an empty result.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TmuxProbeReply {
    Available,
    Unavailable,
    Error,
}

/// List results distinguish only real success (possibly empty sessions) from port failure; only success enters the UI's authoritative snapshot branch.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TmuxListReply {
    Success,
    Error,
}

/// Kill receipts explicitly simulate real deletion or port failure; tests no longer rely on static boolean branches.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TmuxKillReply {
    Killed,
    Error,
}

impl Default for TmuxCommandState {
    /// By default the capability is available, listing succeeds and kill succeeds; tests override per scenario and never implicitly touch real processes.
    fn default() -> Self {
        Self {
            probe: TmuxProbeReply::Available,
            probe_replies: VecDeque::new(),
            list_replies: VecDeque::new(),
            host_list_replies: HashMap::new(),
            host_list_sequences: HashMap::new(),
            kill_reply: TmuxKillReply::Killed,
            detach_reply: TmuxKillReply::Killed,
            list_gate: None,
            list_waiting: false,
            probe_calls: 0,
            list_calls: 0,
            kill_calls: 0,
            detach_calls: 0,
        }
    }
}

impl TmuxCommandScript {
    /// Build an in-memory script accepting only tmux commands; list succeeds by default returning an empty set.
    ///
    /// @author kongweiguang
    pub(super) fn new(probe: TmuxProbeReply) -> Self {
        Self {
            state: Arc::new(Mutex::new(TmuxCommandState {
                probe,
                ..TmuxCommandState::default()
            })),
            release: Arc::new(Mutex::new(None)),
        }
    }

    /// Consume probe receipts in call order, for real async regressions where the same target is first unavailable, then reads successfully after recovery.
    ///
    /// @author kongweiguang
    pub(super) fn with_probe_replies(
        self,
        replies: impl IntoIterator<Item = TmuxProbeReply>,
    ) -> Self {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .probe_replies = replies.into_iter().collect();
        self
    }

    /// Set list receipts consumed in call order; unexpected reads after the queue drains fail explicitly.
    ///
    /// @author kongweiguang
    pub(super) fn with_list_replies(
        self,
        replies: impl IntoIterator<Item = TmuxListReply>,
    ) -> Self {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .list_replies = replies.into_iter().collect();
        self
    }

    /// Pin list results per SSH host so old/new target receipt ordering does not depend on task scheduling order.
    ///
    /// @author kongweiguang
    pub(super) fn with_host_list_reply(self, host_id: HostId, reply: TmuxListReply) -> Self {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .host_list_replies
            .insert(host_id, reply);
        self
    }

    /// Schedule multiple list receipts for the same SSH host, covering failure after A→B→A or success after recovery.
    ///
    /// @author kongweiguang
    pub(super) fn with_host_list_sequence(
        self,
        host_id: HostId,
        replies: impl IntoIterator<Item = TmuxListReply>,
    ) -> Self {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .host_list_sequences
            .insert(host_id, replies.into_iter().collect());
        self
    }

    /// Set the kill result; only a success receipt triggers the production details gate.
    ///
    /// @author kongweiguang
    pub(super) fn with_kill_reply(self, reply: TmuxKillReply) -> Self {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .kill_reply = reply;
        self
    }

    /// Set the detach result; success and failure must both have attribution and must not be silently dropped on pane switch.
    ///
    /// @author kongweiguang
    pub(super) fn with_detach_reply(self, reply: TmuxKillReply) -> Self {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .detach_reply = reply;
        self
    }

    /// Pause the next list success/failure receipt so tests can issue a new request while the old ticket is still incomplete.
    ///
    /// @author kongweiguang
    pub(super) fn hold_next_list(&self) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut state = self.state.lock().expect("tmux command fixture poisoned");
        state.list_gate = Some(receiver);
        state.list_waiting = false;
        *self.release.lock().expect("tmux command fixture poisoned") = Some(sender);
    }

    /// Wait until the first list has entered the paused state, avoiding releasing the receipt before the old request has even started.
    ///
    /// @author kongweiguang
    pub(super) fn list_waiting(&self) -> bool {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .list_waiting
    }

    /// Release the paused list receipt; only explicit test advancement completes the old ticket.
    ///
    /// @author kongweiguang
    pub(super) fn release_list(&self) {
        if let Some(sender) = self
            .release
            .lock()
            .expect("tmux command fixture poisoned")
            .take()
        {
            let _ = sender.send(());
        }
    }

    /// Number of real probes executed.
    ///
    /// @author kongweiguang
    pub(super) fn probe_calls(&self) -> usize {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .probe_calls
    }

    /// Number of real list operations executed.
    ///
    /// @author kongweiguang
    pub(super) fn list_calls(&self) -> usize {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .list_calls
    }

    /// Number of real kill operations executed.
    ///
    /// @author kongweiguang
    pub(super) fn kill_calls(&self) -> usize {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .kill_calls
    }

    /// Number of real detach operations executed.
    ///
    /// @author kongweiguang
    pub(super) fn detach_calls(&self) -> usize {
        self.state
            .lock()
            .expect("tmux command fixture poisoned")
            .detach_calls
    }
}

/// Answer probe/list/kill based only on structured argv; any other arguments or targets fail without executing real commands.
///
/// @author kongweiguang
#[async_trait]
impl OperationsCommandExecutor for TmuxCommandScript {
    async fn execute(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        _limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("fixture command cancelled"));
        }
        let command = invocation
            .arguments
            .iter()
            .find(|argument| {
                matches!(
                    argument.as_str(),
                    "-V" | "list-sessions" | "kill-session" | "list-windows" | "detach-client"
                )
            })
            .cloned()
            .ok_or_else(|| AppError::unsupported("fixture only serves explicit tmux argv"))?;
        // All branches uniformly return Result: failure paths also take the latch out before returning, so a paused list
        // releases the lock first and waits for release even on error paths, then uniformly hands over the receipt — never awaiting while holding the lock.
        let (reply, gate) = {
            let mut state = self.state.lock().expect("tmux command fixture poisoned");
            match command.as_str() {
                "-V" => {
                    state.probe_calls += 1;
                    let reply = state.probe_replies.pop_front().unwrap_or(state.probe);
                    (probe_result(reply), None)
                }
                "list-sessions" => {
                    state.list_calls += 1;
                    state.list_waiting = state.list_gate.is_some();
                    let gate = state.list_gate.take();
                    let reply = match target {
                        CommandExecutionTarget::Host(host_id) => {
                            let sequenced = state
                                .host_list_sequences
                                .get_mut(&host_id)
                                .and_then(VecDeque::pop_front);
                            sequenced
                                .or_else(|| state.host_list_replies.get(&host_id).copied())
                                .unwrap_or(TmuxListReply::Error)
                        }
                        CommandExecutionTarget::Local => state
                            .list_replies
                            .pop_front()
                            .unwrap_or(TmuxListReply::Error),
                    };
                    (list_result(reply), gate)
                }
                "kill-session" => {
                    state.kill_calls += 1;
                    (kill_result(state.kill_reply), None)
                }
                "detach-client" => {
                    state.detach_calls += 1;
                    (detach_result(state.detach_reply), None)
                }
                "list-windows" => (
                    Err(AppError::unsupported("fixture rejects tmux detail IO")),
                    None,
                ),
                _ => unreachable!("command filter only admits known tmux argv"),
            }
        };
        // The latch waits after the lock is released; a paused old ticket must receive the release signal before returning the real receipt.
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        reply
    }

    /// Tests never create streaming command workers.
    async fn execute_stream(
        &self,
        _target: CommandExecutionTarget,
        _invocation: CommandInvocation,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<OperationsCommandStream> {
        unavailable()
    }

    /// No container staging resources are reserved.
    fn reserve_container_stage_cleanup(
        &self,
        _request: ContainerStageCleanupRequest,
    ) -> AppResult<Arc<dyn ContainerStageCleanupCapability>> {
        unavailable()
    }

    /// The in-memory script has no background workers.
    fn begin_shutdown(&self, _deadline: tokio::time::Instant) {}

    /// No resources need asynchronous reclamation.
    async fn shutdown_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

/// The probe treats only explicit version output as available; unavailable and port errors keep distinct recovery semantics.
///
/// @author kongweiguang
fn probe_result(reply: TmuxProbeReply) -> AppResult<CommandExecutionResult> {
    match reply {
        TmuxProbeReply::Available => Ok(command_result(b"tmux 3.4\n", 0)),
        TmuxProbeReply::Unavailable => Ok(command_result(b"", 1)),
        TmuxProbeReply::Error => Err(AppError::unsupported("fixture tmux probe failed")),
    }
}

/// A real successful list may be an empty set; port errors must not masquerade as a successful empty list.
///
/// @author kongweiguang
fn list_result(reply: TmuxListReply) -> AppResult<CommandExecutionResult> {
    match reply {
        TmuxListReply::Success => Ok(command_result(b"", 0)),
        TmuxListReply::Error => Err(AppError::unsupported("fixture tmux list failed")),
    }
}

/// A successful kill only returns exit 0; subsequent details cleanup is still decided by the production View's frozen-identity gate.
///
/// @author kongweiguang
fn kill_result(reply: TmuxKillReply) -> AppResult<CommandExecutionResult> {
    match reply {
        TmuxKillReply::Killed => Ok(command_result(b"", 0)),
        TmuxKillReply::Error => Err(AppError::unsupported("fixture tmux kill failed")),
    }
}

/// Detach shares success/failure classification with kill but counts independently, so assertions can confirm late receipts actually reach the view.
///
/// @author kongweiguang
fn detach_result(reply: TmuxKillReply) -> AppResult<CommandExecutionResult> {
    match reply {
        TmuxKillReply::Killed => Ok(command_result(b"", 0)),
        TmuxKillReply::Error => Err(AppError::unsupported("fixture tmux detach failed")),
    }
}

/// Build complete command receipts without truncation or stdin, avoiding tests casually introducing unverified completion flags.
///
/// @author kongweiguang
fn command_result(stdout: &[u8], exit_code: i32) -> CommandExecutionResult {
    CommandExecutionResult {
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
        exit_code: Some(exit_code),
        truncated: false,
        input_complete: true,
    }
}

/// Any unexpected test port call fails rather than falling back to real network or processes.
fn unavailable<T>() -> AppResult<T> {
    Err(AppError::unsupported(
        "operations tmux binding fixture rejects live IO",
    ))
}

struct RejectingExecutor;

#[async_trait]
impl OperationsCommandExecutor for RejectingExecutor {
    /// Fail explicitly, proving the test never started local or remote tmux commands.
    async fn execute(
        &self,
        _target: CommandExecutionTarget,
        _invocation: CommandInvocation,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult> {
        unavailable()
    }

    /// Streaming commands are likewise rejected, avoiding disguising unexpected reads as plain commands.
    async fn execute_stream(
        &self,
        _target: CommandExecutionTarget,
        _invocation: CommandInvocation,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<OperationsCommandStream> {
        unavailable()
    }

    /// This test creates no container staging capability.
    fn reserve_container_stage_cleanup(
        &self,
        _request: ContainerStageCleanupRequest,
    ) -> AppResult<Arc<dyn ContainerStageCleanupCapability>> {
        unavailable()
    }

    /// No background workers need stopping.
    fn begin_shutdown(&self, _deadline: tokio::time::Instant) {}

    /// No resources need asynchronous reclamation.
    async fn shutdown_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

struct UnusedSessions;

#[async_trait]
impl SessionService for UnusedSessions {
    /// The setter regression creates no real terminals.
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        unavailable()
    }

    /// Cancellable creation likewise never starts a PTY; any unexpected request fails explicitly.
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        unavailable()
    }

    /// Session directory is never read.
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        unavailable()
    }

    /// Runtime session metadata is never read.
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        unavailable()
    }

    /// Session bytes are never written.
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        unavailable()
    }

    /// Terminal input events are never injected.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        unavailable()
    }

    /// UI command-line submissions are never accepted.
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        unavailable()
    }

    /// The terminal grid is never resized.
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        unavailable()
    }

    /// Render snapshots are never read.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        unavailable()
    }

    /// The terminal palette is never updated.
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        unavailable()
    }

    /// Scrollback is never adjusted.
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        unavailable()
    }

    /// Plain-text snapshots are never read.
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        unavailable()
    }

    /// The terminal viewport is never scrolled.
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        unavailable()
    }

    /// Scrolling with UI owner constraints is never executed.
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        unavailable()
    }

    /// Text selection is never modified.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        unavailable()
    }

    /// Selection text is never extracted.
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        unavailable()
    }

    /// Terminal history is never searched.
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        unavailable()
    }

    /// Sessions are never reconnected.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        unavailable()
    }

    /// Individual sessions are never closed.
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        unavailable()
    }

    /// Session reclamation with a deadline is never requested.
    async fn close_until(
        &self,
        _session_id: SessionId,
        _deadline: SessionDeadline,
    ) -> AppResult<()> {
        unavailable()
    }

    /// Session collections are never closed.
    async fn close_all(&self) -> AppResult<()> {
        unavailable()
    }

    /// Session changes are never subscribed to.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        unavailable()
    }

    /// Managed shell commands are never sent.
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        unavailable()
    }
}

struct NoRemote;

#[async_trait]
impl RemoteConnectionService for NoRemote {
    /// Inspection/read assertions never establish SSH connections.
    async fn connect(
        &self,
        _host_id: HostId,
        _intent: ConnectionIntent,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        unavailable()
    }
}

struct NoProfiles;

#[async_trait]
impl ProfileRepository for NoProfiles {
    /// The local Profile directory is never read.
    async fn list_profiles(&self) -> AppResult<Vec<TerminalProfile>> {
        Ok(Vec::new())
    }

    /// Versioned listing is likewise empty; tests never depend on disk configuration.
    async fn list_versioned_profiles(&self) -> AppResult<Vec<VersionedProfile>> {
        Ok(Vec::new())
    }

    /// User Profiles are never resolved.
    async fn get_profile(&self, _id: &str) -> AppResult<Option<VersionedProfile>> {
        Ok(None)
    }

    /// Profiles are never saved.
    async fn save_profile(
        &self,
        _draft: ProfileDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        unavailable()
    }

    /// Profiles are never deleted.
    async fn delete_profile(
        &self,
        _id: &str,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        unavailable()
    }

    /// The default Profile is never modified.
    async fn set_default_profile(
        &self,
        _id: &str,
        _expected_revisions: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile> {
        unavailable()
    }
}

struct NoServerInfo;

#[async_trait]
impl ServerInfoCollector for NoServerInfo {
    /// Host resource probes are never started.
    async fn collect(
        &self,
        _target: ServerInfoTarget,
        _tier: ServerInfoTier,
        _cancel: CancellationToken,
    ) -> AppResult<ServerInfoSnapshot> {
        unavailable()
    }
}

struct NoForwards;

#[async_trait]
impl PortForwardRuntime for NoForwards {
    /// No real listeners, SOCKS proxies or SSH tunnels are created.
    async fn start(
        &self,
        _id: String,
        _config: PortForwardConfig,
        _cancel: CancellationToken,
    ) -> AppResult<Arc<dyn PortForwardRuntimeHandle>> {
        unavailable()
    }
}
