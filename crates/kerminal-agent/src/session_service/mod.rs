//! Agent session orchestration service; coordinates lifecycle, durable resume checkpoints,
//! preferred target binding, MCP endpoint sync, and reviewed text submission.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc, RwLock as StdRwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PreferencesService, ProfileService,
    agents::{
        AgentHistoryProjection, AgentHistoryRequest, AgentLauncherCatalog, AgentService,
        AgentSessionView, AgentTargetContext, AgentTargetResolution, AgentTerminalSnapshotRequest,
        AgentTextPreview, AgentTextSubmissionReceipt, CreateAgentSessionFromHistoryRequest,
        CreateAgentSessionRequest, RenameAgentSessionTitleRequest, SendAgentCommandRequest,
    },
    mcp_runtime::McpRuntimeControl,
    plugins::PluginRegistry,
    sessions::{SessionFilter, SessionService, TerminalPalette},
};
use kerminal_domain::{
    agents::{
        AgentDomainError, AgentLauncherKey, AgentProvider, AgentSession, AgentSessionStatus,
        AgentTargetBinding, AgentTargetLiveStatus,
    },
    identity::AgentSessionId,
    sessions::{SessionInfo, SessionLifecycle, SessionOwner},
};
use kerminal_storage::storage::StorageCoordinator;
use tokio::{
    sync::{Mutex, MutexGuard, RwLock},
    task::JoinSet,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    launch::{AgentLaunchResolver, AgentLauncherInstallationProbe},
    launcher_availability::PathAgentLauncherInstallationProbe,
    repository::{AgentWorkspaceRepository, AgentWorkspaceSessionSnapshot},
    workspace_repository::FileAgentWorkspaceRepository,
};

mod lifecycle;
mod mcp_endpoint;
mod resume;
mod send_text;
mod target_context;

use resume::PendingAgentResume;

#[cfg(test)]
use crate::{launch::initial_provider_session, repository::AgentProviderSessionStatus};
#[cfg(test)]
use kerminal_application::agents::AgentResumeCapability;
#[cfg(test)]
use mcp_endpoint::validate_mcp_endpoint;
#[cfg(test)]
use resume::{
    CreateAdmission, project_resume_capability, project_resume_capability_result,
    provider_session_for_resume,
};
#[cfg(test)]
use send_text::{
    project_agent_text_preview, validate_agent_text_controls, validate_agent_text_is_reviewed,
};
#[cfg(test)]
use target_context::StoredMcpEndpointContext;

pub(super) const DEFAULT_SNAPSHOT_BYTES: usize = 24 * 1024;
pub(super) const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
pub(super) const AGENT_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Implementation of use cases for the Agent lifecycle; orchestrates business operations while delegating storage I/O and PTY ownership to narrow adapters.
pub struct AgentSessionService {
    pub(crate) sessions: Arc<dyn SessionService>,
    pub(crate) workspace: Arc<dyn AgentWorkspaceRepository>,
    pub(crate) launch_resolver: AgentLaunchResolver,
    endpoint: RwLock<Option<String>>,
    mcp_runtime: StdRwLock<Option<Weak<dyn McpRuntimeControl>>>,
    operation_gate: Mutex<()>,
    pending_resumes: RwLock<BTreeMap<String, PendingAgentResume>>,
    shutdown: CancellationToken,
    shutting_down: AtomicBool,
    shutdown_complete: AtomicBool,
    /// The view showing the frozen status of the consumption for P3-D’s Agent/Template gateways; None indicates that no data has been injected and no additional filtering is performed.
    plugins: Option<Arc<PluginRegistry>>,
}

impl AgentSessionService {
    /// Reuse the PreferencesService, SessionService, and workspace repository for callers or tests injecting custom repository doubles.
    pub fn new(
        sessions: Arc<dyn SessionService>,
        workspace: Arc<dyn AgentWorkspaceRepository>,
        preferences: Arc<PreferencesService>,
    ) -> Self {
        Self {
            sessions,
            workspace,
            launch_resolver: AgentLaunchResolver::new(preferences),
            endpoint: RwLock::new(None),
            mcp_runtime: StdRwLock::new(None),
            operation_gate: Mutex::new(()),
            pending_resumes: RwLock::new(BTreeMap::new()),
            shutdown: CancellationToken::new(),
            shutting_down: AtomicBool::new(false),
            shutdown_complete: AtomicBool::new(false),
            plugins: None,
        }
    }

