//! Preferred target binding/resolution, bounded terminal snapshot capture, and validated Agent record projections.
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{
    AppError, AppResult,
    agents::{
        AgentMcpEndpointContextProjection, AgentResumeRecovery, AgentSessionContextPathsProjection,
        AgentSessionLaunchProjection, AgentSessionPathsProjection, AgentSessionRecordDiagnostic,
        AgentSessionRecordProjection, AgentSessionRecordSessionProjection, AgentSessionView,
        AgentTargetBindingContextBindingProjection, AgentTargetBindingContextProjection,
        AgentTargetContext, AgentTargetResolution, AgentTerminalContextProjection,
        AgentTerminalSnapshotRequest,
    },
    sessions::{
        PlainTextSnapshot, PlainTextSnapshotRequest, SessionFilter, logging::redact_terminal_text,
    },
};
use kerminal_domain::{
    agents::{
        AgentSession, AgentSessionScope, AgentSessionStatus, AgentTargetBinding,
        AgentTargetLiveStatus,
    },
    identity::AgentSessionId,
    sessions::{SessionInfo, SessionLifecycle, SessionOwner},
};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::{
    repository::{
        AgentProviderSessionSnapshot, AgentProviderSessionStatus, AgentWorkspaceDocumentKind,
        AgentWorkspaceRevision,
    },
    workspace_documents::{SessionDocumentWrite, WorkspaceSnapshotInput},
};

use super::{
    AgentSessionService, DEFAULT_SNAPSHOT_BYTES, MAX_SNAPSHOT_BYTES, current_epoch_millis,
    current_timestamp, domain_error, ensure_target_binding_id, find_agent_terminal,
    mcp_endpoint::validate_stored_mcp_endpoint, resume::project_resume_capability, truncate_utf8,
};

impl AgentSessionService {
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

    /// Before creation, verify that the Ready binding indeed points to a running UI terminal.
    pub(crate) async fn validate_target_binding(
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
    pub(super) async fn resolve_target_inner(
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
    pub(super) async fn capture_target_snapshot(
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
pub(super) struct StoredMcpEndpointContext {
    pub(super) schema_version: u32,
    pub(super) agent_session_id: String,
    #[serde(default)]
    pub(super) endpoint: Option<String>,
    pub(super) transport: String,
    pub(super) tools_only: bool,
    pub(super) generated_at: String,
}

impl StoredMcpEndpointContext {
    /// During runtime, it accepts the scoped endpoint of this session, while also being compatible with the global `/mcp` written in older versions.
    ///
    /// @author kongweiguang
    pub(super) fn validate_for(&self, session: &AgentSession) -> AppResult<()> {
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
