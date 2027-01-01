//! Agent session lifecycle orchestration: creation, rollback, listing, lookup, archiving,
//! workspace document persistence, and managed CLI terminal startup.
//!
//! @author kongweiguang

use std::{ffi::OsString, path::Path};

use kerminal_core::model::{
    agents::{AgentSession, agent_mcp_endpoint},
    identity::AgentSessionId,
    sessions::{LocalSessionTarget, SessionInfo, SessionOwner, SessionTarget, TerminalSize},
};
use kerminal_core::{
    AppError, AppResult, PublicErrorCode,
    agents::{AgentSessionView, CreateSelectedAgentSessionRequest},
    sessions::{CreateSessionRequest, SessionFilter, TerminalPalette},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    launch::{ResolvedAgentLauncher, initial_provider_session},
    repository::{AgentProviderSessionStatus, AgentWorkspaceDocumentKind, AgentWorkspaceRevision},
    workspace_documents::{
        ProviderDocumentWrite, SessionDocumentWrite, WorkspaceSnapshotInput,
        compose_agent_runtime_documents, compose_workspace_documents, serialize_session_document,
    },
};

use super::{
    AGENT_CLOSE_TIMEOUT, AgentSessionService, DEFAULT_SNAPSHOT_BYTES, current_timestamp,
    default_title, domain_error, ensure_session_target_binding_id, find_agent_terminal,
    resume::{ResumeCreateAdmission, project_resume_capability},
};

/// Aggregate the necessary freeze inputs and resume admission credentials required for the startup CLI, to avoid mismatching targets, commands, or retaining IDs during calls.
///
/// @author kongweiguang
pub(super) struct AgentTerminalStartRequest<'a> {
    pub(super) session: &'a AgentSession,
    pub(super) launch: &'a kerminal_core::model::agents::AgentSessionLaunch,
    pub(super) endpoint: &'a str,
    pub(super) preallocated_session_id: Option<kerminal_core::model::identity::SessionId>,
    pub(super) resume_admission: Option<ResumeCreateAdmission>,
    pub(super) initial_palette: Option<TerminalPalette>,
}

/// The rollback is only constructed after the directory is successfully created. The exclusive ID used in this process is bound to the root. Asynchronous rollbacks are always explicitly awaited by the use cases.
///
/// @author kongweiguang
struct CreatedAgentWorkspace<'a> {
    id: &'a AgentSessionId,
    root: String,
}

impl AgentSessionService {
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
    pub(crate) async fn start_created_session(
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
    pub(crate) async fn rollback_failed_creation(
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
        if error.public_code() != PublicErrorCode::OutcomeUnknown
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

    /// Submit the aggregated original version along with the snapshot captured; retain the existing recovery metadata when there is no provider update.
    ///
    /// @author kongweiguang
    pub(super) async fn persist_workspace(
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
    pub(super) async fn refresh_resume_runtime_documents(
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
    pub(crate) async fn persist_session_only(
        &self,
        session: &AgentSession,
        expected_revision: AgentWorkspaceRevision,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentWorkspaceRevision> {
        let document = serialize_session_document(session, expected_revision);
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
    pub(super) async fn start_agent_terminal(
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
}