    /// Assembles a production `AgentSessionService` backed by the file workspace repository and
    /// PATH-based launcher probe so the desktop composition root does not wire internal adapters manually.
    ///
    /// @author kongweiguang
    pub fn with_storage(
        workspace_root: PathBuf,
        storage: StorageCoordinator,
        sessions: Arc<dyn SessionService>,
        preferences: Arc<PreferencesService>,
    ) -> Self {
        let workspace: Arc<dyn AgentWorkspaceRepository> = Arc::new(
            FileAgentWorkspaceRepository::with_storage_coordinator(workspace_root, storage),
        );
        Self::new(sessions, workspace, preferences)
            .with_launcher_installation_probe(Arc::new(PathAgentLauncherInstallationProbe))
    }

    /// Enable the view for plugins that have been frozen at the root level. At this stage, only templates and Agent gateways are saved, while P3-D handles their management.
    ///
    /// If not injected, it is considered as not filtered at all. This means that existing call
    /// points and offline testing behaviors remain unchanged. The production combination root must
    /// be injected; otherwise, after plugins such as SSH are disabled, the Agent will still provide
    /// host templates that depend on those plugins.
    ///
    /// @author kongweiguang
    pub fn with_plugins(mut self, plugins: Arc<PluginRegistry>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// Inject the same ProfileService instance from the desktop into the launcher resolver. This ensures that Windows shell commands follow the actual profile settings.
    pub fn with_profile_service(mut self, profile_service: Arc<ProfileService>) -> Self {
        self.launch_resolver = self.launch_resolver.with_profile_service(profile_service);
        self
    }

    /// Inject the read-only PATH detector into the existing launcher catalog query chain. No agent commands are executed.
    ///
    /// @author kongweiguang
    pub fn with_launcher_installation_probe(
        mut self,
        probe: Arc<dyn AgentLauncherInstallationProbe>,
    ) -> Self {
        self.launch_resolver = self.launch_resolver.with_installation_probe(probe);
        self
    }

    /// Simultaneously inject weak references into the same MCP runtime, thereby avoiding the formation of an Arc cycle between the agent and the runtime controller.
    pub fn set_mcp_runtime(&self, runtime: Weak<dyn McpRuntimeControl>) -> AppResult<()> {
        let mut current = self
            .mcp_runtime
            .write()
            .map_err(|_| AppError::infrastructure("Agent MCP runtime reference is unavailable"))?;
        *current = Some(runtime);
        Ok(())
    }

    /// Cancel the synchronization of newly created/received entries, and notify the ongoing port operations of the cancellation.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.shutdown.cancel();
    }

