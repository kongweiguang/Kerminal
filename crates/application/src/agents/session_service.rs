//! Agent session use cases are arranged; I/O operations in the workspace and terminal operations are executed through application ports.
//!
//! @author kongweiguang

use async_trait::async_trait;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    future::Future,
    path::Path,
    sync::{
        Arc, RwLock as StdRwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kerminal_domain::{
    agents::{
        AgentDomainError, AgentLauncherKey, AgentProvider, AgentProviderSession, AgentSession,
        AgentSessionScope, AgentSessionStatus, AgentTargetBinding, AgentTargetLiveStatus,
        agent_mcp_endpoint,
    },
    identity::AgentSessionId,
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use tokio::{
    sync::{Mutex, MutexGuard, RwLock},
    task::JoinSet,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    AppError, AppResult, PreferencesService, ProfileService,
    mcp_runtime::McpRuntimeControl,
    plugins::PluginRegistry,
    sessions::{
        AgentTerminalSubmissionRequest, CreateSessionRequest, MAX_AGENT_TERMINAL_SUBMISSION_BYTES,
        PlainTextSnapshot, PlainTextSnapshotRequest, SessionFilter, SessionService,
        TerminalPalette, logging::redact_terminal_text,
    },
};

use super::{
    AgentHistoryProjection, AgentHistoryRequest, AgentLaunchResolver, AgentLauncherCatalog,
    AgentLauncherInstallationProbe, AgentMcpEndpointContextProjection,
    AgentProviderSessionSnapshot, AgentProviderSessionStatus, AgentResumeCapability,
    AgentResumeRecovery, AgentResumeRecoveryStatus, AgentService,
    AgentSessionContextPathsProjection, AgentSessionLaunchProjection, AgentSessionPathsProjection,
    AgentSessionRecordDiagnostic, AgentSessionRecordProjection,
    AgentSessionRecordSessionProjection, AgentSessionView,
    AgentTargetBindingContextBindingProjection, AgentTargetBindingContextProjection,
    AgentTargetContext, AgentTargetResolution, AgentTerminalContextProjection,
    AgentTerminalSnapshotRequest, AgentTextPreview, AgentTextSubmissionReceipt,
    AgentWorkspaceDocumentKind, AgentWorkspaceRepository, AgentWorkspaceRevision,
    AgentWorkspaceSessionSnapshot, CreateAgentSessionFromHistoryRequest, CreateAgentSessionRequest,
    CreateSelectedAgentSessionRequest, RenameAgentSessionTitleRequest, ResolvedAgentLauncher,
    SendAgentCommandRequest,
    launch::initial_provider_session,
    repository::{
        AgentResumeCheckpointPhase, AgentResumeCheckpointSnapshot,
        CommitAgentResumeCheckpointRequest, PrepareAgentResumeCheckpointRequest,
    },
    workspace_documents::{
        ProviderDocumentWrite, SessionDocumentWrite, WorkspaceSnapshotInput,
        compose_agent_runtime_documents, compose_workspace_documents,
    },
};

const DEFAULT_SNAPSHOT_BYTES: usize = 24 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
const AGENT_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The system retains the original owner’s confirmation of successful startup, along with two verifiable disk states. This allows for retrying the process by reading back the previous state instead of attempting to start the CLI again.
#[derive(Clone)]
struct PendingAgentResume {
    recovery: AgentResumeRecovery,
    checkpoint: AgentResumeCheckpointSnapshot,
    resumed_session: AgentSession,
    resumed_provider: AgentProviderSession,
    create_admission: ResumeCreateAdmission,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CreateAdmission {
    NotAdmitted,
    MayHaveStarted,
}

/// Each durable attempt has its own RAM admission evidence; sharing atomic flags allows for no await records before synchronous PTY calls.
#[derive(Clone)]
struct ResumeCreateAdmission {
    agent_session_id: AgentSessionId,
    attempt_id: Uuid,
    terminal_session_id: kerminal_domain::identity::SessionId,
    may_have_started: Arc<AtomicBool>,
}

impl ResumeCreateAdmission {
    /// Bind the admission position to the fixed attempt and reserved terminal ID of the checkpoint. After restarting, this memory evidence will not be falsified.
    ///
    /// @author kongweiguang
    fn new(agent_session_id: AgentSessionId, checkpoint: &AgentResumeCheckpointSnapshot) -> Self {
        Self {
            agent_session_id,
            attempt_id: checkpoint.checkpoint.attempt_id,
            terminal_session_id: checkpoint.checkpoint.terminal_session_id.clone(),
            may_have_started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Read the admission stage of the current attempt; false only indicates that this process has not yet called the provider create function.
    ///
    /// @author kongweiguang
    fn state(&self) -> CreateAdmission {
        if self.may_have_started.load(Ordering::Acquire) {
            CreateAdmission::MayHaveStarted
        } else {
            CreateAdmission::NotAdmitted
        }
    }

    /// Only sessions initiated by the same agent with a reserved SessionId are accepted. It is necessary to synchronize these sessions before attempting to create a new session. Any already running sessions should be stopped beforehand.
    ///
    /// @author kongweiguang
    fn mark_may_have_started(
        &self,
        agent_session_id: &AgentSessionId,
        terminal_session_id: &kerminal_domain::identity::SessionId,
    ) -> bool {
        if &self.agent_session_id != agent_session_id
            || &self.terminal_session_id != terminal_session_id
        {
            return false;
        }
        self.may_have_started.store(true, Ordering::Release);
        true
    }

    /// Precisely match the RAM admission evidence with durable checkpoints, and prohibit the reuse of old attempts for new recovery transactions.
    ///
    /// @author kongweiguang
    fn matches_checkpoint(
        &self,
        agent_session_id: &AgentSessionId,
        checkpoint: &AgentResumeCheckpointSnapshot,
    ) -> bool {
        &self.agent_session_id == agent_session_id
            && self.attempt_id == checkpoint.checkpoint.attempt_id
            && self.terminal_session_id == checkpoint.checkpoint.terminal_session_id
    }
}

/// Aggregate the necessary freeze inputs and resume admission credentials required for the startup CLI, to avoid mismatching targets, commands, or retaining IDs during calls.
///
/// @author kongweiguang
struct AgentTerminalStartRequest<'a> {
    session: &'a AgentSession,
    launch: &'a kerminal_domain::agents::AgentSessionLaunch,
    endpoint: &'a str,
    preallocated_session_id: Option<kerminal_domain::identity::SessionId>,
    resume_admission: Option<ResumeCreateAdmission>,
    initial_palette: Option<TerminalPalette>,
}

/// The rollback is only constructed after the directory is successfully created. The exclusive ID used in this process is bound to the root. Asynchronous rollbacks are always explicitly awaited by the use cases.
///
/// @author kongweiguang
struct CreatedAgentWorkspace<'a> {
    id: &'a AgentSessionId,
    root: String,
}

/// Implementation of use cases for the agent lifecycle; only orchestrates business operations, without handling path resolution, disk recovery, or ownership of PTY.
pub struct AgentSessionService {
    pub(super) sessions: Arc<dyn SessionService>,
    pub(super) workspace: Arc<dyn AgentWorkspaceRepository>,
    pub(super) launch_resolver: AgentLaunchResolver,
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
    /// Reuse the PreferencesService, SessionService, and secure workspace repositories for the desktop combination root.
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

    /// Compatible with the setting of endpoint for combined roots; synchronizes agent context through the same workspace CAS use cases.
    pub async fn set_mcp_endpoint(&self, endpoint: &str) -> AppResult<()> {
        self.configure_mcp_endpoint(Some(endpoint.to_owned()), CancellationToken::new())
            .await
    }

    /// In the Agent operation interface, click on the workspace CAS synchronization endpoint. If there is a partial failure, the address will not be released for use by new sessions.
    pub async fn configure_mcp_endpoint(
        &self,
        endpoint: Option<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if let Some(endpoint) = endpoint.as_deref() {
            validate_mcp_endpoint(endpoint)?;
        }
        let _gate = self
            .acquire_operation(&cancellation, "Agent MCP endpoint update was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent MCP endpoint update was cancelled")?;

        // First, cancel the old values to prevent new sessions from obtaining the closed listener addresses in case of stoppage or partial synchronization failures.
        *self.endpoint.write().await = None;
        self.sync_live_agent_endpoints(endpoint.as_deref(), &cancellation)
            .await?;
        if let Some(endpoint) = endpoint {
            *self.endpoint.write().await = Some(endpoint);
        }
        Ok(())
    }

    /// Only the currently running Active Agent workspaces are updated; archived, stale, and custom
    /// AGENTS files are not touched at all. The terminal list already serves as a source of live
    /// facts, and the reading of explicitly identified IDs should not be blocked by corrupted
    /// records from historical session full-table enumerations.
    async fn sync_live_agent_endpoints(
        &self,
        endpoint: Option<&str>,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let terminals = self.sessions.list(SessionFilter::default()).await?;
        let live_agent_ids = terminals
            .iter()
            .filter(|terminal| terminal.lifecycle == SessionLifecycle::Running)
            .filter_map(|terminal| match &terminal.owner {
                SessionOwner::Agent { agent_session_id } => Some(agent_session_id.clone()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let mut first_error = None;

        for id in live_agent_ids {
            self.ensure_request_active(cancellation, "Agent MCP endpoint update was cancelled")?;
            let snapshot = self
                .await_cancellable(cancellation, |token| {
                    self.workspace.read_session(id.clone(), token)
                })
                .await;
            let snapshot = match snapshot {
                Ok(snapshot) if snapshot.session.status == AgentSessionStatus::Active => snapshot,
                Ok(_) => continue,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let document = self
                .await_cancellable(cancellation, |token| {
                    self.workspace.read_document(
                        id.clone(),
                        AgentWorkspaceDocumentKind::McpEndpointContext,
                        token,
                    )
                })
                .await;
            let document = match document {
                Ok(document) => document,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            if let Some(contents) = document.contents.as_deref() {
                let stored = match serde_json::from_str::<StoredMcpEndpointContext>(contents) {
                    Ok(stored) => stored,
                    Err(error) => {
                        first_error.get_or_insert_with(|| {
                            AppError::configuration_corrupt("Agent MCP endpoint context")
                                .with_source(error)
                        });
                        continue;
                    }
                };
                if let Err(error) = stored.validate_for(&snapshot.session) {
                    first_error.get_or_insert(error);
                    continue;
                }
            }
            // The endpoint is a verified global listener address. The context file must contain the
            // path that is used for session-scoped operations, and this path should be consistent
            // with the content written during new creation or recovery processes.
            let scoped_endpoint =
                endpoint.map(|base| agent_mcp_endpoint(base, &snapshot.session.agent_session_id));
            let document = match super::workspace_documents::serialize_mcp_endpoint_document(
                &snapshot.session,
                scoped_endpoint.as_deref(),
                document.revision,
            ) {
                Ok(document) => document,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let id = snapshot.session.agent_session_id.clone();
            if let Err(error) = self
                .await_cancellable(cancellation, |token| {
                    self.workspace.write_documents(id, vec![document], token)
                })
                .await
            {
                first_error.get_or_insert(error);
            }
        }

        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }

    /// Before entering the Agent operation gate, ensure that the same MCP controller is started/verified to avoid deadlocks during controller callbacks.
    pub(super) async fn ensure_mcp_runtime_started(
        &self,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let weak_runtime = self
            .mcp_runtime
            .read()
            .map_err(|_| AppError::infrastructure("Agent MCP runtime reference is unavailable"))?
            .clone();
        let runtime =
            match weak_runtime {
                Some(runtime) => Some(runtime.upgrade().ok_or_else(|| {
                    AppError::unsupported("MCP runtime controller is unavailable")
                })?),
                None => None,
            };
        if let Some(runtime) = runtime {
            runtime.start(cancellation.clone()).await?;
        }
        self.endpoint().await.map(|_| ())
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

    /// Create a new session based on the currently verified selected/custom definitions. Subsequent resume operations will read the saved provider capabilities independently.
    ///
    /// @author kongweiguang
    pub async fn create_selected(
        &self,
        request: CreateSelectedAgentSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        self.ensure_mcp_runtime_started(&cancellation).await?;
        let _gate = self
            .acquire_operation(&cancellation, "Agent creation was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent creation was cancelled")?;
        let endpoint = self.endpoint().await?;
        let launcher = self
            .launch_resolver
            .resolve_for_key(request.launcher_key.as_ref(), &cancellation)
            .await?;
        self.ensure_request_active(&cancellation, "Agent creation was cancelled")?;
        request.target.validate().map_err(domain_error)?;
        self.validate_target_binding(&request.target, &cancellation)
            .await?;

        let id = AgentSessionId::new();
        let root = self
            .await_cancellable(&cancellation, |token| {
                self.workspace.create_session_root(id.clone(), token)
            })
            .await?;
        let workspace = CreatedAgentWorkspace { id: &id, root };
        let mut terminal = None;
        let created = self
            .create_session_after_root(
                workspace,
                request,
                launcher,
                &endpoint,
                &cancellation,
                &mut terminal,
            )
            .await;
        match created {
            Ok(view) => Ok(view),
            Err(error) => Err(self.rollback_failed_creation(id, terminal, error).await),
        }
    }

    /// The consumption has successfully bound the created ID/root; the rollback slot in the terminal remains with the caller. Any errors cannot be lost, and the started owner will not be affected.
    ///
    /// @author kongweiguang
    async fn create_session_after_root(
        &self,
        workspace: CreatedAgentWorkspace<'_>,
        request: CreateSelectedAgentSessionRequest,
        launcher: ResolvedAgentLauncher,
        endpoint: &str,
        cancellation: &CancellationToken,
        terminal: &mut Option<SessionInfo>,
    ) -> AppResult<AgentSessionView> {
        let CreatedAgentWorkspace { id, root } = workspace;
        let initial_palette = request.initial_palette;
        if !Path::new(&root).is_absolute() {
            return Err(AppError::invalid(
                "Agent session workspace must be an absolute path",
            ));
        }
        let launch = launcher.clone().into_session_launch(root.clone())?;
        let title = match request.title {
            Some(title) if !title.trim().is_empty() => title,
            Some(_) => return Err(AppError::invalid("Agent title is required")),
            None => default_title(launcher.provider),
        };
        let timestamp = current_timestamp();
        let session = AgentSession::new(
            id.clone(),
            launcher.provider,
            Some(launcher.launcher_key),
            title,
            timestamp,
            self.workspace.workspace_root(),
            root,
            launch,
            Some(request.scope),
            Some(request.target),
        )
        .map_err(domain_error)?;
        self.start_created_session(session, endpoint, cancellation, terminal, initial_palette)
            .await
    }

    /// Fix the actual target identity before the first persistence operation, ensuring that the context at the start of the process remains consistent with subsequent return values.
    ///
    /// @author kongweiguang
    pub(super) async fn start_created_session(
        &self,
        mut session: AgentSession,
        endpoint: &str,
        cancellation: &CancellationToken,
        terminal: &mut Option<SessionInfo>,
        initial_palette: Option<TerminalPalette>,
    ) -> AppResult<AgentSessionView> {
        self.ensure_request_active(cancellation, "Agent creation was cancelled")?;
        ensure_session_target_binding_id(&mut session);
        let provider_session = initial_provider_session(session.agent_id);
        let mut session_revision = self
            .persist_workspace_with_provider(
                SessionDocumentWrite {
                    session: &session,
                    expected_revision: AgentWorkspaceRevision::Missing,
                },
                Some(ProviderDocumentWrite {
                    provider: &provider_session,
                    expected_revision: AgentWorkspaceRevision::Missing,
                }),
                endpoint,
                None,
                WorkspaceSnapshotInput {
                    target_session_id: None,
                    output: "",
                    max_bytes: DEFAULT_SNAPSHOT_BYTES,
                    truncated: false,
                    redacted: false,
                },
                cancellation,
            )
            .await?;

        let created = self
            .start_agent_terminal(
                AgentTerminalStartRequest {
                    session: &session,
                    launch: &session.launch,
                    endpoint,
                    preallocated_session_id: None,
                    resume_admission: None,
                    initial_palette,
                },
                cancellation,
            )
            .await?;
        *terminal = Some(created.clone());
        let (resolution, target) = self
            .resolve_target_inner(&mut session, &mut session_revision, cancellation)
            .await?;
        let (snapshot, redacted) = self.capture_target_snapshot(target.as_ref()).await?;
        let output = snapshot
            .as_ref()
            .map(|snapshot| snapshot.text.as_str())
            .unwrap_or_default();
        self.persist_workspace(
            SessionDocumentWrite {
                session: &session,
                expected_revision: session_revision,
            },
            endpoint,
            Some(&created),
            WorkspaceSnapshotInput {
                target_session_id: None,
                output,
                max_bytes: DEFAULT_SNAPSHOT_BYTES,
                truncated: snapshot.as_ref().is_some_and(|snapshot| snapshot.truncated),
                redacted,
            },
            cancellation,
        )
        .await?;
        let _ = resolution;
        Ok(AgentSessionView {
            resume_capability: project_resume_capability(
                &session,
                &AgentProviderSessionStatus::Available(provider_session),
            ),
            session,
            terminal: Some(created),
            resume_recovery: None,
        })
    }

    /// Cancel the rollback of the newly created directories; if the cleanup fails, it will result in an unknown outcome. The interface will not show any false positives after cancellation.
    ///
    /// @author kongweiguang
    pub(super) async fn rollback_failed_creation(
        &self,
        id: AgentSessionId,
        terminal: Option<SessionInfo>,
        mut error: AppError,
    ) -> AppError {
        if let Some(terminal) = terminal
            && let Err(cleanup_error) = self
                .sessions
                .close_until(terminal.session_id, Instant::now() + AGENT_CLOSE_TIMEOUT)
                .await
        {
            return AppError::outcome_unknown_with_source(
                "Agent creation cleanup is incomplete; verify the existing session before retrying",
                error.with_source(cleanup_error),
            );
        }
        if error.public_code() != crate::PublicErrorCode::OutcomeUnknown
            && let Err(cleanup_error) = self.workspace.rollback_created_session_root(id).await
        {
            error = AppError::outcome_unknown_with_source(
                "Agent creation workspace cleanup is incomplete; verify it before retrying",
                error.with_source(cleanup_error),
            );
        }
        error
    }

    /// List the persistent sessions and mark the exited Active CLI as Stale based on the actual
    /// terminal registry. Recovery capability is an optional projection; normal metadata read
    /// failures should not render the entire historical list unusable.
    pub async fn list(&self, cancellation: CancellationToken) -> AppResult<Vec<AgentSessionView>> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent list was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent list was cancelled")?;
        let mut sessions = self
            .await_cancellable(&cancellation, |token| self.workspace.list_sessions(token))
            .await?;
        self.ensure_request_active(&cancellation, "Agent list was cancelled")?;
        let live = self.sessions.list(SessionFilter::default()).await?;
        let mut views = Vec::with_capacity(sessions.len());
        for snapshot in &mut sessions {
            self.ensure_request_active(&cancellation, "Agent list was cancelled")?;
            let terminal = find_agent_terminal(&live, &snapshot.session.agent_session_id);
            let resume_recovery = self
                .resume_recovery_for_view(&snapshot.session, terminal.as_ref(), &cancellation)
                .await?;
            if resume_recovery.is_none() {
                self.reconcile_cli_state(snapshot, terminal.as_ref(), &cancellation)
                    .await?;
            }
            let resume_capability = self
                .read_resume_capability(&snapshot.session, &cancellation)
                .await?;
            views.push(AgentSessionView {
                session: snapshot.session.clone(),
                terminal,
                resume_recovery,
                resume_capability,
            });
        }
        Ok(views)
    }

    /// Read the specified AgentSessionId and only associate with terminals in the running state
    /// that match the associated fields exactly. If the recovery capability is uncertain, session
    /// details will still be returned, and the UI will hide the entry for continued use.
    pub async fn get(
        &self,
        id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent lookup was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent lookup was cancelled")?;
        let mut snapshot = self.read_session(id.clone(), &cancellation).await?;
        let live = self.sessions.list(SessionFilter::default()).await?;
        let terminal = find_agent_terminal(&live, &id);
        let resume_recovery = self
            .resume_recovery_for_view(&snapshot.session, terminal.as_ref(), &cancellation)
            .await?;
        if resume_recovery.is_none() {
            self.reconcile_cli_state(&mut snapshot, terminal.as_ref(), &cancellation)
                .await?;
        }
        let resume_capability = self
            .read_resume_capability(&snapshot.session, &cancellation)
            .await?;
        Ok(AgentSessionView {
            session: snapshot.session,
            terminal,
            resume_recovery,
            resume_capability,
        })
    }

    /// Explicitly maintain session persistence based on the provider; regular checkpoints solidify the target ID, and unresolved recoveries still follow the original intention.
    ///
    /// @author kongweiguang
    pub async fn resume(
        &self,
        id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        self.resume_with_palette(id, None, cancellation).await
    }

    /// Apply the root color palette before creating a PTY for explicit recovery paths. This prevents the default color from being displayed during the first OSC query via the CLI.
    ///
    /// @author kongweiguang
    pub async fn resume_with_palette(
        &self,
        id: AgentSessionId,
        initial_palette: Option<TerminalPalette>,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        self.ensure_mcp_runtime_started(&cancellation).await?;
        let _gate = self
            .acquire_operation(&cancellation, "Agent resume was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent resume was cancelled")?;
        // A durable checkpoint is the first authority for this path: it prevents a restart or a
        // lost in-memory Pending entry from turning an uncertain attempt into a second CLI.
        let checkpoint = self.read_resume_checkpoint(&id, &cancellation).await?;
        let stored = self.read_session(id.clone(), &cancellation).await?;
        let session = stored.session.clone();
        let pending = self.pending_resume(&id).await;
        if let Some(checkpoint) = checkpoint {
            return self
                .reconcile_durable_resume_checkpoint(
                    &id,
                    checkpoint,
                    pending,
                    stored,
                    &cancellation,
                )
                .await;
        }
        if let Some(pending) = pending {
            if let Some(view) = self
                .confirm_absent_committed_resume(&id, &pending, &stored, &cancellation)
                .await?
            {
                return Ok(view);
            }
            let live = self.sessions.list(SessionFilter::default()).await?;
            let terminal = find_agent_terminal(&live, &id);
            return Ok(AgentSessionView {
                resume_capability: self.read_resume_capability(&session, &cancellation).await?,
                session,
                terminal,
                resume_recovery: Some(AgentResumeRecovery {
                    terminal_session_id: pending.recovery.terminal_session_id,
                    status: AgentResumeRecoveryStatus::Unknown,
                }),
            });
        }
        if session.status == AgentSessionStatus::Archived {
            return Err(AppError::conflict("Archived Agent session cannot resume"));
        }
        let live = self.sessions.list(SessionFilter::default()).await?;
        let terminal = find_agent_terminal(&live, &id);
        if let Some(terminal) = terminal
            && terminal_has_live_owner(&terminal)
        {
            if terminal.lifecycle != SessionLifecycle::Running {
                return Err(AppError::conflict(
                    "Agent CLI is starting or closing; wait for the existing owner before resuming",
                ));
            }
            let recovery =
                (session.status != AgentSessionStatus::Active).then(|| AgentResumeRecovery {
                    terminal_session_id: terminal.session_id.clone(),
                    status: AgentResumeRecoveryStatus::Unknown,
                });
            let resume_capability = self.read_resume_capability(&session, &cancellation).await?;
            return Ok(AgentSessionView {
                session,
                terminal: Some(terminal),
                resume_recovery: recovery,
                resume_capability,
            });
        }

        let endpoint = self.endpoint().await?;
        let provider_snapshot = self
            .await_cancellable(&cancellation, |token| {
                self.workspace.read_provider_session(id.clone(), token)
            })
            .await?;
        let mut provider_session =
            provider_session_for_resume(&provider_snapshot.status, session.agent_id)?;
        let launch = self
            .launch_resolver
            .resolve_resume_launch(&provider_session, session.session_root.clone())
            .await?;
        let resumed_at = current_timestamp();
        let mut resumed_session = session.clone();
        ensure_session_target_binding_id(&mut resumed_session);
        resumed_session
            .mark_resumed(launch.clone(), resumed_at.clone())
            .map_err(domain_error)?;
        provider_session.last_resume_at = Some(resumed_at);

        // The recovery process will initiate a new CLI. It is necessary to refresh the read
        // instructions, provider configurations, and endpoint details before the checkpoint is
        // reached. This helps ensure that old global addresses or ports are no longer used. Only
        // the runtime documentation is updated here; the session/provider revision remains
        // unchanged. The CAS baseline from the prepare stage continues to be valid.
        self.refresh_resume_runtime_documents(&resumed_session, &endpoint, &cancellation)
            .await?;

        let attempt_id = Uuid::new_v4();
        let terminal_session_id = kerminal_domain::identity::SessionId::new();
        let prepared = self
            .await_cancellable(&cancellation, |token| {
                self.workspace.prepare_resume_checkpoint(
                    PrepareAgentResumeCheckpointRequest {
                        agent_session_id: id.clone(),
                        attempt_id,
                        terminal_session_id: terminal_session_id.clone(),
                        base_session_revision: stored.revision.clone(),
                        base_provider_revision: provider_snapshot.revision.clone(),
                        intended_session: resumed_session.clone(),
                        intended_provider: provider_session.clone(),
                    },
                    token,
                )
            })
            .await?;
        let pending = PendingAgentResume {
            recovery: AgentResumeRecovery {
                terminal_session_id: terminal_session_id.clone(),
                status: AgentResumeRecoveryStatus::Pending,
            },
            checkpoint: prepared.clone(),
            resumed_session: resumed_session.clone(),
            resumed_provider: provider_session.clone(),
            create_admission: ResumeCreateAdmission::new(id.clone(), &prepared),
        };
        self.remember_pending_resume(&id, pending.clone()).await;
        // prepare may complete after caller cancellation; recheck before any PTY side effect.
        self.ensure_request_active(&cancellation, "Agent resume was cancelled")?;

        let created = match self
            .start_agent_terminal(
                AgentTerminalStartRequest {
                    session: &session,
                    launch: &launch,
                    endpoint: &endpoint,
                    preallocated_session_id: Some(terminal_session_id.clone()),
                    resume_admission: Some(pending.create_admission.clone()),
                    initial_palette,
                },
                &cancellation,
            )
            .await
        {
            Ok(created) => created,
            Err(error) => {
                if pending.create_admission.state() == CreateAdmission::NotAdmitted
                    && error.public_code() == crate::PublicErrorCode::Cancelled
                {
                    return Err(error);
                }
                // A failed open has no safe implicit cleanup receipt; clear only if closing this
                // exact reserved ID succeeds and the checkpoint deletion is read back as absent.
                if pending.create_admission.state() == CreateAdmission::MayHaveStarted
                    && self
                        .sessions
                        .close_until(
                            terminal_session_id.clone(),
                            Instant::now() + AGENT_CLOSE_TIMEOUT,
                        )
                        .await
                        .is_ok()
                    && self
                        .clear_resume_checkpoint_confirmed(&id, &prepared, &cancellation)
                        .await
                {
                    self.clear_pending_resume(&id).await;
                    return Err(error);
                }
                self.set_pending_resume_status(&id, AgentResumeRecoveryStatus::Unknown)
                    .await;
                let live = self.sessions.list(SessionFilter::default()).await?;
                return Ok(AgentSessionView {
                    resume_capability: project_resume_capability(
                        &session,
                        &provider_snapshot.status,
                    ),
                    session,
                    terminal: find_agent_terminal(&live, &id),
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id,
                        status: AgentResumeRecoveryStatus::Unknown,
                    }),
                });
            }
        };
        if created.session_id != terminal_session_id
            || created.owner
                != (SessionOwner::Agent {
                    agent_session_id: id.clone(),
                })
            || created.lifecycle != SessionLifecycle::Running
        {
            let _ = self
                .sessions
                .close_until(
                    created.session_id.clone(),
                    Instant::now() + AGENT_CLOSE_TIMEOUT,
                )
                .await;
            self.set_pending_resume_status(&id, AgentResumeRecoveryStatus::Unknown)
                .await;
            return Ok(AgentSessionView {
                resume_capability: project_resume_capability(&session, &provider_snapshot.status),
                session,
                terminal: Some(created),
                resume_recovery: Some(AgentResumeRecovery {
                    terminal_session_id,
                    status: AgentResumeRecoveryStatus::Unknown,
                }),
            });
        }

        let committed = self
            .await_cancellable(&cancellation, |token| {
                self.workspace.commit_resume_checkpoint(
                    CommitAgentResumeCheckpointRequest {
                        agent_session_id: id.clone(),
                        prepared: prepared.clone(),
                        intended_session: resumed_session.clone(),
                        intended_provider: provider_session.clone(),
                    },
                    token,
                )
            })
            .await;
        let committed = match committed {
            Ok(committed)
                if committed.checkpoint.attempt_id == prepared.checkpoint.attempt_id
                    && committed.checkpoint.terminal_session_id
                        == prepared.checkpoint.terminal_session_id
                    && committed.checkpoint.base_session_revision
                        == prepared.checkpoint.base_session_revision
                    && committed.checkpoint.base_provider_revision
                        == prepared.checkpoint.base_provider_revision
                    && committed.checkpoint.intended_session_revision
                        == prepared.checkpoint.intended_session_revision
                    && committed.checkpoint.intended_provider_revision
                        == prepared.checkpoint.intended_provider_revision
                    && committed.checkpoint.phase == AgentResumeCheckpointPhase::Committed =>
            {
                committed
            }
            Ok(_) => {
                self.set_pending_resume_status(&id, AgentResumeRecoveryStatus::Unknown)
                    .await;
                return Ok(AgentSessionView {
                    resume_capability: project_resume_capability(
                        &session,
                        &provider_snapshot.status,
                    ),
                    session,
                    terminal: Some(created),
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id,
                        status: AgentResumeRecoveryStatus::Unknown,
                    }),
                });
            }
            Err(error) => {
                let status = recovery_status_for_error(&error);
                self.set_pending_resume_status(&id, status).await;
                return Ok(AgentSessionView {
                    resume_capability: project_resume_capability(
                        &session,
                        &provider_snapshot.status,
                    ),
                    session,
                    terminal: Some(created),
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id,
                        status,
                    }),
                });
            }
        };
        let mut committed_pending = pending;
        committed_pending.checkpoint = committed.clone();
        self.remember_pending_resume(&id, committed_pending.clone())
            .await;
        self.confirm_committed_resume_checkpoint(
            &id,
            committed,
            Some(&committed_pending),
            &session,
            &provider_snapshot.status,
            &cancellation,
        )
        .await
    }

    /// Priority was given to checking the original transactions with the “durable” attribute. When there are unresolved checkpoints, the information about the running exact owners remains unknown.
    ///
    /// @author kongweiguang
    pub async fn reconcile_resume(
        &self,
        id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        self.ensure_mcp_runtime_started(&cancellation).await?;
        let _gate = self
            .acquire_operation(&cancellation, "Agent recovery reconciliation was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent recovery reconciliation was cancelled")?;

        // Read the durable marker before session lifecycle or RAM state so a restarted process
        // cannot infer that an absent owner means the previous create/close was safely settled.
        let checkpoint = self.read_resume_checkpoint(&id, &cancellation).await?;
        let mut stored = self.read_session(id.clone(), &cancellation).await?;
        let pending = self.pending_resume(&id).await;
        if let Some(checkpoint) = checkpoint {
            return self
                .reconcile_durable_resume_checkpoint(
                    &id,
                    checkpoint,
                    pending,
                    stored,
                    &cancellation,
                )
                .await;
        }
        if let Some(pending) = pending {
            if let Some(view) = self
                .confirm_absent_committed_resume(&id, &pending, &stored, &cancellation)
                .await?
            {
                return Ok(view);
            }
            let live = self.sessions.list(SessionFilter::default()).await?;
            let terminal = find_agent_terminal(&live, &id);
            let resume_capability = self
                .read_resume_capability(&stored.session, &cancellation)
                .await?;
            return Ok(AgentSessionView {
                session: stored.session,
                terminal,
                resume_recovery: Some(AgentResumeRecovery {
                    terminal_session_id: pending.recovery.terminal_session_id,
                    status: AgentResumeRecoveryStatus::Unknown,
                }),
                resume_capability,
            });
        }
        if stored.session.status == AgentSessionStatus::Archived {
            return Err(AppError::conflict(
                "Archived Agent session has no pending resume to reconcile",
            ));
        }

        let live = self.sessions.list(SessionFilter::default()).await?;
        let terminal = find_agent_terminal(&live, &id);
        let resume_recovery = self
            .resume_recovery_for_view(&stored.session, terminal.as_ref(), &cancellation)
            .await?;
        let resume_capability = self
            .read_resume_capability(&stored.session, &cancellation)
            .await?;
        if resume_recovery.is_none() {
            self.reconcile_cli_state(&mut stored, terminal.as_ref(), &cancellation)
                .await?;
        }
        Ok(AgentSessionView {
            session: stored.session,
            terminal,
            resume_recovery,
            resume_capability,
        })
    }

    /// First, close the CLI and ensure that all resources are properly cleaned up. Then, only submit the archived status, to avoid persistent states being disguised as closed states.
    ///
    /// Archiving involves a purely local state transition process: no modifications are made to the
    /// description files, MCP configuration settings, or context documents. Therefore, it is not
    /// possible to rely on whether the current MCP listener is already running. Deleting historical
    /// records must also be successful when the listener is not fully ready. The actual creation,
    /// restoration, and derivation of new endpoints will trigger the MCP runtime automatically.
    ///
    /// @author kongweiguang
    pub async fn archive(
        &self,
        id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent archive was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent archive was cancelled")?;
        if self
            .read_resume_checkpoint(&id, &cancellation)
            .await?
            .is_some()
            || self.pending_resume(&id).await.is_some()
        {
            return Err(AppError::conflict(
                "Agent resume recovery must be reconciled before archiving",
            ));
        }
        let stored = self.read_session(id.clone(), &cancellation).await?;
        let resume_capability = self
            .read_resume_capability(&stored.session, &cancellation)
            .await?;
        let mut session = stored.session;
        let session_revision = stored.revision;
        if let Some(terminal) = self.find_agent_terminal(&id).await? {
            self.ensure_request_active(&cancellation, "Agent archive was cancelled")?;
            self.sessions
                .close_until(terminal.session_id, Instant::now() + AGENT_CLOSE_TIMEOUT)
                .await?;
        }
        session.archive(current_timestamp());
        // Only the session documentation is written down: After archiving, the workspace remains as
        // a historical record. The original context and documentation will no longer be used, and
        // should not be cleared or altered during the archiving process.
        self.persist_session_only(&session, session_revision, &cancellation)
            .await?;
        Ok(AgentSessionView {
            session,
            terminal: None,
            resume_recovery: None,
            resume_capability,
        })
    }

    /// Only the target binding is explicitly updated. For targets of the same generation with the same target, the ID is retained. For targets of lower generations that conflict or become invalid, no automatic re-binding occurs.
    ///
    /// @author kongweiguang
    pub async fn bind_preferred_target(
        &self,
        id: AgentSessionId,
        mut binding: AgentTargetBinding,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent target binding was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent target binding was cancelled")?;
        let stored = self.read_session(id.clone(), &cancellation).await?;
        self.ensure_resume_recovery_resolved_before_mutation(&stored.session, &cancellation)
            .await?;
        let resume_capability = self
            .read_resume_capability(&stored.session, &cancellation)
            .await?;
        let mut session = stored.session;
        ensure_target_binding_id(&mut binding, session.target.as_ref());
        self.validate_target_binding(&binding, &cancellation)
            .await?;
        let endpoint = self.endpoint().await?;
        let mut session_revision = stored.revision;
        session
            .bind_preferred_target(binding, current_timestamp())
            .map_err(domain_error)?;
        let (_resolution, target) = self
            .resolve_target_inner(&mut session, &mut session_revision, &cancellation)
            .await?;
        let terminal = self
            .persist_resolved_target_workspace(
                &session,
                session_revision,
                &endpoint,
                target.as_ref(),
                &cancellation,
            )
            .await?;
        let resume_recovery = self
            .resume_recovery_for_view(&session, terminal.as_ref(), &cancellation)
            .await?;
        Ok(AgentSessionView {
            session,
            terminal,
            resume_recovery,
            resume_capability,
        })
    }

    /// Returns the actual operating status of the connected device. If there is no connection, or if the status is set to “stale” or “closed”, no other devices will be listed as alternatives.
    ///
    /// @author kongweiguang
    pub async fn resolve_preferred_target(
        &self,
        id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetResolution> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent target resolution was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent target resolution was cancelled")?;
        let stored = self.read_session(id, &cancellation).await?;
        self.ensure_resume_recovery_resolved_before_mutation(&stored.session, &cancellation)
            .await?;
        let mut session = stored.session;
        let mut session_revision = stored.revision;
        let (resolution, target) = self
            .resolve_target_inner(&mut session, &mut session_revision, &cancellation)
            .await?;
        let endpoint = self.endpoint().await?;
        let _terminal = self
            .persist_resolved_target_workspace(
                &session,
                session_revision,
                &endpoint,
                target.as_ref(),
                &cancellation,
            )
            .await?;
        Ok(resolution)
    }

    /// Unify the captured bounded masking snapshots as the preferred target, and write them back to
    /// the workspace document. This avoids the need for separate snapshot rewrites for both binding
    /// and resolution paths, thereby preventing semantic drift.
    ///
    /// @author kongweiguang
    async fn persist_resolved_target_workspace(
        &self,
        session: &AgentSession,
        expected_revision: AgentWorkspaceRevision,
        endpoint: &str,
        target: Option<&SessionInfo>,
        cancellation: &CancellationToken,
    ) -> AppResult<Option<SessionInfo>> {
        let live = self.sessions.list(SessionFilter::default()).await?;
        let terminal = find_agent_terminal(&live, &session.agent_session_id);
        let (snapshot, redacted) = self.capture_target_snapshot(target).await?;
        self.persist_workspace(
            SessionDocumentWrite {
                session,
                expected_revision,
            },
            endpoint,
            terminal.as_ref(),
            WorkspaceSnapshotInput {
                target_session_id: None,
                output: snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.text.as_str())
                    .unwrap_or_default(),
                max_bytes: DEFAULT_SNAPSHOT_BYTES,
                truncated: snapshot.as_ref().is_some_and(|snapshot| snapshot.truncated),
                redacted,
            },
            cancellation,
        )
        .await?;
        Ok(terminal)
    }

    /// Read the masked terminal snapshot according to the specified upper limit, and ensure that
    /// the invalid target and the Agent CLI status are independent of each other. Reuse the same
    /// provider snapshot for restoration capabilities, avoiding different judgments on capabilities
    /// based on the context and session list.
    ///
    /// @author kongweiguang
    pub async fn target_context(
        &self,
        id: AgentSessionId,
        max_snapshot_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetContext> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent context request was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent context request was cancelled")?;
        if max_snapshot_bytes == 0 || max_snapshot_bytes > MAX_SNAPSHOT_BYTES {
            return Err(AppError::invalid(
                "Agent snapshot limit must be between 1 and 1048576",
            ));
        }
        let mut stored = self.read_session(id.clone(), &cancellation).await?;
        let live = self.sessions.list(SessionFilter::default()).await?;
        let terminal = find_agent_terminal(&live, &id);
        let provider_snapshot = self
            .await_cancellable(&cancellation, |token| {
                self.workspace.read_provider_session(id.clone(), token)
            })
            .await?;
        let recovery_before_target_resolution = self
            .resume_recovery_for_view(&stored.session, terminal.as_ref(), &cancellation)
            .await?;
        if recovery_before_target_resolution.is_none() {
            self.reconcile_cli_state(&mut stored, terminal.as_ref(), &cancellation)
                .await?;
        }
        let mut session = stored.session.clone();
        let mut session_revision = stored.revision;
        let (target, resolved) = if recovery_before_target_resolution.is_some() {
            let binding = session
                .target
                .clone()
                .unwrap_or_else(|| AgentTargetBinding::unbound(0));
            (
                AgentTargetResolution {
                    agent_session_id: session.agent_session_id.clone(),
                    status: binding.live_status,
                    binding,
                    resolved_session_id: None,
                    observed_at_ms: current_epoch_millis()?,
                },
                None,
            )
        } else {
            self.resolve_target_inner(&mut session, &mut session_revision, &cancellation)
                .await?
        };
        let resume_recovery = if recovery_before_target_resolution.is_some() {
            recovery_before_target_resolution
        } else {
            self.resume_recovery_for_view(&session, terminal.as_ref(), &cancellation)
                .await?
        };
        let (snapshot, redacted, captured_bytes) = self
            .capture_target_snapshot_with_limit(resolved.as_ref(), max_snapshot_bytes)
            .await?;
        if resume_recovery.is_none() {
            let endpoint = self.endpoint().await?;
            self.persist_workspace(
                SessionDocumentWrite {
                    session: &session,
                    expected_revision: session_revision,
                },
                &endpoint,
                terminal.as_ref(),
                WorkspaceSnapshotInput {
                    target_session_id: None,
                    output: snapshot
                        .as_ref()
                        .map(|snapshot| snapshot.text.as_str())
                        .unwrap_or_default(),
                    max_bytes: max_snapshot_bytes,
                    truncated: snapshot.as_ref().is_some_and(|snapshot| snapshot.truncated),
                    redacted,
                },
                &cancellation,
            )
            .await?;
        }
        let resume_capability = project_resume_capability(&session, &provider_snapshot.status);
        let record = self
            .project_session_record(&session, provider_snapshot, resume_recovery, &cancellation)
            .await?;
        Ok(AgentTargetContext {
            session: AgentSessionView {
                session,
                terminal,
                resume_recovery: record.resume_recovery.clone(),
                resume_capability,
            },
            record,
            target,
            snapshot,
            captured_bytes,
            redacted,
        })
    }

    /// Generate a short-lifecycle masking text preview for the specified agent. Only verify the existence of the session, without parsing the target or writing to the workspace.
    ///
    /// @author kongweiguang
    pub async fn preview_text(
        &self,
        agent_session_id: AgentSessionId,
        text: String,
        max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextPreview> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent text preview was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent text preview was cancelled")?;
        let stored = self.read_session(agent_session_id, &cancellation).await?;
        if stored.session.status == AgentSessionStatus::Archived {
            return Err(AppError::conflict(
                "Archived Agent session cannot preview text",
            ));
        }
        self.ensure_request_active(&cancellation, "Agent text preview was cancelled")?;
        project_agent_text_preview(text, max_bytes)
    }

    /// First, read-back the unresolved issues within the Agent operation gate. Then, verify the running owner/generation, and finally submit a single Paste+Enter operation.
    ///
    /// @author kongweiguang
    pub async fn send_command_block_text(
        &self,
        request: SendAgentCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextSubmissionReceipt> {
        let SendAgentCommandRequest {
            agent_session_id,
            terminal_session_id,
            expected_session_generation,
            text,
        } = request;
        let submission = AgentTerminalSubmissionRequest {
            session_id: terminal_session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            expected_session_generation,
            text,
        };
        submission.validate()?;
        validate_agent_text_is_reviewed(&submission.text)?;

        let _gate = self
            .acquire_operation(&cancellation, "Agent text submission was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent text submission was cancelled")?;
        let stored = self
            .read_session(agent_session_id.clone(), &cancellation)
            .await?;
        if stored.session.status != AgentSessionStatus::Active {
            return Err(AppError::conflict("Agent session is not active"));
        }

        let live = self.sessions.list(SessionFilter::default()).await?;
        let current_agent_terminal = find_agent_terminal(&live, &agent_session_id);
        if let Some(recovery) = self
            .resume_recovery_for_view(
                &stored.session,
                current_agent_terminal.as_ref(),
                &cancellation,
            )
            .await?
        {
            let context = match recovery.status {
                AgentResumeRecoveryStatus::Pending => {
                    "Agent resume metadata is pending confirmation; query the session before sending"
                }
                AgentResumeRecoveryStatus::Unknown => {
                    "Agent resume outcome is unknown; query the session before sending"
                }
            };
            return Err(AppError::outcome_unknown(context));
        }

        let terminal = live
            .iter()
            .find(|candidate| candidate.session_id == terminal_session_id)
            .ok_or_else(|| AppError::not_found("Agent CLI session not found"))?;
        if terminal.lifecycle != SessionLifecycle::Running
            || terminal.owner
                != (SessionOwner::Agent {
                    agent_session_id: agent_session_id.clone(),
                })
        {
            return Err(AppError::conflict(
                "Specified terminal is not the running CLI for this Agent",
            ));
        }

        let snapshot = self
            .sessions
            .command_block_snapshot(terminal_session_id.clone(), &cancellation)
            .await?;
        if snapshot.session_id != terminal_session_id
            || snapshot.session_generation != expected_session_generation
        {
            return Err(AppError::conflict(
                "Agent CLI session generation changed; refresh the preview before sending",
            ));
        }
        self.ensure_request_active(&cancellation, "Agent text submission was cancelled")?;

        // After entering the writer, do not select/drop Future; the adapter is responsible for distinguishing between canceled operations and unknown ACKs. The caller must not replay these operations.
        let receipt = self
            .sessions
            .write_agent_submission(submission, cancellation)
            .await?;
        Ok(AgentTextSubmissionReceipt {
            acknowledged_bytes: receipt.acknowledged_bytes,
        })
    }

    /// The actual output is subjected to secondary masking before being written to the snapshot. The sessions that were frozen before verification are restored, thereby preventing any changes to the original transaction baseline.
    ///
    /// @author kongweiguang
    pub async fn record_terminal_snapshot(
        &self,
        request: AgentTerminalSnapshotRequest,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent snapshot write was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent snapshot write was cancelled")?;
        if request.max_bytes == 0
            || request.max_bytes > MAX_SNAPSHOT_BYTES
            || request.output.len() > request.max_bytes
        {
            return Err(AppError::invalid(
                "Agent snapshot exceeds its declared byte limit",
            ));
        }
        let stored = self
            .read_session(request.agent_session_id.clone(), &cancellation)
            .await?;
        self.ensure_resume_recovery_resolved_before_mutation(&stored.session, &cancellation)
            .await?;
        let session = stored.session;
        let session_revision = stored.revision;
        if session.status != AgentSessionStatus::Active {
            return Err(AppError::conflict("Agent session is not active"));
        }
        let live = self.sessions.list(SessionFilter::default()).await?;
        if !find_agent_terminal(&live, &request.agent_session_id)
            .as_ref()
            .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
        {
            return Err(AppError::conflict("Agent CLI session is not running"));
        }
        let target = live
            .iter()
            .find(|terminal| terminal.session_id == request.target_session_id)
            .filter(|terminal| {
                terminal.lifecycle == SessionLifecycle::Running
                    && !matches!(terminal.owner, SessionOwner::Agent { .. })
            })
            .ok_or_else(|| AppError::not_found("Terminal snapshot target not found"))?;
        let (safe, newly_redacted) = redact_terminal_text(&request.output);
        let (output, truncated) = truncate_utf8(&safe, request.max_bytes);
        let redacted = request.redacted || newly_redacted;
        let endpoint = self.endpoint().await?;
        let agent_terminal = find_agent_terminal(&live, &request.agent_session_id);
        // The specified target only needs to write the snapshot metadata; it does not need to modify the Agent’s default binding or trigger any cross-session fallback mechanisms.
        self.persist_workspace(
            SessionDocumentWrite {
                session: &session,
                expected_revision: session_revision,
            },
            &endpoint,
            agent_terminal.as_ref(),
            WorkspaceSnapshotInput {
                target_session_id: Some(&target.session_id),
                output: &output,
                max_bytes: request.max_bytes,
                truncated: request.truncated || truncated,
                redacted,
            },
            &cancellation,
        )
        .await?;
        Ok(())
    }

    /// Read a session with an accurate ID and reject any future schema or corrupted records at the storage boundary.
    pub(super) async fn read_session(
        &self,
        id: AgentSessionId,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentWorkspaceSessionSnapshot> {
        self.await_cancellable(cancellation, |token| self.workspace.read_session(id, token))
            .await
    }

    /// Read security records from the fixed storage boundary; the provider snapshot is also used for recovery verification. Damaged documents only provide stable diagnostics.
    async fn project_session_record(
        &self,
        session: &AgentSession,
        provider_snapshot: AgentProviderSessionSnapshot,
        resume_recovery: Option<AgentResumeRecovery>,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentSessionRecordProjection> {
        self.ensure_request_active(cancellation, "Agent record lookup was cancelled")?;
        let mut diagnostics = Vec::new();
        let provider = match &provider_snapshot.status {
            AgentProviderSessionStatus::Available(provider) => Some(provider.clone()),
            AgentProviderSessionStatus::Missing => {
                diagnostics.push(record_diagnostic(
                    Some(provider_snapshot.path.clone()),
                    "invalidProvider",
                    "Provider metadata is missing",
                ));
                None
            }
            AgentProviderSessionStatus::Malformed => {
                diagnostics.push(record_diagnostic(
                    Some(provider_snapshot.path.clone()),
                    "invalidProvider",
                    "Provider metadata is malformed",
                ));
                None
            }
            AgentProviderSessionStatus::UnsupportedSchemaVersion(version) => {
                diagnostics.push(record_diagnostic(
                    Some(provider_snapshot.path.clone()),
                    "invalidProvider",
                    &format!("Provider schema version {version} is unsupported"),
                ));
                None
            }
            AgentProviderSessionStatus::ProviderMismatch => {
                diagnostics.push(record_diagnostic(
                    Some(provider_snapshot.path.clone()),
                    "invalidProvider",
                    "Provider metadata does not match the Agent session",
                ));
                None
            }
        };

        let target_binding = self
            .read_record_context::<StoredTargetBindingContext>(
                session,
                AgentWorkspaceDocumentKind::TargetBindingContext,
                cancellation,
                &mut diagnostics,
                "invalidTargetBinding",
                "Target binding context is malformed",
            )
            .await?
            .map(StoredTargetBindingContext::into_projection);
        let mcp_endpoint = self
            .read_record_context::<StoredMcpEndpointContext>(
                session,
                AgentWorkspaceDocumentKind::McpEndpointContext,
                cancellation,
                &mut diagnostics,
                "invalidMcpEndpoint",
                "MCP endpoint context is malformed",
            )
            .await?
            .map(StoredMcpEndpointContext::into_projection);

        let root = Path::new(&session.session_root);
        let context = root.join("context");
        let paths = AgentSessionPathsProjection {
            workspace_root: session.workspace_root.clone(),
            session_root: session.session_root.clone(),
            session_toml: root.join("session.toml").to_string_lossy().into_owned(),
            provider_toml: provider_snapshot.path,
            context: AgentSessionContextPathsProjection {
                target_binding_json: context
                    .join("target-binding.json")
                    .to_string_lossy()
                    .into_owned(),
                mcp_endpoint_json: context
                    .join("mcp-endpoint.json")
                    .to_string_lossy()
                    .into_owned(),
                terminal_snapshot_json: context
                    .join("terminal-snapshot.json")
                    .to_string_lossy()
                    .into_owned(),
                workspace_snapshot_json: context
                    .join("workspace-snapshot.json")
                    .to_string_lossy()
                    .into_owned(),
            },
        };
        Ok(AgentSessionRecordProjection {
            session: AgentSessionRecordSessionProjection {
                schema_version: session.schema_version,
                agent_session_id: session.agent_session_id.to_string(),
                agent_id: session.agent_id,
                launcher_key: session
                    .launcher_key
                    .as_ref()
                    .map(|key| key.as_str().to_owned()),
                title: session.title.clone(),
                created_at: session.created_at.clone(),
                updated_at: session.updated_at.clone(),
                status: session.status,
                workspace_root: session.workspace_root.clone(),
                session_root: session.session_root.clone(),
                launch: AgentSessionLaunchProjection {
                    command_label: session.launch.command_label.clone(),
                    shell: session.launch.shell.clone(),
                    args: session.launch.args.clone(),
                    cwd: session.launch.cwd.clone(),
                },
                scope: session.scope.clone(),
                target: session.target.clone(),
            },
            provider,
            resume_recovery,
            target_binding,
            mcp_endpoint,
            paths,
            diagnostics,
        })
    }

    /// Only the fixed context documents generated by the application are decoded. Any missing or corrupted documents are treated as diagnostic issues and never assigned default values.
    async fn read_record_context<T: for<'de> Deserialize<'de>>(
        &self,
        session: &AgentSession,
        kind: AgentWorkspaceDocumentKind,
        cancellation: &CancellationToken,
        diagnostics: &mut Vec<AgentSessionRecordDiagnostic>,
        diagnostic_code: &'static str,
        diagnostic_message: &'static str,
    ) -> AppResult<Option<T>> {
        let snapshot = self
            .await_cancellable(cancellation, |token| {
                self.workspace
                    .read_document(session.agent_session_id.clone(), kind, token)
            })
            .await?;
        let Some(contents) = snapshot.contents else {
            return Ok(None);
        };
        let value = match serde_json::from_str::<serde_json::Value>(&contents) {
            Ok(value) => value,
            Err(error) => {
                tracing::debug!(%error, ?kind, "Agent record context cannot be decoded");
                diagnostics.push(record_diagnostic(
                    Some(context_path(session, kind)),
                    diagnostic_code,
                    diagnostic_message,
                ));
                return Ok(None);
            }
        };
        if value.as_object().is_some_and(|object| {
            object.contains_key("schema_version") || object.contains_key("agent_session_id")
        }) {
            diagnostics.push(record_diagnostic(
                Some(context_path(session, kind)),
                diagnostic_code,
                "Agent context uses a legacy header; run the one-time data migration",
            ));
            return Ok(None);
        }
        let schema_version = value
            .get("schemaVersion")
            .and_then(serde_json::Value::as_u64);
        let document_session_id = value
            .get("agentSessionId")
            .and_then(serde_json::Value::as_str);
        if schema_version != Some(1)
            || document_session_id != Some(session.agent_session_id.as_str())
        {
            diagnostics.push(record_diagnostic(
                Some(context_path(session, kind)),
                diagnostic_code,
                "Agent context does not match the current session schema or identity",
            ));
            return Ok(None);
        }
        match serde_json::from_value::<T>(value) {
            Ok(document) => Ok(Some(document)),
            Err(error) => {
                tracing::debug!(%error, ?kind, "Agent record context cannot be decoded");
                diagnostics.push(record_diagnostic(
                    Some(context_path(session, kind)),
                    diagnostic_code,
                    diagnostic_message,
                ));
                Ok(None)
            }
        }
    }

    /// Only agents whose owners match those in the unified SessionService list are considered. Duplicate terminal IDs are not stored in the cache.
    async fn find_agent_terminal(&self, id: &AgentSessionId) -> AppResult<Option<SessionInfo>> {
        let live = self.sessions.list(SessionFilter::default()).await?;
        Ok(find_agent_terminal(&live, id))
    }

    /// Before creation, verify that the Ready binding indeed points to a running UI terminal.
    pub(super) async fn validate_target_binding(
        &self,
        binding: &AgentTargetBinding,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        binding.validate().map_err(domain_error)?;
        if binding.live_status != AgentTargetLiveStatus::Ready {
            return Ok(());
        }
        let id = binding
            .terminal_session_id
            .as_ref()
            .ok_or_else(|| AppError::invalid("ready Agent target requires a session id"))?;
        let live = self.sessions.list(SessionFilter::default()).await?;
        self.ensure_request_active(cancellation, "Agent target binding was cancelled")?;
        let target = live
            .into_iter()
            .find(|session| &session.session_id == id)
            .ok_or_else(|| AppError::not_found("Agent preferred target not found"))?;
        if target.lifecycle != SessionLifecycle::Running
            || !matches!(target.owner, SessionOwner::Ui { .. })
        {
            return Err(AppError::conflict(
                "Agent preferred target is not a running UI terminal",
            ));
        }
        Ok(())
    }

    /// Parse the target state using a precise SessionId. Only those old bindings that are still valid will be updated, and the changes will be reflected back through the original revision CAS.
    async fn resolve_target_inner(
        &self,
        session: &mut AgentSession,
        session_revision: &mut AgentWorkspaceRevision,
        cancellation: &CancellationToken,
    ) -> AppResult<(AgentTargetResolution, Option<SessionInfo>)> {
        self.ensure_request_active(cancellation, "Agent target resolution was cancelled")?;
        let binding_identity_changed = session
            .target
            .as_mut()
            .is_some_and(|binding| ensure_target_binding_id(binding, None));
        if binding_identity_changed {
            *session_revision = self
                .persist_session_only(session, session_revision.clone(), cancellation)
                .await?;
        }
        let observed_at_ms = current_epoch_millis()?;
        let binding = session
            .target
            .clone()
            .unwrap_or_else(|| AgentTargetBinding::unbound(0));
        let Some(requested_id) = binding.terminal_session_id.clone() else {
            return Ok((
                AgentTargetResolution {
                    agent_session_id: session.agent_session_id.clone(),
                    binding: binding.clone(),
                    resolved_session_id: None,
                    status: binding.live_status,
                    observed_at_ms,
                },
                None,
            ));
        };
        if binding.live_status != AgentTargetLiveStatus::Ready {
            return Ok((
                AgentTargetResolution {
                    agent_session_id: session.agent_session_id.clone(),
                    binding: binding.clone(),
                    resolved_session_id: None,
                    status: binding.live_status,
                    observed_at_ms,
                },
                None,
            ));
        }

        let live = self.sessions.list(SessionFilter::default()).await?;
        let found = live
            .into_iter()
            .find(|terminal| terminal.session_id == requested_id);
        let (status, resolved) = match found {
            Some(terminal)
                if terminal.lifecycle == SessionLifecycle::Running
                    && matches!(terminal.owner, SessionOwner::Ui { .. }) =>
            {
                (AgentTargetLiveStatus::Ready, Some(terminal))
            }
            Some(terminal)
                if matches!(
                    terminal.lifecycle,
                    SessionLifecycle::Exited | SessionLifecycle::Closed | SessionLifecycle::Failed
                ) =>
            {
                (AgentTargetLiveStatus::Closed, None)
            }
            _ => (AgentTargetLiveStatus::Stale, None),
        };
        if status != AgentTargetLiveStatus::Ready
            && binding.live_status == AgentTargetLiveStatus::Ready
        {
            session
                .mark_target_stale(status, current_timestamp())
                .map_err(domain_error)?;
            *session_revision = self
                .persist_session_only(session, session_revision.clone(), cancellation)
                .await?;
        }
        let next_binding = session.target.clone().unwrap_or(binding);
        Ok((
            AgentTargetResolution {
                agent_session_id: session.agent_session_id.clone(),
                binding: next_binding,
                resolved_session_id: resolved
                    .as_ref()
                    .map(|terminal| terminal.session_id.clone()),
                status,
                observed_at_ms,
            },
            resolved,
        ))
    }

    /// It is read and masked by the restricted text snapshot interface of the engine, and no text is derived from the render data.
    async fn capture_target_snapshot(
        &self,
        target: Option<&SessionInfo>,
    ) -> AppResult<(Option<PlainTextSnapshot>, bool)> {
        let (snapshot, redacted, _) = self
            .capture_target_snapshot_with_limit(target, DEFAULT_SNAPSHOT_BYTES)
            .await?;
        Ok((snapshot, redacted))
    }

    /// Read the plain text of the same target by byte limit, perform sensitive replacement, and then clip it again to accurately report the truncation status.
    async fn capture_target_snapshot_with_limit(
        &self,
        target: Option<&SessionInfo>,
        max_bytes: usize,
    ) -> AppResult<(Option<PlainTextSnapshot>, bool, usize)> {
        let Some(target) = target else {
            return Ok((None, false, 0));
        };
        let mut snapshot = self
            .sessions
            .plaintext_snapshot(
                target.session_id.clone(),
                PlainTextSnapshotRequest {
                    include_scrollback: true,
                    max_lines: 2000,
                    max_bytes: Some(max_bytes),
                },
            )
            .await?;
        let captured_bytes = snapshot.text.len();
        let (safe, redacted) = redact_terminal_text(&snapshot.text);
        let (text, truncated_by_redaction) = truncate_utf8(&safe, max_bytes);
        if truncated_by_redaction {
            snapshot.line_count = text.lines().count();
        }
        snapshot.text = text;
        snapshot.truncated |= truncated_by_redaction;
        Ok((Some(snapshot), redacted, captured_bytes))
    }

    /// Durable markers take precedence over RAM and terminal lists. When precise recovery mechanisms are not available, only “Unknown” markers will be displayed, and writing operations will be blocked.
    ///
    /// @author kongweiguang
    pub(super) async fn resume_recovery_for_view(
        &self,
        session: &AgentSession,
        terminal: Option<&SessionInfo>,
        cancellation: &CancellationToken,
    ) -> AppResult<Option<AgentResumeRecovery>> {
        if let Some(checkpoint) = self
            .read_resume_checkpoint(&session.agent_session_id, cancellation)
            .await?
        {
            return Ok(Some(AgentResumeRecovery {
                terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                status: AgentResumeRecoveryStatus::Unknown,
            }));
        }
        let pending = self.pending_resume(&session.agent_session_id).await;
        if let Some(pending) = pending {
            self.set_pending_resume_status(
                &session.agent_session_id,
                AgentResumeRecoveryStatus::Unknown,
            )
            .await;
            return Ok(Some(AgentResumeRecovery {
                terminal_session_id: pending.recovery.terminal_session_id,
                status: AgentResumeRecoveryStatus::Unknown,
            }));
        }
        Ok(terminal
            .filter(|terminal| {
                terminal_has_live_owner(terminal) && session.status != AgentSessionStatus::Active
            })
            .map(|terminal| AgentResumeRecovery {
                terminal_session_id: terminal.session_id.clone(),
                status: AgentResumeRecoveryStatus::Unknown,
            }))
    }

    /// If the read recovery fails, only this field will be downgraded. Even if the caller cancels or the application is closed, the error will still be returned according to the original query semantics.
    ///
    /// @author kongweiguang
    pub(super) async fn read_resume_capability(
        &self,
        session: &AgentSession,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentResumeCapability> {
        self.ensure_request_active(
            cancellation,
            "Agent resume capability projection was cancelled",
        )?;
        let provider = self
            .await_cancellable(cancellation, |token| {
                self.workspace
                    .read_provider_session(session.agent_session_id.clone(), token)
            })
            .await
            .map(|provider| provider.status);
        let capability = project_resume_capability_result(session, provider)?;
        self.ensure_request_active(
            cancellation,
            "Agent resume capability projection was cancelled",
        )?;
        Ok(capability)
    }

    /// Only after the recovery decision is finalized can the agent metadata be rewritten. This prevents any conflicts with transactions related to the same session/provider.
    ///
    /// @author kongweiguang
    pub(super) async fn ensure_resume_recovery_resolved_before_mutation(
        &self,
        session: &AgentSession,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let live = self.sessions.list(SessionFilter::default()).await?;
        let terminal = find_agent_terminal(&live, &session.agent_session_id);
        if self
            .resume_recovery_for_view(session, terminal.as_ref(), cancellation)
            .await?
            .is_some()
        {
            return Err(AppError::conflict(
                "Agent resume recovery must be reconciled before metadata can change",
            ));
        }
        Ok(())
    }

    /// Prioritize reading the currently loaded checkpoint. Storage errors cannot be resolved as “no recoveries to check”.
    ///
    /// @author kongweiguang
    async fn read_resume_checkpoint(
        &self,
        id: &AgentSessionId,
        cancellation: &CancellationToken,
    ) -> AppResult<Option<AgentResumeCheckpointSnapshot>> {
        self.await_cancellable(cancellation, |token| {
            self.workspace.read_resume_checkpoint(id.clone(), token)
        })
        .await
    }

    /// Only retries the original commit when all of the following conditions are met: exact attempt, base CAS value, RAM usage requirements, and running owner match exactly those of the current state.
    ///
    /// @author kongweiguang
    async fn reconcile_durable_resume_checkpoint(
        &self,
        id: &AgentSessionId,
        checkpoint: AgentResumeCheckpointSnapshot,
        mut pending: Option<PendingAgentResume>,
        current: AgentWorkspaceSessionSnapshot,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentSessionView> {
        let provider = match self
            .await_cancellable(cancellation, |token| {
                self.workspace.read_provider_session(id.clone(), token)
            })
            .await
        {
            Ok(provider) => provider,
            Err(error) if error.public_code() == crate::PublicErrorCode::Cancelled => {
                return Err(error);
            }
            Err(error) => {
                tracing::debug!(%error, "Agent resume checkpoint provider read needs another check");
                self.set_pending_resume_status(id, AgentResumeRecoveryStatus::Unknown)
                    .await;
                return Ok(AgentSessionView {
                    resume_capability: AgentResumeCapability::MetadataUnavailable,
                    session: current.session,
                    terminal: None,
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                        status: AgentResumeRecoveryStatus::Unknown,
                    }),
                });
            }
        };
        let live = match self.sessions.list(SessionFilter::default()).await {
            Ok(live) => live,
            Err(error) => {
                tracing::debug!(%error, "Agent resume checkpoint owner read needs another check");
                self.set_pending_resume_status(id, AgentResumeRecoveryStatus::Unknown)
                    .await;
                return Ok(AgentSessionView {
                    resume_capability: project_resume_capability(
                        &current.session,
                        &provider.status,
                    ),
                    session: current.session,
                    terminal: None,
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                        status: AgentResumeRecoveryStatus::Unknown,
                    }),
                });
            }
        };
        let terminal = find_agent_terminal(&live, id);
        let exact_owner = live.iter().find(|terminal| {
            terminal.session_id == checkpoint.checkpoint.terminal_session_id
                && terminal.owner
                    == (SessionOwner::Agent {
                        agent_session_id: id.clone(),
                    })
        });
        let owner_running =
            exact_owner.is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running);
        let attempt_matches = pending.as_ref().is_some_and(|pending| {
            pending.checkpoint == checkpoint
                && checkpoint.checkpoint.phase == AgentResumeCheckpointPhase::Prepared
                && pending.create_admission.matches_checkpoint(id, &checkpoint)
                && pending.create_admission.state() == CreateAdmission::MayHaveStarted
        });

        // Only when this process can prove that the "create" operation was never admitted, can the explanation of "no owner" be interpreted as meaning that the original transaction has not been initiated or cleared yet.
        let not_admitted_attempt = pending.as_ref().is_some_and(|pending| {
            pending.checkpoint == checkpoint
                && checkpoint.checkpoint.phase == AgentResumeCheckpointPhase::Prepared
                && pending.create_admission.matches_checkpoint(id, &checkpoint)
                && pending.create_admission.state() == CreateAdmission::NotAdmitted
        });
        let exact_reserved_session_exists = live
            .iter()
            .any(|item| item.session_id == checkpoint.checkpoint.terminal_session_id);
        let has_live_agent_owner = live.iter().any(|item| {
            item.owner
                == (SessionOwner::Agent {
                    agent_session_id: id.clone(),
                })
                && matches!(
                    item.lifecycle,
                    SessionLifecycle::Starting
                        | SessionLifecycle::Running
                        | SessionLifecycle::Closing
                )
        });
        if not_admitted_attempt
            && current.revision == checkpoint.checkpoint.base_session_revision
            && provider.revision == checkpoint.checkpoint.base_provider_revision
            && !exact_reserved_session_exists
            && !has_live_agent_owner
            && self
                .clear_resume_checkpoint_confirmed(id, &checkpoint, cancellation)
                .await
        {
            self.clear_pending_resume(id).await;
            return Ok(AgentSessionView {
                resume_capability: project_resume_capability(&current.session, &provider.status),
                session: current.session,
                terminal,
                resume_recovery: None,
            });
        }

        if checkpoint.checkpoint.phase == AgentResumeCheckpointPhase::Prepared
            && attempt_matches
            && owner_running
            && current.revision == checkpoint.checkpoint.base_session_revision
            && provider.revision == checkpoint.checkpoint.base_provider_revision
            && let Some(pending) = pending.as_mut()
        {
            let committed = self
                .await_cancellable(cancellation, |token| {
                    self.workspace.commit_resume_checkpoint(
                        CommitAgentResumeCheckpointRequest {
                            agent_session_id: id.clone(),
                            prepared: checkpoint.clone(),
                            intended_session: pending.resumed_session.clone(),
                            intended_provider: pending.resumed_provider.clone(),
                        },
                        token,
                    )
                })
                .await;
            match committed {
                Ok(committed)
                    if committed.checkpoint.attempt_id == checkpoint.checkpoint.attempt_id
                        && committed.checkpoint.terminal_session_id
                            == checkpoint.checkpoint.terminal_session_id
                        && committed.checkpoint.base_session_revision
                            == checkpoint.checkpoint.base_session_revision
                        && committed.checkpoint.base_provider_revision
                            == checkpoint.checkpoint.base_provider_revision
                        && committed.checkpoint.intended_session_revision
                            == checkpoint.checkpoint.intended_session_revision
                        && committed.checkpoint.intended_provider_revision
                            == checkpoint.checkpoint.intended_provider_revision
                        && committed.checkpoint.phase == AgentResumeCheckpointPhase::Committed =>
                {
                    pending.checkpoint = committed.clone();
                    self.remember_pending_resume(id, pending.clone()).await;
                    return self
                        .confirm_committed_resume_checkpoint(
                            id,
                            committed,
                            Some(pending),
                            &current.session,
                            &provider.status,
                            cancellation,
                        )
                        .await;
                }
                Ok(_) => {}
                Err(error) => {
                    let status = recovery_status_for_error(&error);
                    self.set_pending_resume_status(id, status).await;
                    return Ok(AgentSessionView {
                        resume_capability: project_resume_capability(
                            &current.session,
                            &provider.status,
                        ),
                        session: current.session,
                        terminal,
                        resume_recovery: Some(AgentResumeRecovery {
                            terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                            status,
                        }),
                    });
                }
            }
        }

        if checkpoint.checkpoint.phase == AgentResumeCheckpointPhase::Committed {
            return self
                .confirm_committed_resume_checkpoint(
                    id,
                    checkpoint,
                    pending.as_ref(),
                    &current.session,
                    &provider.status,
                    cancellation,
                )
                .await;
        }

        self.set_pending_resume_status(id, AgentResumeRecoveryStatus::Unknown)
            .await;
        Ok(AgentSessionView {
            resume_capability: project_resume_capability(&current.session, &provider.status),
            session: current.session,
            terminal,
            resume_recovery: Some(AgentResumeRecovery {
                terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                status: AgentResumeRecoveryStatus::Unknown,
            }),
        })
    }

    /// After submission, it will be verified against the checkpoint hash and the exact running owner. Processes with unknown owners will not be removed due to absence of those processes.
    ///
    /// @author kongweiguang
    async fn confirm_committed_resume_checkpoint(
        &self,
        id: &AgentSessionId,
        checkpoint: AgentResumeCheckpointSnapshot,
        pending: Option<&PendingAgentResume>,
        fallback_session: &AgentSession,
        fallback_provider: &AgentProviderSessionStatus,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentSessionView> {
        let current = match self.read_session(id.clone(), cancellation).await {
            Ok(current) => current,
            Err(error) => {
                tracing::debug!(%error, "Agent resume session hash readback is unknown");
                self.set_pending_resume_status(id, AgentResumeRecoveryStatus::Unknown)
                    .await;
                let terminal = self
                    .sessions
                    .list(SessionFilter::default())
                    .await
                    .ok()
                    .and_then(|live| find_agent_terminal(&live, id));
                return Ok(AgentSessionView {
                    session: fallback_session.clone(),
                    terminal,
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                        status: AgentResumeRecoveryStatus::Unknown,
                    }),
                    resume_capability: project_resume_capability(
                        fallback_session,
                        fallback_provider,
                    ),
                });
            }
        };
        let provider = match self
            .await_cancellable(cancellation, |token| {
                self.workspace.read_provider_session(id.clone(), token)
            })
            .await
        {
            Ok(provider) => provider,
            Err(error) => {
                tracing::debug!(%error, "Agent resume provider hash readback is unknown");
                self.set_pending_resume_status(id, AgentResumeRecoveryStatus::Unknown)
                    .await;
                return Ok(AgentSessionView {
                    session: current.session,
                    terminal: None,
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                        status: AgentResumeRecoveryStatus::Unknown,
                    }),
                    resume_capability: AgentResumeCapability::MetadataUnavailable,
                });
            }
        };
        let live = match self.sessions.list(SessionFilter::default()).await {
            Ok(live) => live,
            Err(error) => {
                tracing::debug!(%error, "Agent resume exact owner readback is unknown");
                self.set_pending_resume_status(id, AgentResumeRecoveryStatus::Unknown)
                    .await;
                return Ok(AgentSessionView {
                    resume_capability: project_resume_capability(
                        &current.session,
                        &provider.status,
                    ),
                    session: current.session,
                    terminal: None,
                    resume_recovery: Some(AgentResumeRecovery {
                        terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                        status: AgentResumeRecoveryStatus::Unknown,
                    }),
                });
            }
        };
        let terminal = find_agent_terminal(&live, id);
        let exact_owner_running = live.iter().any(|terminal| {
            terminal.session_id == checkpoint.checkpoint.terminal_session_id
                && terminal.owner
                    == (SessionOwner::Agent {
                        agent_session_id: id.clone(),
                    })
                && terminal.lifecycle == SessionLifecycle::Running
        });
        let intended_revisions_match = current.revision
            == checkpoint.checkpoint.intended_session_revision
            && provider.revision == checkpoint.checkpoint.intended_provider_revision;
        let intended_objects_match = pending.is_none_or(|pending| {
            current.session == pending.resumed_session
                && matches!(
                    &provider.status,
                    AgentProviderSessionStatus::Available(actual)
                        if actual == &pending.resumed_provider
                )
        });
        if checkpoint.checkpoint.phase == AgentResumeCheckpointPhase::Committed
            && intended_revisions_match
            && intended_objects_match
            && exact_owner_running
            && self
                .clear_resume_checkpoint_confirmed(id, &checkpoint, cancellation)
                .await
        {
            self.clear_pending_resume(id).await;
            return Ok(AgentSessionView {
                resume_capability: project_resume_capability(&current.session, &provider.status),
                session: current.session,
                terminal,
                resume_recovery: None,
            });
        }

        self.set_pending_resume_status(id, AgentResumeRecoveryStatus::Unknown)
            .await;
        Ok(AgentSessionView {
            resume_capability: project_resume_capability(&current.session, &provider.status),
            session: current.session,
            terminal,
            resume_recovery: Some(AgentResumeRecovery {
                terminal_session_id: checkpoint.checkpoint.terminal_session_id,
                status: AgentResumeRecoveryStatus::Unknown,
            }),
        })
    }

    /// For the “Clear” operation, it is necessary to have both successful acknowledgments and cases where the marker is missing. If only missing markers are observed, it cannot be used to resolve CAS conflicts.
    ///
    /// @author kongweiguang
    async fn clear_resume_checkpoint_confirmed(
        &self,
        id: &AgentSessionId,
        expected: &AgentResumeCheckpointSnapshot,
        cancellation: &CancellationToken,
    ) -> bool {
        let cleared = self
            .await_cancellable(cancellation, |token| {
                self.workspace
                    .clear_resume_checkpoint(id.clone(), expected.clone(), token)
            })
            .await;
        if let Err(error) = cleared {
            tracing::debug!(%error, "Agent resume checkpoint clear was not confirmed");
            return false;
        }
        matches!(
            self.read_resume_checkpoint(id, cancellation).await,
            Ok(None)
        )
    }

    /// When the marker is missing, the committed check verifies the original intention and the exact running owner; NotAdmitted relies solely on the admission evidence of this process to make a decision.
    ///
    /// @author kongweiguang
    async fn confirm_absent_committed_resume(
        &self,
        id: &AgentSessionId,
        pending: &PendingAgentResume,
        stored: &AgentWorkspaceSessionSnapshot,
        cancellation: &CancellationToken,
    ) -> AppResult<Option<AgentSessionView>> {
        let checkpoint = &pending.checkpoint.checkpoint;
        let prestart_not_admitted = checkpoint.phase == AgentResumeCheckpointPhase::Prepared
            && pending
                .create_admission
                .matches_checkpoint(id, &pending.checkpoint)
            && pending.create_admission.state() == CreateAdmission::NotAdmitted;
        if checkpoint.phase != AgentResumeCheckpointPhase::Committed && !prestart_not_admitted {
            return Ok(None);
        }
        self.ensure_request_active(cancellation, "Agent recovery reconciliation was cancelled")?;
        let provider = match self
            .await_cancellable(cancellation, |token| {
                self.workspace.read_provider_session(id.clone(), token)
            })
            .await
        {
            Ok(provider) => provider,
            Err(error) if error.public_code() == crate::PublicErrorCode::Cancelled => {
                return Err(error);
            }
            Err(error) => {
                tracing::debug!(%error, "Absent Agent resume checkpoint provider verification is unknown");
                return Ok(None);
            }
        };
        let live = match self.sessions.list(SessionFilter::default()).await {
            Ok(live) => live,
            Err(error) if error.public_code() == crate::PublicErrorCode::Cancelled => {
                return Err(error);
            }
            Err(error) => {
                tracing::debug!(%error, "Absent Agent resume checkpoint owner verification is unknown");
                return Ok(None);
            }
        };
        if prestart_not_admitted {
            let exact_reserved_session_exists = live
                .iter()
                .any(|terminal| terminal.session_id == checkpoint.terminal_session_id);
            let has_live_agent_owner = live.iter().any(|terminal| {
                terminal.owner
                    == (SessionOwner::Agent {
                        agent_session_id: id.clone(),
                    })
                    && matches!(
                        terminal.lifecycle,
                        SessionLifecycle::Starting
                            | SessionLifecycle::Running
                            | SessionLifecycle::Closing
                    )
            });
            if stored.revision == checkpoint.base_session_revision
                && provider.revision == checkpoint.base_provider_revision
                && !exact_reserved_session_exists
                && !has_live_agent_owner
            {
                // Marker absence is safe only with this process-local NotAdmitted proof and both untouched bases.
                self.ensure_request_active(
                    cancellation,
                    "Agent recovery reconciliation was cancelled",
                )?;
                self.clear_pending_resume(id).await;
                return Ok(Some(AgentSessionView {
                    resume_capability: project_resume_capability(&stored.session, &provider.status),
                    session: stored.session.clone(),
                    terminal: find_agent_terminal(&live, id),
                    resume_recovery: None,
                }));
            }
            return Ok(None);
        }
        if checkpoint.phase != AgentResumeCheckpointPhase::Committed {
            return Ok(None);
        }
        let checkpoint = &pending.checkpoint.checkpoint;
        let intended_documents_match = stored.revision == checkpoint.intended_session_revision
            && stored.session == pending.resumed_session
            && provider.revision == checkpoint.intended_provider_revision
            && matches!(
                &provider.status,
                AgentProviderSessionStatus::Available(actual)
                    if actual == &pending.resumed_provider
            );
        let exact_owner = live.iter().find(|terminal| {
            terminal.session_id == checkpoint.terminal_session_id
                && terminal.owner
                    == (SessionOwner::Agent {
                        agent_session_id: id.clone(),
                    })
                && terminal.lifecycle == SessionLifecycle::Running
        });
        let Some(exact_owner) = exact_owner else {
            return Ok(None);
        };
        if !intended_documents_match {
            return Ok(None);
        }
        self.ensure_request_active(cancellation, "Agent recovery reconciliation was cancelled")?;
        self.clear_pending_resume(id).await;
        Ok(Some(AgentSessionView {
            resume_capability: project_resume_capability(&stored.session, &provider.status),
            session: stored.session.clone(),
            terminal: Some(exact_owner.clone()),
            resume_recovery: None,
        }))
    }

    /// Read the unique recovery attempt copies. This map only stores those owners whose reads have not been completed after acknowledgment.
    ///
    /// @author kongweiguang
    async fn pending_resume(&self, id: &AgentSessionId) -> Option<PendingAgentResume> {
        self.pending_resumes.read().await.get(id.as_str()).cloned()
    }

    /// First, retain the identified terminal identity, then attempt writing to the disk. Neither cancel nor CAS errors can cause the recovery reference to be lost.
    ///
    /// @author kongweiguang
    async fn remember_pending_resume(&self, id: &AgentSessionId, pending: PendingAgentResume) {
        self.pending_resumes
            .write()
            .await
            .insert(id.as_str().to_owned(), pending);
    }

    /// The category for visible recoveries has been updated. If there is still a conflict with the CAS, retrying is still possible. If the result of the read or commit operation is unknown, it will be marked as “Unknown”.
    ///
    /// @author kongweiguang
    async fn set_pending_resume_status(
        &self,
        id: &AgentSessionId,
        status: AgentResumeRecoveryStatus,
    ) {
        if let Some(pending) = self.pending_resumes.write().await.get_mut(id.as_str()) {
            pending.recovery.status = status;
        }
    }

    /// The pending owner is only released after the session/provider has been verified to be compatible with the original terminal.
    ///
    /// @author kongweiguang
    async fn clear_pending_resume(&self, id: &AgentSessionId) {
        self.pending_resumes.write().await.remove(id.as_str());
    }

    /// Submit the aggregated original version along with the snapshot captured; retain the existing recovery metadata when there is no provider update.
    ///
    /// @author kongweiguang
    async fn persist_workspace(
        &self,
        session_write: SessionDocumentWrite<'_>,
        endpoint: &str,
        agent_terminal: Option<&SessionInfo>,
        snapshot: WorkspaceSnapshotInput<'_>,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentWorkspaceRevision> {
        self.persist_workspace_with_provider(
            session_write,
            None,
            endpoint,
            agent_terminal,
            snapshot,
            cancellation,
        )
        .await
    }

    /// Restores the runtime documentation that was refreshed before the CLI started. Only the description, provider configuration, and endpoint context are updated.
    ///
    /// The restoration path cannot reuse the entire batch of workspace data. Otherwise, it will
    /// cause changes to the Session/Provider documents, thereby disrupting the comparison of
    /// `prepare_resume_checkpoint`’s revisions. It is important to reuse the same builder used
    /// during creation, so that the user-specific content can be preserved through each document’s
    /// own patch logic.
    ///
    /// @author kongweiguang
    async fn refresh_resume_runtime_documents(
        &self,
        session: &AgentSession,
        endpoint: &str,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let documents = self
            .await_cancellable(cancellation, |token| {
                compose_agent_runtime_documents(
                    self.workspace.as_ref(),
                    session,
                    endpoint,
                    self.plugins.as_deref(),
                    token,
                )
            })
            .await?;
        self.await_cancellable(cancellation, |token| {
            self.workspace
                .write_documents(session.agent_session_id.clone(), documents, token)
        })
        .await?;
        Ok(())
    }

    /// The Session/provider remains the same as the CAS in the same batch. During the combination phase, the text is borrowed, and after submission, it waits for the actual confirmation before returning a new version.
    ///
    /// @author kongweiguang
    async fn persist_workspace_with_provider(
        &self,
        session_write: SessionDocumentWrite<'_>,
        provider_update: Option<ProviderDocumentWrite<'_>>,
        endpoint: &str,
        agent_terminal: Option<&SessionInfo>,
        snapshot: WorkspaceSnapshotInput<'_>,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentWorkspaceRevision> {
        let agent_session_id = session_write.session.agent_session_id.clone();
        let documents = self
            .await_cancellable(cancellation, |token| {
                compose_workspace_documents(
                    self.workspace.as_ref(),
                    session_write,
                    provider_update,
                    endpoint,
                    agent_terminal,
                    snapshot,
                    self.plugins.as_deref(),
                    token,
                )
            })
            .await?;
        self.ensure_request_active(cancellation, "Agent workspace update was cancelled")?;
        let receipts = self
            .await_cancellable(cancellation, |token| {
                self.workspace
                    .write_documents(agent_session_id, documents, token)
            })
            .await?;
        receipts
            .into_iter()
            .find(|receipt| receipt.kind == AgentWorkspaceDocumentKind::Session)
            .map(|receipt| receipt.revision)
            .ok_or_else(|| {
                AppError::infrastructure("Agent workspace commit omitted session revision")
            })
    }

    /// Persistence is only applied to aggregates that undergo state changes. If the target becomes invalid, the startup snapshot or any user documents will not be overwritten.
    pub(super) async fn persist_session_only(
        &self,
        session: &AgentSession,
        expected_revision: AgentWorkspaceRevision,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentWorkspaceRevision> {
        let document =
            super::workspace_documents::serialize_session_document(session, expected_revision);
        let receipts = self
            .await_cancellable(cancellation, |token| {
                self.workspace.write_documents(
                    session.agent_session_id.clone(),
                    vec![document],
                    token,
                )
            })
            .await?;
        receipts
            .into_iter()
            .find(|receipt| receipt.kind == AgentWorkspaceDocumentKind::Session)
            .map(|receipt| receipt.revision)
            .ok_or_else(|| {
                AppError::infrastructure("Agent workspace commit omitted session revision")
            })
    }

    /// Start the background PTY process by using the “freeze launch” method. When resuming, first verify the caller’s token, then use the “attempt” atomic marker to handle the side effects that occur immediately after the “create” operation.
    ///
    /// @author kongweiguang
    async fn start_agent_terminal(
        &self,
        request: AgentTerminalStartRequest<'_>,
        cancellation: &CancellationToken,
    ) -> AppResult<SessionInfo> {
        let AgentTerminalStartRequest {
            session,
            launch,
            endpoint,
            preallocated_session_id,
            resume_admission,
            initial_palette,
        } = request;
        self.ensure_request_active(cancellation, "Agent CLI launch was cancelled")?;
        let mut environment = std::collections::BTreeMap::new();
        environment.insert(
            OsString::from("KERMINAL_AGENT_SESSION_ID"),
            OsString::from(session.agent_session_id.as_str()),
        );
        environment.insert(
            OsString::from("KERMINAL_MCP_ENDPOINT"),
            OsString::from(agent_mcp_endpoint(endpoint, &session.agent_session_id)),
        );
        environment.insert(
            OsString::from("KERMINAL_WORKSPACE_ROOT"),
            OsString::from(&session.workspace_root),
        );
        environment.insert(
            OsString::from("KERMINAL_AGENT_SESSION_ROOT"),
            OsString::from(&session.session_root),
        );
        let request = CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from(&launch.shell),
                args: launch.args.iter().map(OsString::from).collect(),
                working_directory: Some(launch.cwd.clone().into()),
                environment,
            }),
            owner: SessionOwner::Agent {
                agent_session_id: session.agent_session_id.clone(),
            },
            size: TerminalSize::default(),
            initial_palette,
        };
        self.await_cancellable(cancellation, |token| async move {
            // The executor token is fresh, so mirror any already-set caller/shutdown state before
            // passing it to a synchronous provider implementation.
            if cancellation.is_cancelled() || self.shutdown.is_cancelled() {
                token.cancel();
            }
            if token.is_cancelled() {
                return Err(AppError::cancelled("Agent CLI launch was cancelled"));
            }
            match (preallocated_session_id, resume_admission) {
                (Some(session_id), Some(admission)) => {
                    if !admission.mark_may_have_started(&session.agent_session_id, &session_id) {
                        return Err(AppError::conflict(
                            "Agent resume create admission does not match its reserved owner",
                        ));
                    }
                    self.sessions
                        .create_with_session_id(request, session_id, token)
                        .await
                }
                (None, None) => self.sessions.create_cancellable(request, token).await,
                _ => Err(AppError::infrastructure(
                    "Agent resume create admission lost its reserved session ID",
                )),
            }
        })
        .await
    }

    /// Persist the conversion from Active to Stale based on the current actual SessionInfo. When there are no running processes, do not mark it as Active.
    pub(super) async fn reconcile_cli_state(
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
    pub(super) async fn endpoint(&self) -> AppResult<String> {
        self.ensure_accepting()?;
        self.endpoint
            .read()
            .await
            .clone()
            .ok_or_else(|| AppError::conflict("Agent MCP endpoint is not ready"))
    }

    /// The port operation accepts both cancellation notifications from the caller and application shutdown notifications through a single sub-token. After cancellation, it still waits for the cleanup results.
    pub(super) async fn await_cancellable<'a, T, F, Fut>(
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
    pub(super) async fn acquire_operation<'a>(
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
    pub(super) fn ensure_request_active(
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

/// It only accepts the real loopback HTTP endpoint provided by the MCP server. Writing data to external control addresses is prohibited.
///
/// @author kongweiguang
fn validate_mcp_endpoint(endpoint: &str) -> AppResult<()> {
    let parsed = parse_loopback_mcp_endpoint(endpoint)?;
    if parsed.path() != "/mcp" {
        return Err(AppError::invalid(
            "Agent MCP endpoint must use loopback HTTP /mcp",
        ));
    }
    Ok(())
}

/// The data being written must match the scoped path of this session. The global `/mcp` is only
/// used for compatibility with old workspace files. Otherwise, existing sessions before the upgrade
/// will be considered corrupted during the next synchronization.
///
/// @author kongweiguang
fn validate_stored_mcp_endpoint(endpoint: &str, session: &AgentSession) -> AppResult<()> {
    let parsed = parse_loopback_mcp_endpoint(endpoint)?;
    let scoped_path = format!("/mcp/agents/{}", session.agent_session_id.as_str());
    if parsed.path() != "/mcp" && parsed.path() != scoped_path {
        return Err(AppError::invalid(
            "Agent MCP endpoint must match the session-scoped path",
        ));
    }
    Ok(())
}

/// Only loopback HTTP addresses are accepted. The path is further validated by the caller, either globally or per scope.
///
/// @author kongweiguang
fn parse_loopback_mcp_endpoint(endpoint: &str) -> AppResult<url::Url> {
    let parsed = url::Url::parse(endpoint)
        .map_err(|_| AppError::invalid("Agent MCP endpoint is invalid"))?;
    if parsed.scheme() != "http"
        || parsed.host_str() != Some("127.0.0.1")
        || parsed.port().is_none()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(AppError::invalid(
            "Agent MCP endpoint must use loopback HTTP without credentials or query data",
        ));
    }
    Ok(parsed)
}

/// During a single traversal, the Agent owner session is located based on priority (Running >
/// Starting/Closing > any historical data). This avoids repeated scans of the entire session list
/// and prevents historical data from obscuring active cleanup ownership.
///
/// @author kongweiguang
pub(super) fn find_agent_terminal(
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
fn terminal_has_live_owner(terminal: &SessionInfo) -> bool {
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
fn ensure_target_binding_id(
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
fn ensure_session_target_binding_id(session: &mut AgentSession) -> bool {
    session
        .target
        .as_mut()
        .is_some_and(|binding| ensure_target_binding_id(binding, None))
}

/// Only the recovery capabilities derived from matching and statically valid provider metadata are considered. Default values are not determined based on the name of the provider.
///
/// @author kongweiguang
pub(super) fn project_resume_capability(
    session: &AgentSession,
    status: &AgentProviderSessionStatus,
) -> AgentResumeCapability {
    let AgentProviderSessionStatus::Available(provider) = status else {
        return AgentResumeCapability::MetadataUnavailable;
    };
    if provider.provider != session.agent_id || provider.validate().is_err() {
        return AgentResumeCapability::MetadataUnavailable;
    }
    if !provider.resume_supported {
        return AgentResumeCapability::Unsupported;
    }
    if super::launch::validated_resume_command(provider).is_ok() {
        AgentResumeCapability::Supported
    } else {
        AgentResumeCapability::MetadataUnavailable
    }
}

/// The storage failure of the projection only hides optional capabilities; canceling still returns to the previous state, preventing false success reports in the list or details.
///
/// @author kongweiguang
pub(super) fn project_resume_capability_result(
    session: &AgentSession,
    status: AppResult<AgentProviderSessionStatus>,
) -> AppResult<AgentResumeCapability> {
    match status {
        Ok(status) => Ok(project_resume_capability(session, &status)),
        Err(error) if error.public_code() == crate::PublicErrorCode::Cancelled => Err(error),
        Err(_) => Ok(AgentResumeCapability::MetadataUnavailable),
    }
}

/// During execution, only the updated provider files are accepted. Missing, corrupted, outdated, or mismatched files will result in explicit failures.
///
/// @author kongweiguang
fn provider_session_for_resume(
    status: &AgentProviderSessionStatus,
    expected_provider: AgentProvider,
) -> AppResult<AgentProviderSession> {
    let AgentProviderSessionStatus::Available(provider) = status else {
        return Err(AppError::configuration_corrupt("Agent provider metadata"));
    };
    if provider.provider != expected_provider {
        return Err(AppError::configuration_corrupt("Agent provider metadata"));
    }
    provider.validate().map_err(|error| {
        AppError::configuration_corrupt("Agent provider metadata").with_source(error)
    })?;
    Ok(provider.clone())
}

/// It will be determined whether there are any CAS conflicts or if the submission results are unknown. This information can then be displayed on the UI/MCP as “Pending confirmation” or “Results unknown”.
///
/// @author kongweiguang
fn recovery_status_for_error(error: &AppError) -> AgentResumeRecoveryStatus {
    if error.public_code() == crate::PublicErrorCode::Conflict {
        AgentResumeRecoveryStatus::Pending
    } else {
        AgentResumeRecoveryStatus::Unknown
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTargetBindingContext {
    schema_version: u32,
    agent_session_id: String,
    #[serde(default)]
    scope: Option<AgentSessionScope>,
    binding: StoredTargetBinding,
    #[serde(default)]
    agent_terminal: Option<StoredAgentTerminalContext>,
    generated_at: String,
}

impl StoredTargetBindingContext {
    /// Only those fixed document fields that have passed the schema/session authentication process are projected to the query layer.
    fn into_projection(self) -> AgentTargetBindingContextProjection {
        AgentTargetBindingContextProjection {
            schema_version: self.schema_version,
            agent_session_id: self.agent_session_id,
            scope: self.scope,
            binding: self.binding.into_projection(),
            agent_terminal: self
                .agent_terminal
                .map(StoredAgentTerminalContext::into_projection),
            generated_at: self.generated_at,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTargetBinding {
    #[serde(default)]
    binding_id: Option<String>,
    generation: u64,
    status: StoredTargetBindingStatus,
    stale: bool,
    #[serde(default)]
    pane_id: Option<String>,
    #[serde(default)]
    tab_id: Option<String>,
    #[serde(default)]
    target_terminal_session_id: Option<String>,
    #[serde(default)]
    target_ref: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    shell: Option<String>,
}

impl StoredTargetBinding {
    /// The JSON field semantics that explicitly retains the old target-binding context will be retained. Domain-bound objects will not be serialized.
    fn into_projection(self) -> AgentTargetBindingContextBindingProjection {
        AgentTargetBindingContextBindingProjection {
            binding_id: self.binding_id,
            generation: self.generation,
            status: self.status.as_str().to_owned(),
            stale: self.stale,
            pane_id: self.pane_id,
            tab_id: self.tab_id,
            target_terminal_session_id: self.target_terminal_session_id,
            target_ref: self.target_ref,
            cwd: self.cwd,
            shell: self.shell,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum StoredTargetBindingStatus {
    Ready,
    Stale,
    Closed,
    Unbound,
}

impl StoredTargetBindingStatus {
    /// Only accepts the status names that are currently used together with the old workspace. Unknown strings will be rejected when passing through to MCP.
    fn as_str(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Stale => "stale",
            Self::Closed => "closed",
            Self::Unbound => "unbound",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredAgentTerminalContext {
    #[serde(default)]
    session_id: Option<String>,
    status: String,
}

impl StoredAgentTerminalContext {
    /// Expose the actual Agent CLI running snapshot of the application that is written, without inferring from the current UI or preferred target.
    fn into_projection(self) -> AgentTerminalContextProjection {
        AgentTerminalContextProjection {
            session_id: self.session_id,
            status: self.status,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredMcpEndpointContext {
    schema_version: u32,
    agent_session_id: String,
    #[serde(default)]
    endpoint: Option<String>,
    transport: String,
    tools_only: bool,
    generated_at: String,
}

impl StoredMcpEndpointContext {
    /// During runtime, it accepts the scoped endpoint of this session, while also being compatible with the global `/mcp` written in older versions.
    ///
    /// @author kongweiguang
    fn validate_for(&self, session: &AgentSession) -> AppResult<()> {
        if self.schema_version != 1
            || self.agent_session_id != session.agent_session_id.as_str()
            || self.transport != "streamable-http"
            || !self.tools_only
        {
            return Err(AppError::configuration_corrupt(
                "Agent MCP endpoint context",
            ));
        }
        if let Some(endpoint) = self.endpoint.as_deref() {
            validate_stored_mcp_endpoint(endpoint, session)?;
        }
        if self.generated_at.trim().is_empty() {
            return Err(AppError::configuration_corrupt(
                "Agent MCP endpoint context",
            ));
        }
        Ok(())
    }

    /// Read the actual binding address from the endpoint file. Keep the state of explicit absence before the MCP starts running.
    fn into_projection(self) -> AgentMcpEndpointContextProjection {
        AgentMcpEndpointContextProjection {
            schema_version: self.schema_version,
            agent_session_id: self.agent_session_id,
            endpoint: self.endpoint,
            transport: self.transport,
            tools_only: self.tools_only,
            generated_at: self.generated_at,
        }
    }
}

/// Use fixed paths to create recoverable, non-lethal diagnostics. Ensure that no errors or user file contents are transmitted outside the system.
fn record_diagnostic(
    path: Option<String>,
    code: &str,
    message: &str,
) -> AgentSessionRecordDiagnostic {
    AgentSessionRecordDiagnostic {
        path,
        code: code.to_owned(),
        message: message.to_owned(),
        line: None,
        column: None,
    }
}

/// Only the location path is generated for supported Agent context files. It is not allowed to specify any arbitrary path for the document content.
fn context_path(session: &AgentSession, kind: AgentWorkspaceDocumentKind) -> String {
    let name = match kind {
        AgentWorkspaceDocumentKind::McpEndpointContext => "mcp-endpoint.json",
        AgentWorkspaceDocumentKind::TargetBindingContext => "target-binding.json",
        AgentWorkspaceDocumentKind::TerminalSnapshotContext => "terminal-snapshot.json",
        AgentWorkspaceDocumentKind::WorkspaceSnapshotContext => "workspace-snapshot.json",
        _ => "unknown-context.json",
    };
    Path::new(&session.session_root)
        .join("context")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// Read the actual Unix milliseconds since epoch, to avoid confusing system clock anomalies with updates that are actually current.
fn current_epoch_millis() -> AppResult<u64> {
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
fn default_title(provider: AgentProvider) -> String {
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
pub(super) fn domain_error(error: AgentDomainError) -> AppError {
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

/// When adding managed endpoints and workspaces for the CLI, users are prevented from creating new
/// environments. Any keys that were previously saved are also not overwritten. UTF-8 text is
/// truncated securely, and a report is generated indicating whether any data that exceeds the
/// budget has been discarded.
fn truncate_utf8(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let mut boundary = max_bytes;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    (value[..boundary].to_owned(), true)
}

/// It is necessary to restrict the visual text content to only include LF, TAB, and regular characters. This helps prevent terminal control sequences from being mixed into the confirmation text.
///
/// @author kongweiguang
fn validate_agent_text_controls(text: &str) -> AppResult<()> {
    if text
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(AppError::invalid(
            "Agent text may contain only line feed and tab control characters",
        ));
    }
    Ok(())
}

/// The sender no longer needs to rewrite the text that the user confirms. If the central rules still detect any secret elements in the data, then it is required to display a masked preview of the data again.
///
/// @author kongweiguang
fn validate_agent_text_is_reviewed(text: &str) -> AppResult<()> {
    let (_, redacted_again) = redact_terminal_text(text);
    if redacted_again {
        return Err(AppError::invalid(
            "Agent text changed during safety review; preview it again before sending",
        ));
    }
    Ok(())
}

/// Generate bounded previews using the central masking rules uniformly. First, reject control characters, then clip the text according to the UTF-8 boundaries. Never silently rewrite the confirmed text.
///
/// @author kongweiguang
fn project_agent_text_preview(text: String, max_bytes: usize) -> AppResult<AgentTextPreview> {
    if max_bytes == 0 || max_bytes > MAX_AGENT_TERMINAL_SUBMISSION_BYTES {
        return Err(AppError::invalid(
            "Agent text preview limit must be between 1 and 32768",
        ));
    }
    validate_agent_text_controls(&text)?;
    let source = Zeroizing::new(text);
    let (safe, redacted) = redact_terminal_text(source.as_str());
    let (text, truncated) = truncate_utf8(safe.as_str(), max_bytes);
    Ok(AgentTextPreview {
        text,
        redacted,
        truncated,
    })
}

/// Generates Unix epoch-based timestamp values in seconds, compatible with the string fields in existing session.toml files.
pub(super) fn current_timestamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

#[cfg(test)]
#[path = "../../tests/unit/agent_resume_service.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/agent_send_text.rs"]
mod send_text_tests;
