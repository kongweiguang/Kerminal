//! Durable two-phase Agent resume checkpoints, recovery reconciliation, and resume capability projection.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    agents::{
        AgentResumeCapability, AgentResumeRecovery, AgentResumeRecoveryStatus, AgentSessionView,
    },
    sessions::{SessionFilter, TerminalPalette},
};
use kerminal_domain::{
    agents::{AgentProvider, AgentProviderSession, AgentSession, AgentSessionStatus},
    identity::{AgentSessionId, SessionId},
    sessions::{SessionInfo, SessionLifecycle, SessionOwner},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    launch::validated_resume_command,
    repository::{
        AgentProviderSessionStatus, AgentResumeCheckpointPhase, AgentResumeCheckpointSnapshot,
        AgentWorkspaceSessionSnapshot, CommitAgentResumeCheckpointRequest,
        PrepareAgentResumeCheckpointRequest,
    },
};

use super::{
    AGENT_CLOSE_TIMEOUT, AgentSessionService, current_timestamp, domain_error,
    ensure_session_target_binding_id, find_agent_terminal, lifecycle::AgentTerminalStartRequest,
    terminal_has_live_owner,
};

/// The system retains the original owner’s confirmation of successful startup, along with two verifiable disk states. This allows for retrying the process by reading back the previous state instead of attempting to start the CLI again.
#[derive(Clone)]
pub(super) struct PendingAgentResume {
    pub(super) recovery: AgentResumeRecovery,
    pub(super) checkpoint: AgentResumeCheckpointSnapshot,
    pub(super) resumed_session: AgentSession,
    pub(super) resumed_provider: AgentProviderSession,
    pub(super) create_admission: ResumeCreateAdmission,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CreateAdmission {
    NotAdmitted,
    MayHaveStarted,
}

/// Each durable attempt has its own RAM admission evidence; sharing atomic flags allows for no await records before synchronous PTY calls.
#[derive(Clone)]
pub(super) struct ResumeCreateAdmission {
    agent_session_id: AgentSessionId,
    attempt_id: Uuid,
    terminal_session_id: SessionId,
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
    pub(super) fn state(&self) -> CreateAdmission {
        if self.may_have_started.load(Ordering::Acquire) {
            CreateAdmission::MayHaveStarted
        } else {
            CreateAdmission::NotAdmitted
        }
    }

    /// Only sessions initiated by the same agent with a reserved SessionId are accepted. It is necessary to synchronize these sessions before attempting to create a new session. Any already running sessions should be stopped beforehand.
    ///
    /// @author kongweiguang
    pub(super) fn mark_may_have_started(
        &self,
        agent_session_id: &AgentSessionId,
        terminal_session_id: &SessionId,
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

impl AgentSessionService {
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
        let terminal_session_id = SessionId::new();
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
                    && error.public_code() == PublicErrorCode::Cancelled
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

    /// Durable markers take precedence over RAM and terminal lists. When precise recovery mechanisms are not available, only “Unknown” markers will be displayed, and writing operations will be blocked.
    ///
    /// @author kongweiguang
    pub(crate) async fn resume_recovery_for_view(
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
    pub(crate) async fn read_resume_capability(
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
    pub(crate) async fn ensure_resume_recovery_resolved_before_mutation(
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
    pub(super) async fn read_resume_checkpoint(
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
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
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
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                return Err(error);
            }
            Err(error) => {
                tracing::debug!(%error, "Absent Agent resume checkpoint provider verification is unknown");
                return Ok(None);
            }
        };
        let live = match self.sessions.list(SessionFilter::default()).await {
            Ok(live) => live,
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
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
    pub(super) async fn pending_resume(&self, id: &AgentSessionId) -> Option<PendingAgentResume> {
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
    if validated_resume_command(provider).is_ok() {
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
        Err(error) if error.public_code() == PublicErrorCode::Cancelled => Err(error),
        Err(_) => Ok(AgentResumeCapability::MetadataUnavailable),
    }
}

/// During execution, only the updated provider files are accepted. Missing, corrupted, outdated, or mismatched files will result in explicit failures.
///
/// @author kongweiguang
pub(super) fn provider_session_for_resume(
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
    if error.public_code() == PublicErrorCode::Conflict {
        AgentResumeRecoveryStatus::Pending
    } else {
        AgentResumeRecoveryStatus::Unknown
    }
}