    /// The desktop combination only allows the SessionManager to shut down terminals in batches.
    /// Currently, it only waits for the Agent use case to complete its exit operation. If the Agent
    /// terminals are shut down per session at the same time, it will cause a race condition and
    /// result in a false NotFound error.
    ///
    /// @author kongweiguang
    pub async fn wait_for_shutdown_operations_until(&self, deadline: Instant) -> AppResult<()> {
        self.begin_shutdown();
        if self.shutdown_complete.load(Ordering::Acquire) {
            return Ok(());
        }
        let _gate = timeout_at(deadline, self.operation_gate.lock())
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("Agent shutdown deadline elapsed", error)
            })?;
        if self.shutdown_complete.load(Ordering::Acquire) {
            return Ok(());
        }
        Ok(())
    }

    /// Use a separate, convenient budget to disable the Agent CLI. When exiting the desktop interface, it’s necessary to use the shared absolute deadline version.
    pub async fn shutdown(&self) -> AppResult<()> {
        self.shutdown_until(Instant::now() + AGENT_CLOSE_TIMEOUT)
            .await
    }

    /// Stop the intake process, wait for the current use case to complete, and simultaneously shut down all terminals belonging to the Agent.
    pub async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.begin_shutdown();
        if self.shutdown_complete.load(Ordering::Acquire) {
            return Ok(());
        }
        let _gate = timeout_at(deadline, self.operation_gate.lock())
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("Agent shutdown deadline elapsed", error)
            })?;
        if self.shutdown_complete.load(Ordering::Acquire) {
            return Ok(());
        }

        let sessions = timeout_at(deadline, self.sessions.list(SessionFilter::default()))
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("Agent shutdown deadline elapsed", error)
            })??;
        let mut closing = JoinSet::new();
        for session in sessions.into_iter().filter(|session| {
            matches!(session.owner, SessionOwner::Agent { .. })
                && !matches!(session.lifecycle, SessionLifecycle::Closed)
        }) {
            let service = Arc::clone(&self.sessions);
            closing.spawn(async move {
                let id = session.session_id;
                let result = service.close_until(id.clone(), deadline).await;
                (id, result)
            });
        }
        let mut first_error = None;
        while let Some(result) = closing.join_next().await {
            match result {
                Ok((_, Ok(()))) => {}
                Ok((_, Err(error))) if first_error.is_none() => first_error = Some(error),
                Err(error) if first_error.is_none() => {
                    first_error = Some(AppError::infrastructure_with_source(
                        "Agent terminal close task failed",
                        error,
                    ));
                }
                _ => {}
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        self.shutdown_complete.store(true, Ordering::Release);
        Ok(())
    }

    /// Read a session with an accurate ID and reject any future schema or corrupted records at the storage boundary.
    pub(crate) async fn read_session(
        &self,
        id: AgentSessionId,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentWorkspaceSessionSnapshot> {
        self.await_cancellable(cancellation, |token| self.workspace.read_session(id, token))
            .await
    }

    /// Only agents whose owners match those in the unified SessionService list are considered. Duplicate terminal IDs are not stored in the cache.
    pub(super) async fn find_agent_terminal(
        &self,
        id: &AgentSessionId,
    ) -> AppResult<Option<SessionInfo>> {
        let live = self.sessions.list(SessionFilter::default()).await?;
        Ok(find_agent_terminal(&live, id))
    }

    /// Persist the conversion from Active to Stale based on the current actual SessionInfo. When there are no running processes, do not mark it as Active.
    pub(crate) async fn reconcile_cli_state(
        &self,
        snapshot: &mut AgentWorkspaceSessionSnapshot,
        terminal: Option<&SessionInfo>,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        if snapshot.session.status == AgentSessionStatus::Active
            && !terminal.is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
        {
            snapshot.session.mark_cli_stale(current_timestamp());
            snapshot.revision = self
                .persist_session_only(&snapshot.session, snapshot.revision.clone(), cancellation)
                .await?;
        }
        Ok(())
    }

    /// Return to the endpoint and reject the initialization of workspaces when the server is not ready or the application is closed.
    pub(crate) async fn endpoint(&self) -> AppResult<String> {
        self.ensure_accepting()?;
        self.endpoint
            .read()
            .await
            .clone()
            .ok_or_else(|| AppError::conflict("Agent MCP endpoint is not ready"))
    }

    /// The port operation accepts both cancellation notifications from the caller and application shutdown notifications through a single sub-token. After cancellation, it still waits for the cleanup results.
    pub(crate) async fn await_cancellable<'a, T, F, Fut>(
        &'a self,
        request: &'a CancellationToken,
        operation: F,
    ) -> AppResult<T>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = AppResult<T>> + Send + 'a,
        T: Send + 'a,
    {
        let token = CancellationToken::new();
        let mut future = Box::pin(operation(token.clone()));
        tokio::select! {
            biased;
            result = &mut future => result,
            _ = request.cancelled() => {
                token.cancel();
                future.await
            }
            _ = self.shutdown.cancelled() => {
                token.cancel();
                future.await
            }
        }
    }

    /// All new business operations are currently being rejected at the stage of status change validation.
    fn ensure_accepting(&self) -> AppResult<()> {
        if self.shutting_down.load(Ordering::Acquire) {
            Err(AppError::cancelled("Agent runtime is shutting down"))
        } else {
            Ok(())
        }
    }

    /// When waiting for the shared operation gate, the response is sent to the caller or application. Once the gate is acquired, the submission will not be discarded by select.
    pub(crate) async fn acquire_operation<'a>(
        &'a self,
        cancellation: &CancellationToken,
        cancelled_message: &'static str,
    ) -> AppResult<MutexGuard<'a, ()>> {
        self.ensure_accepting()?;
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AppError::cancelled(cancelled_message)),
            _ = self.shutdown.cancelled() => Err(AppError::cancelled("Agent runtime is shutting down")),
            guard = self.operation_gate.lock() => Ok(guard),
        }
    }

    /// Check the cancel status before irreversible file submission or terminal closure, to avoid returning with an outdated success status.
    pub(crate) fn ensure_request_active(
        &self,
        cancellation: &CancellationToken,
        cancelled_message: &'static str,
    ) -> AppResult<()> {
        self.ensure_accepting()?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(cancelled_message));
        }
        Ok(())
    }
}

#[async_trait]
impl AgentService for AgentSessionService {
    /// This method is called by the MCP controller before the workspace is updated, ensuring that both “create” and “resume” operations only access the synchronized listener addresses.
    async fn configure_mcp_endpoint(
        &self,
        endpoint: Option<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        AgentSessionService::configure_mcp_endpoint(self, endpoint, cancellation).await
    }

    /// By sharing the use cases, it reads the actual Launcher directory without detecting or inferring the CLI installation status.
    ///
    /// @author kongweiguang
    async fn launcher_catalog(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        self.ensure_request_active(&cancellation, "Agent launcher catalog was cancelled")?;
        self.launch_resolver.launcher_catalog(&cancellation).await
    }

    /// When creating a new shared operation door, the serialize settings need to be selected and the parsing should be initiated. In case of CAS conflicts, the UI will explicitly retry the process.
    ///
    /// @author kongweiguang
    async fn select_launcher(
        &self,
        key: AgentLauncherKey,
        cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent launcher selection was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent launcher selection was cancelled")?;
        self.launch_resolver
            .select_launcher(key, &cancellation)
            .await
    }

    /// Hand over the user intent requests related to the UI and MCP to the use cases. These use cases will then parse the current settings and initiate the snapshot creation.
    async fn create(
        &self,
        request: CreateAgentSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        self.create_selected(request, cancellation).await
    }

    /// List persistent agent sessions and associate the actual CLI running state with the unique SessionService.
    async fn list(&self, cancellation: CancellationToken) -> AppResult<Vec<AgentSessionView>> {
        AgentSessionService::list(self, cancellation).await
    }

    /// Leave the filtering and counting of historical data in the application. The UI will not be used for replicating the aggregated results.
    async fn history(
        &self,
        request: AgentHistoryRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentHistoryProjection> {
        AgentSessionService::history(self, request, cancellation).await
    }

    /// Create a new identity based on a trusted historical launch snapshot. The provider will automatically generate a new entry according to the currently valid launcher.
    async fn create_from_history(
        &self,
        request: CreateAgentSessionFromHistoryRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::create_from_history(self, request, cancellation).await
    }

    /// CAS has been renamed, and an agent view containing the actual terminal status is now sent back.
    async fn rename_title(
        &self,
        request: RenameAgentSessionTitleRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::rename_title(self, request, cancellation).await
    }

    /// Read a stable AgentSessionId. If one is not found, retain the “not-found” status associated with the application.
    async fn get(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::get(self, agent_session_id, cancellation).await
    }

    /// Explicitly restore the launched snapshot persisted in session.toml, without rereading the current launcher settings.
    async fn resume(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::resume(self, agent_session_id, cancellation).await
    }

    /// When the agent is restored, the current color palette of the root node is passed to the first frame of the new PTY.
    ///
    /// @author kongweiguang
    async fn resume_with_palette(
        &self,
        agent_session_id: AgentSessionId,
        initial_palette: Option<TerminalPalette>,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::resume_with_palette(
            self,
            agent_session_id,
            initial_palette,
            cancellation,
        )
        .await
    }

    /// Only the request routes to the dedicated use cases will be verified, ensuring that the UI does not mistakenly perform the verification as a second CLI startup.
    ///
    /// @author kongweiguang
    async fn reconcile_resume(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::reconcile_resume(self, agent_session_id, cancellation).await
    }

    /// Close the CLI interface and set the state to “archived”. If the submission result is unknown, keep track of any underlying typographical errors.
    async fn archive(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::archive(self, agent_session_id, cancellation).await
    }

    /// The preferred target binding is only written to the cache when explicitly requested. It will never be triggered automatically due to changes in the UI tab configuration.
    async fn bind_preferred_target(
        &self,
        agent_session_id: AgentSessionId,
        binding: AgentTargetBinding,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        AgentSessionService::bind_preferred_target(self, agent_session_id, binding, cancellation)
            .await
    }

    /// Returns the actual state of the bound entity; the invalidated ID will not be replaced by any other session.
    async fn resolve_preferred_target(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetResolution> {
        AgentSessionService::resolve_preferred_target(self, agent_session_id, cancellation).await
    }

    /// Read the target context and bounded terminal snapshot, and reuse the redaction and persistence boundaries of the application use case.
    async fn target_context(
        &self,
        agent_session_id: AgentSessionId,
        max_snapshot_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetContext> {
        AgentSessionService::target_context(
            self,
            agent_session_id,
            max_snapshot_bytes,
            cancellation,
        )
        .await
    }

    /// Create a temporary masking preview using the same Agent application service, without accessing the target terminal or persisting the data to disk.
    ///
    /// @author kongweiguang
    async fn preview_text(
        &self,
        agent_session_id: AgentSessionId,
        text: String,
        max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextPreview> {
        AgentSessionService::preview_text(self, agent_session_id, text, max_bytes, cancellation)
            .await
    }

    /// The confirmation text will be submitted to the SessionService for atomic processing. The writer ACK will not be considered as an indication that the agent execution was successful.
    ///
    /// @author kongweiguang
    async fn send_command_block_text(
        &self,
        request: SendAgentCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextSubmissionReceipt> {
        AgentSessionService::send_command_block_text(self, request, cancellation).await
    }

    /// Write the masked snapshot from a trusted source into the fixed context file of this Agent.
    async fn record_terminal_snapshot(
        &self,
        request: AgentTerminalSnapshotRequest,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        AgentSessionService::record_terminal_snapshot(self, request, cancellation).await
    }
}

/// During a single traversal, the Agent owner session is located based on priority (Running >
/// Starting/Closing > any historical data). This avoids repeated scans of the entire session list
/// and prevents historical data from obscuring active cleanup ownership.
///
/// @author kongweiguang
pub(crate) fn find_agent_terminal(
    sessions: &[SessionInfo],
    id: &AgentSessionId,
) -> Option<SessionInfo> {
    let mut best_live: Option<&SessionInfo> = None;
    let mut best_any: Option<&SessionInfo> = None;
    for session in sessions {
        let matches_owner = matches!(
            &session.owner,
            SessionOwner::Agent { agent_session_id } if agent_session_id == id
        );
        if !matches_owner {
            continue;
        }
        if session.lifecycle == SessionLifecycle::Running {
            return Some(session.clone());
        }
        if best_live.is_none() && terminal_has_live_owner(session) {
            best_live = Some(session);
        } else if best_any.is_none() {
            best_any = Some(session);
        }
    }
    best_live.or(best_any).cloned()
}

/// Starting/Closing still involves responsibilities related to process management, pipeline handling, and cleanup. Only in the final state is it possible to initiate new CLI operations.
///
/// @author kongweiguang
pub(super) fn terminal_has_live_owner(terminal: &SessionInfo) -> bool {
    matches!(
        terminal.lifecycle,
        SessionLifecycle::Starting | SessionLifecycle::Running | SessionLifecycle::Closing
    )
}

/// Provide stable identities for those with actual targets; retain the current ID during replay for instances of the same generation and with the same target.
///
/// UUID is generated only within the application’s persistence boundaries, thereby avoiding the need to create temporary values every time a Root/MCP candidate ID needs to be read.
///
/// @author kongweiguang
pub(super) fn ensure_target_binding_id(
    binding: &mut AgentTargetBinding,
    current: Option<&AgentTargetBinding>,
) -> bool {
    if binding.live_status == AgentTargetLiveStatus::Unbound
        || binding.terminal_session_id.is_none()
    {
        return false;
    }

    if let Some(current_id) = current
        .filter(|current| {
            current.generation == binding.generation && current.points_to_same_session(binding)
        })
        .and_then(|current| current.binding_id.as_deref())
        .filter(|binding_id| !binding_id.trim().is_empty())
    {
        if binding.binding_id.as_deref() != Some(current_id) {
            binding.binding_id = Some(current_id.to_owned());
            return true;
        }
        return false;
    }

    if binding
        .binding_id
        .as_deref()
        .is_some_and(|binding_id| !binding_id.trim().is_empty())
    {
        return false;
    }

    binding.binding_id = Some(Uuid::new_v4().to_string());
    true
}

/// The reuse binding normalization rule ensures that both the initial session.toml configuration and the resume checkpoint use valid and stable IDs.
///
/// @author kongweiguang
pub(super) fn ensure_session_target_binding_id(session: &mut AgentSession) -> bool {
    session
        .target
        .as_mut()
        .is_some_and(|binding| ensure_target_binding_id(binding, None))
}

/// Read the actual Unix milliseconds since epoch, to avoid confusing system clock anomalies with updates that are actually current.
pub(super) fn current_epoch_millis() -> AppResult<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            AppError::infrastructure_with_source("System clock is before Unix epoch", error)
        })?;
    u64::try_from(elapsed.as_millis()).map_err(|error| {
        AppError::infrastructure_with_source("System clock is out of range", error)
    })
}

/// Leave the provider’s stable name as the default title, and avoid exposing any shell commands or paths in the UI titles.
pub(super) fn default_title(provider: AgentProvider) -> String {
    match provider {
        AgentProvider::Codex => "Codex".to_owned(),
        AgentProvider::Claude => "Claude Code".to_owned(),
        AgentProvider::Pi => "Pi".to_owned(),
        AgentProvider::Custom => "Custom Agent".to_owned(),
    }
}

/// Domain rule errors are categorized as “Invalid”. It’s also important to avoid exposing persistent paths or underlying error messages.
///
/// @author kongweiguang
pub(crate) fn domain_error(error: AgentDomainError) -> AppError {
    AppError::invalid(match error {
        AgentDomainError::EmptyTitle => "Agent title is required",
        AgentDomainError::EmptyTimestamp => "Agent timestamp is invalid",
        AgentDomainError::EmptyWorkspacePath => "Agent workspace path is required",
        AgentDomainError::InvalidLauncherKey => "Agent launcher key is invalid",
        AgentDomainError::InvalidLaunchSpec(_) => "Agent launch spec is invalid",
        AgentDomainError::UnknownProvider(_) => "Agent provider is unsupported",
        AgentDomainError::StaleBindingGeneration { .. } => {
            "Agent target binding generation is stale"
        }
        AgentDomainError::BindingGenerationReused(_) => {
            "Agent target binding generation was reused"
        }
        AgentDomainError::PreferredTargetUnavailable => "Agent preferred target is unavailable",
        AgentDomainError::InvalidTargetInvalidationStatus => {
            "Agent target invalidation status is invalid"
        }
        AgentDomainError::TargetBindingMissing => "Agent target binding is missing",
        AgentDomainError::UnsupportedSchemaVersion(_) => "Agent session schema is unsupported",
    })
}

/// UTF-8 text is truncated securely on character boundaries, reporting whether any tail content exceeding the byte budget was discarded.
pub(super) fn truncate_utf8(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let mut boundary = max_bytes;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    (value[..boundary].to_owned(), true)
}

/// Generates Unix epoch-based timestamp values in seconds, compatible with the string fields in existing session.toml files.
pub(crate) fn current_timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

#[cfg(test)]
#[path = "../../tests/unit/agent_resume_service.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/agent_send_text.rs"]
mod send_text_tests;
