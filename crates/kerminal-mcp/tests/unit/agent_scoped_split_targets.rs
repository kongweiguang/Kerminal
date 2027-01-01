//! Regression for same-Tab dual-pane target discovery on the Agent scoped endpoint.
//!
//! This reuses MCP's real dispatch entry and strict explicit session semantics, while the
//! application ports are provided by an in-memory fake, so it only locks the adapter layer's
//! tab/pane projection, explicit target reads, and "no fallback" behavior; real UI split panes,
//! application target resolution, and PTY still need separate native/composition-root verification.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf, sync::Arc};

use crate::{McpServices, agent_tools, terminal_tools};
use async_trait::async_trait;
use kerminal_core::model::{
    agents::{
        AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionScope, AgentSessionStatus,
        AgentTargetBinding, AgentTargetLiveStatus,
    },
    identity::{AgentSessionId, HostId, PaneId, SessionId, TabId},
    preferences::{
        ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode,
        ConfigurationRecoveryState,
    },
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use kerminal_core::{
    AppError, AppResult,
    agents::{
        AgentHistoryProjection, AgentHistoryRequest, AgentLauncherCatalog, AgentResumeCapability,
        AgentService, AgentSessionContextPathsProjection, AgentSessionLaunchProjection,
        AgentSessionPathsProjection, AgentSessionRecordProjection,
        AgentSessionRecordSessionProjection, AgentSessionView,
        AgentTargetBindingContextBindingProjection, AgentTargetBindingContextProjection,
        AgentTargetContext, AgentTargetResolution, AgentTerminalSnapshotRequest, AgentTextPreview,
        AgentTextSubmissionReceipt, CreateAgentSessionFromHistoryRequest,
        CreateAgentSessionRequest, RenameAgentSessionTitleRequest, SendAgentCommandRequest,
    },
    preferences::{
        ConfigurationGuideStatus, ConfigurationRepository, PreferencesService, SettingsRepository,
        SettingsSnapshot, VersionedSettings,
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionFilter, SessionRuntimeMetadata,
        SessionService, SessionSubscription, ShellCommandOutcome, ShellCommandRequest,
        TerminalInputEvent, TerminalPalette, TerminalSearchRequest, TerminalSearchResult,
        TerminalSelection, UiCommandLineRequest, UiSessionBinding,
    },
};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[path = "../support/commands_service.rs"]
mod commands_service;

/// In-memory session table serving only this regression: it implements real snapshot/close
/// semantics, while the other ports explicitly reject to avoid false success.
#[derive(Default)]
struct SplitSessions {
    sessions: Mutex<BTreeMap<SessionId, FakeSession>>,
    writes: Mutex<Vec<(SessionId, Vec<u8>)>>,
}

struct FakeSession {
    info: SessionInfo,
    output: String,
}

impl SplitSessions {
    /// Seed a UI pane in the same Tab; output maps one-to-one to pane identity, making it easy to
    /// assert that targets are not mixed up.
    async fn seed_ui_pane(&self, tab_id: &TabId, pane_id: &PaneId, output: &str) -> SessionId {
        self.seed_session(
            SessionOwner::Ui {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            },
            output,
        )
        .await
    }

    /// Seed an explicit headless session to verify background mode still lets a background Agent
    /// use its own PTY.
    async fn seed_headless(&self, output: &str) -> SessionId {
        self.seed_session(SessionOwner::Mcp, output).await
    }

    /// Seed the assistant's own CLI session, confirming background mode does not write commands
    /// back to the Agent process.
    async fn seed_agent_cli(&self, agent_session_id: AgentSessionId, output: &str) -> SessionId {
        self.seed_session(SessionOwner::Agent { agent_session_id }, output)
            .await
    }

    /// Seed an exited headless session, confirming a leftover explicit target yields a
    /// terminal_create recovery.
    async fn seed_exited_headless(&self, output: &str) -> SessionId {
        self.seed_session_with_lifecycle(SessionOwner::Mcp, SessionLifecycle::Exited, output)
            .await
    }

    /// Register in-memory sessions uniformly, avoiding inconsistent target/size defaults across
    /// fixtures with different owners.
    async fn seed_session(&self, owner: SessionOwner, output: &str) -> SessionId {
        self.seed_session_with_lifecycle(owner, SessionLifecycle::Running, output)
            .await
    }

    /// Allow the routing regression to explicitly construct exited sessions, verifying that owner
    /// and lifecycle together determine writability.
    async fn seed_session_with_lifecycle(
        &self,
        owner: SessionOwner,
        lifecycle: SessionLifecycle,
        output: &str,
    ) -> SessionId {
        let session_id = SessionId::new();
        let info = SessionInfo {
            session_id: session_id.clone(),
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("split-fixture-shell"),
                args: Vec::new(),
                working_directory: Some(PathBuf::from("C:/fixture/split")),
                environment: BTreeMap::new(),
            }),
            owner,
            size: TerminalSize::default(),
            lifecycle,
            exit_status: None,
        };
        self.sessions.lock().await.insert(
            session_id.clone(),
            FakeSession {
                info,
                output: output.to_owned(),
            },
        );
        session_id
    }

    /// Return the writes that have occurred, for asserting rejection happens before the writer or
    /// that a headless write actually arrived.
    async fn writes(&self) -> Vec<(SessionId, Vec<u8>)> {
        self.writes.lock().await.clone()
    }
}

#[async_trait]
impl SessionService for SplitSessions {
    /// This regression seeds UI sessions directly and does not allow forging split-pane origins
    /// via MCP create.
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        unused_port()
    }

    /// The creation path is outside the scope of this same-Tab pane discovery regression.
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test session create cancelled"));
        }
        unused_port()
    }

    /// Return currently registered sessions, so target_context and explicit snapshots look them up
    /// via the real list path.
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(self
            .sessions
            .lock()
            .await
            .values()
            .map(|session| session.info.clone())
            .collect())
    }

    /// Do not fabricate PID/OSC state; only confirm the explicit session exists, avoiding runtime
    /// summary influencing this regression's conclusion.
    async fn runtime_metadata(&self, session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        use kerminal_core::model::connections::RemoteShellDialect;
        self.sessions
            .lock()
            .await
            .contains_key(&session_id)
            .then_some(SessionRuntimeMetadata {
                process_id: None,
                shell_dialect: RemoteShellDialect::Unknown,
                shell_integration_enabled: false,
                shell_integration_observed: false,
                prompt_ready: false,
            })
            .ok_or_else(|| AppError::not_found("session not found"))
    }

    /// Record explicit writes; lets tests distinguish "policy rejection" from "write already
    /// reached the terminal".
    async fn write(&self, session_id: SessionId, bytes: Vec<u8>) -> AppResult<()> {
        self.writes.lock().await.push((session_id, bytes));
        Ok(())
    }

    /// This regression does not simulate GPUI keyboard encoding.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This regression does not perform visible UI command-line submission.
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<kerminal_core::sessions::TerminalCommandContext> {
        unused_port()
    }

    /// This regression does not resize the terminal grid.
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        unused_port()
    }

    /// This regression maintains no theme palette.
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This regression maintains no scrollback limit.
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        unused_port()
    }

    /// This regression focuses on plain-text explicit targets and does not generate GPUI render
    /// snapshots.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        unused_port()
    }

    /// Return the specified pane's own output, and error when an explicit ID is invalid, never
    /// falling back to another pane.
    async fn plaintext_snapshot(
        &self,
        session_id: SessionId,
        request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        let sessions = self.sessions.lock().await;
        let session = sessions
            .get(&session_id)
            .ok_or_else(|| AppError::not_found("session not found"))?;
        let mut text = session.output.clone();
        let budget = request.max_bytes.unwrap_or(usize::MAX);
        if text.len() > budget {
            let mut start = text.len() - budget;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            text = text[start..].to_owned();
        }
        let first_line = session.output.len().saturating_sub(text.len()) as i64;
        Ok(PlainTextSnapshot {
            session_id,
            line_count: text.lines().count(),
            first_line,
            total_scrollback_lines: session.output.lines().count(),
            truncated: text.len() < session.output.len(),
            text,
        })
    }

    /// This regression maintains no scroll viewport.
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        unused_port()
    }

    /// This regression maintains no UI-bound scroll.
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This regression maintains no selection.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This regression has no selected text.
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }

    /// This regression does not execute scrollback search.
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        unused_port()
    }

    /// This regression does not reconnect sessions.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test reconnect cancelled"));
        }
        unused_port()
    }

    /// Remove only the explicitly registered session; a repeated close must return not_found and
    /// must not land on another pane.
    async fn close(&self, session_id: SessionId) -> AppResult<()> {
        self.sessions
            .lock()
            .await
            .remove(&session_id)
            .map(|_| ())
            .ok_or_else(|| AppError::not_found("session not found"))
    }

    /// The test fake completes close immediately and maintains no separate deadline.
    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.close(session_id).await
    }

    /// This regression does not close the entire terminal runtime.
    async fn close_all(&self) -> AppResult<()> {
        unused_port()
    }

    /// This regression does not subscribe to UI updates.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        unused_port()
    }

    /// This regression does not execute interactive shell commands.
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test shell command cancelled"));
        }
        unused_port()
    }
}

/// Implements only the Agent use cases needed by this regression; target reads always come from
/// the pre-set binding, and snapshot/close does not rebind it.
struct SplitAgent {
    view: AgentSessionView,
    context: AgentTargetContext,
    recorded: Mutex<Vec<SessionId>>,
    resolutions: Mutex<Vec<AgentSessionId>>,
}

impl SplitAgent {
    /// Save a context with an explicit preferred pane and return a clone so MCP calls do not
    /// write back and alter the pre-set binding.
    fn new(view: AgentSessionView, context: AgentTargetContext) -> Self {
        Self {
            view,
            context,
            recorded: Mutex::new(Vec::new()),
            resolutions: Mutex::new(Vec::new()),
        }
    }

    /// Return explicit targets that MCP has recorded snapshots for, to confirm reading a
    /// non-preferred pane did not replace the preferred binding.
    async fn recorded_targets(&self) -> Vec<SessionId> {
        self.recorded.lock().await.clone()
    }

    /// Return the preferred binding resolution count, to verify a background-mode implicit write
    /// is rejected before resolution.
    async fn resolution_count(&self) -> usize {
        self.resolutions.lock().await.len()
    }
}

#[async_trait]
impl AgentService for SplitAgent {
    /// This regression does not update the workspace endpoint.
    async fn configure_mcp_endpoint(
        &self,
        _endpoint: Option<String>,
        _cancellation: CancellationToken,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This regression does not read the Launcher catalog.
    async fn launcher_catalog(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        unused_port()
    }

    /// This regression does not save the Launcher selection.
    async fn select_launcher(
        &self,
        _key: kerminal_core::model::agents::AgentLauncherKey,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        unused_port()
    }

    /// This regression does not create Agents, terminals, or split panes.
    async fn create(
        &self,
        _request: CreateAgentSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_port()
    }

    /// This regression only reads a single fixed Agent.
    async fn list(&self, _cancellation: CancellationToken) -> AppResult<Vec<AgentSessionView>> {
        unused_port()
    }

    /// This regression does not read the history filter projection.
    async fn history(
        &self,
        _request: AgentHistoryRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentHistoryProjection> {
        unused_port()
    }

    /// This regression does not start new sessions from history.
    async fn create_from_history(
        &self,
        _request: CreateAgentSessionFromHistoryRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_port()
    }

    /// This regression does not rename sessions.
    async fn rename_title(
        &self,
        _request: RenameAgentSessionTitleRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_port()
    }

    /// Return the fixed Active Agent so the scoped endpoint's liveness re-check passes.
    async fn get(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test Agent lookup cancelled"));
        }
        if agent_session_id != self.view.session.agent_session_id {
            return Err(AppError::not_found("test Agent not found"));
        }
        Ok(self.view.clone())
    }

    /// This regression does not resume the CLI.
    async fn resume(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_port()
    }

    /// This regression does not archive Agents.
    async fn archive(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_port()
    }

    /// Ordinary snapshot/close must not rebind the preferred target through this path.
    async fn bind_preferred_target(
        &self,
        _agent_session_id: AgentSessionId,
        _binding: AgentTargetBinding,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_port()
    }

    /// Return the pre-set preferred binding so visible-mode implicit writes take the real
    /// resolution path.
    async fn resolve_preferred_target(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetResolution> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "test Agent target resolution cancelled",
            ));
        }
        if agent_session_id != self.context.target.agent_session_id {
            return Err(AppError::not_found("test Agent not found"));
        }
        self.resolutions.lock().await.push(agent_session_id);
        Ok(self.context.target.clone())
    }

    /// Return a stable context containing two UI panes; each read keeps the original preferred
    /// binding.
    async fn target_context(
        &self,
        agent_session_id: AgentSessionId,
        _max_snapshot_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetContext> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test Agent context cancelled"));
        }
        if agent_session_id != self.context.target.agent_session_id {
            return Err(AppError::not_found("test Agent not found"));
        }
        Ok(self.context.clone())
    }

    /// This regression does not generate text previews.
    async fn preview_text(
        &self,
        _agent_session_id: AgentSessionId,
        _text: String,
        _max_bytes: usize,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTextPreview> {
        unused_port()
    }

    /// This regression does not submit text to the Agent CLI.
    async fn send_command_block_text(
        &self,
        _request: SendAgentCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTextSubmissionReceipt> {
        unused_port()
    }

    /// Record the explicitly read pane snapshot; this is an observation and must not change the
    /// secondary target into the preferred binding.
    async fn record_terminal_snapshot(
        &self,
        request: AgentTerminalSnapshotRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<()> {
        if request.agent_session_id != self.view.session.agent_session_id {
            return Err(AppError::not_found("test Agent not found"));
        }
        self.recorded.lock().await.push(request.target_session_id);
        Ok(())
    }
}

/// Build an Agent CLI terminal that can be referenced by both the Agent session and target_context.
fn agent_cli(agent_id: &AgentSessionId) -> SessionInfo {
    SessionInfo {
        session_id: SessionId::new(),
        target: SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("codex"),
            args: Vec::new(),
            working_directory: Some(PathBuf::from("C:/fixture/agent")),
            environment: BTreeMap::new(),
        }),
        owner: SessionOwner::Agent {
            agent_session_id: agent_id.clone(),
        },
        size: TerminalSize::default(),
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    }
}

/// Build a domain session containing only a stable binding identity, avoiding tests deriving a
/// binding from UI focus.
fn agent_record(
    agent_id: &AgentSessionId,
    tab_id: &TabId,
    binding: &AgentTargetBinding,
) -> (AgentSession, AgentSessionRecordProjection) {
    let launch = AgentSessionLaunch {
        command_label: "codex".to_owned(),
        shell: "codex.exe".to_owned(),
        args: Vec::new(),
        cwd: "C:/fixture/agent".to_owned(),
    };
    let session = AgentSession::new(
        agent_id.clone(),
        AgentProvider::Codex,
        None,
        "Split target fixture".to_owned(),
        "1792200000000".to_owned(),
        "C:/fixture".to_owned(),
        "C:/fixture/agents/sessions/split".to_owned(),
        launch.clone(),
        Some(AgentSessionScope::Tab {
            tab_id: tab_id.clone(),
        }),
        Some(binding.clone()),
    )
    .expect("fixture Agent record must satisfy domain invariants");
    let record = AgentSessionRecordProjection {
        session: AgentSessionRecordSessionProjection {
            schema_version: 1,
            agent_session_id: agent_id.to_string(),
            agent_id: AgentProvider::Codex,
            launcher_key: Some("codex/default".to_owned()),
            title: session.title.clone(),
            created_at: session.created_at.clone(),
            updated_at: session.updated_at.clone(),
            status: AgentSessionStatus::Active,
            workspace_root: session.workspace_root.clone(),
            session_root: session.session_root.clone(),
            launch: AgentSessionLaunchProjection {
                command_label: launch.command_label,
                shell: launch.shell,
                args: launch.args,
                cwd: launch.cwd,
            },
            scope: session.scope.clone(),
            target: session.target.clone(),
        },
        provider: None,
        resume_recovery: None,
        target_binding: Some(AgentTargetBindingContextProjection {
            schema_version: 1,
            agent_session_id: agent_id.to_string(),
            scope: Some(AgentSessionScope::Tab {
                tab_id: tab_id.clone(),
            }),
            binding: AgentTargetBindingContextBindingProjection {
                binding_id: binding.binding_id.clone(),
                generation: binding.generation,
                status: "ready".to_owned(),
                stale: false,
                pane_id: binding.pane_id.as_ref().map(ToString::to_string),
                tab_id: binding.tab_id.as_ref().map(ToString::to_string),
                target_terminal_session_id: binding
                    .terminal_session_id
                    .as_ref()
                    .map(ToString::to_string),
                target_ref: binding.target_ref.clone(),
                cwd: binding.cwd.clone(),
                shell: binding.shell.clone(),
            },
            agent_terminal: None,
            generated_at: "1792200000001".to_owned(),
        }),
        mcp_endpoint: None,
        paths: AgentSessionPathsProjection {
            workspace_root: session.workspace_root.clone(),
            session_root: session.session_root.clone(),
            session_toml: "C:/fixture/agents/sessions/split/session.toml".to_owned(),
            provider_toml: "C:/fixture/agents/sessions/split/provider.toml".to_owned(),
            context: AgentSessionContextPathsProjection {
                target_binding_json: "C:/fixture/agents/sessions/split/context/target-binding.json"
                    .to_owned(),
                mcp_endpoint_json: "C:/fixture/agents/sessions/split/context/mcp-endpoint.json"
                    .to_owned(),
                terminal_snapshot_json:
                    "C:/fixture/agents/sessions/split/context/terminal-snapshot.json".to_owned(),
                workspace_snapshot_json:
                    "C:/fixture/agents/sessions/split/context/workspace-snapshot.json".to_owned(),
            },
        },
        diagnostics: Vec::new(),
    };
    (session, record)
}

/// Assemble a context with a fixed preferred pane; the snapshot text corresponds to the preferred
/// pane, avoiding confusion with the secondary pane content.
fn target_context(
    agent_id: &AgentSessionId,
    session: AgentSession,
    record: AgentSessionRecordProjection,
    binding: AgentTargetBinding,
    preferred_session: SessionId,
    preferred_output: &str,
) -> AgentTargetContext {
    AgentTargetContext {
        session: AgentSessionView {
            session,
            terminal: None,
            resume_recovery: None,
            resume_capability: AgentResumeCapability::MetadataUnavailable,
        },
        record,
        target: AgentTargetResolution {
            agent_session_id: agent_id.clone(),
            binding,
            resolved_session_id: Some(preferred_session.clone()),
            status: AgentTargetLiveStatus::Ready,
            observed_at_ms: 1792200000002,
        },
        snapshot: Some(PlainTextSnapshot {
            session_id: preferred_session,
            text: preferred_output.to_owned(),
            first_line: 0,
            line_count: 1,
            total_scrollback_lines: 1,
            truncated: false,
        }),
        captured_bytes: preferred_output.len(),
        redacted: false,
    }
}

/// Convert JSON arguments into the dispatch Map, keeping the production parse path rather than
/// constructing responses directly.
fn args(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .cloned()
        .expect("tool arguments are objects")
}

/// Read the structured content of a success response; absence means the dispatch shape drifted.
fn success_data(result: &rmcp::model::CallToolResult) -> &Value {
    result
        .structured_content
        .as_ref()
        .expect("tool returns structured content")
}

/// Uninvolved application ports must explicitly fail, avoiding the fake fabricating an
/// unverified success path.
fn unused_port<T>() -> AppResult<T> {
    Err(AppError::unsupported("unused split target test port"))
}

/// Fixed Agent command routing settings, verifying MCP reads the committed value per request
/// rather than a startup snapshot.
struct RoutingSettingsRepository {
    enabled: bool,
    fail: bool,
}

#[async_trait]
impl SettingsRepository for RoutingSettingsRepository {
    /// Return the current routing setting; fail simulates unreadable real config, ensuring callers
    /// cannot default to allowing visible-terminal writes.
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        if self.fail {
            return Err(AppError::infrastructure("test settings unreadable"));
        }
        let mut settings = SettingsSnapshot::default();
        settings.terminal.agent_commands_in_terminal = self.enabled;
        Ok(VersionedSettings {
            settings,
            revision: None,
        })
    }

    /// The routing regression does not write settings; returning the same projection avoids
    /// depending on disk CAS.
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        Ok(VersionedSettings {
            settings,
            revision: None,
        })
    }
}

#[async_trait]
impl ConfigurationRepository for RoutingSettingsRepository {
    /// The test repository is always writable, isolating startup restore logic.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        }
    }

    /// The routing regression only uses the typed settings port and does not parse raw documents.
    async fn read(&self, _path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        Err(AppError::unsupported(
            "routing regression only uses typed settings",
        ))
    }

    /// The routing regression does not simulate raw file writes.
    async fn write(
        &self,
        _path: ConfigDocumentPath,
        _source: String,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        Err(AppError::unsupported(
            "routing regression only uses typed settings",
        ))
    }

    /// The test repository does not seed the guide and keeps the current version state.
    fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        ConfigurationGuideStatus::Current
    }
}

/// Build a settings service that enables or disables the visible terminal.
fn routing_preferences(enabled: bool) -> PreferencesService {
    PreferencesService::new(Arc::new(RoutingSettingsRepository {
        enabled,
        fail: false,
    }))
}

/// Build a settings service whose read always fails, verifying writes do not silently fall back
/// to the visible terminal.
fn unreadable_routing_preferences() -> PreferencesService {
    PreferencesService::new(Arc::new(RoutingSettingsRepository {
        enabled: true,
        fail: true,
    }))
}

/// Shared fixture for the same-Tab UI session and preferred binding; the headless session is used
/// to verify background explicit writes.
struct RoutingFixture {
    sessions: Arc<SplitSessions>,
    agent: Arc<SplitAgent>,
    agent_id: AgentSessionId,
    ui_session: SessionId,
    headless_session: SessionId,
}

impl RoutingFixture {
    /// Assemble services with the scoped endpoint and real dispatch entry, injecting the settings
    /// repository only when needed.
    fn services(&self, preferences: Option<PreferencesService>, scoped: bool) -> McpServices {
        let mut services = McpServices::new(self.sessions.clone())
            .with_agents(self.agent.clone())
            .with_commands(commands_service::empty_commands_service(
                self.sessions.clone(),
            ));
        if let Some(preferences) = preferences {
            services = services.with_preferences(preferences);
        }
        if scoped {
            services = services.for_agent_session(self.agent_id.clone());
        }
        services
    }
}

/// Build a scoped Agent with a preferred UI pane and an independent headless session.
async fn routing_fixture() -> RoutingFixture {
    let agent_id = AgentSessionId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let sessions = Arc::new(SplitSessions::default());
    let ui_session = sessions
        .seed_ui_pane(&tab_id, &pane_id, "visible pane output")
        .await;
    let headless_session = sessions.seed_headless("headless output").await;

    let binding = AgentTargetBinding {
        binding_id: Some("binding-routing-3".to_owned()),
        generation: 3,
        pane_id: Some(pane_id),
        tab_id: Some(tab_id.clone()),
        terminal_session_id: Some(ui_session.clone()),
        target_ref: Some("local:routing".to_owned()),
        target_kind: Some("local".to_owned()),
        cwd: Some("C:/fixture/split".to_owned()),
        shell: Some("split-fixture-shell".to_owned()),
        live_status: AgentTargetLiveStatus::Ready,
        last_seen_at: Some("1792200000000".to_owned()),
    };
    let (session, record) = agent_record(&agent_id, &tab_id, &binding);
    let view = AgentSessionView {
        session: session.clone(),
        terminal: Some(agent_cli(&agent_id)),
        resume_recovery: None,
        resume_capability: AgentResumeCapability::MetadataUnavailable,
    };
    let context = target_context(
        &agent_id,
        session,
        record,
        binding,
        ui_session.clone(),
        "visible pane output",
    );
    RoutingFixture {
        sessions,
        agent: Arc::new(SplitAgent::new(view, context)),
        agent_id,
        ui_session,
        headless_session,
    }
}

/// Background execution gating for the same server is decided by Agent scope and settings; the
/// original binding identity is retained while disconnected.
///
/// @author kongweiguang
#[tokio::test]
async fn visible_agent_rejects_background_ssh_to_bound_host() {
    let mut fixture = routing_fixture().await;
    let bound_host = HostId::parse("bound-host").unwrap();
    let other_host = HostId::parse("other-host").unwrap();
    for (status, reference) in [
        (AgentTargetLiveStatus::Ready, "bound-host"),
        (AgentTargetLiveStatus::Stale, "ssh:bound-host"),
    ] {
        let binding = Arc::get_mut(&mut fixture.agent)
            .unwrap()
            .view
            .session
            .target
            .as_mut()
            .unwrap();
        binding.live_status = status;
        binding.target_kind = Some("ssh".to_owned());
        binding.target_ref = Some(reference.to_owned());
        let visible = fixture.services(Some(routing_preferences(true)), true);
        let rejected = crate::ssh_tools::enforce_agent_ssh_routing(
            &visible,
            &bound_host,
            &[],
            CancellationToken::new(),
        )
        .await
        .expect_err("visible routing must reject one-shot SSH to the bound host");
        let body = rejected.structured_content.unwrap();
        assert_eq!(body["errorKind"], "conflict");
        assert_eq!(body["data"]["route"], "visible");
        assert_eq!(body["data"]["hostId"], bound_host.as_str());
        assert_eq!(body["data"]["required"], "kerminal_agent_target_context");
        crate::ssh_tools::enforce_agent_ssh_routing(
            &visible,
            &other_host,
            &[],
            CancellationToken::new(),
        )
        .await
        .expect("explicit SSH to another host is independent of the binding");
    }

    for services in [
        fixture.services(Some(routing_preferences(false)), true),
        fixture.services(None, false),
    ] {
        crate::ssh_tools::enforce_agent_ssh_routing(
            &services,
            &bound_host,
            &[],
            CancellationToken::new(),
        )
        .await
        .expect("background mode and the global endpoint retain one-shot SSH");
    }
}

/// Two UI panes in the same Tab are discoverable through scoped target_context; explicitly reading
/// the secondary pane does not rebind the preferred target.
///
/// The regression covers: tabId/paneId of both panes in terminals are accurate; explicit snapshot
/// reads only the specified pane; target_context still returns the original preferred pane; a
/// closed or missing explicit target returns not_found with no fallback.
/// The real application target_context and UI split panes are outside this fixture and need
/// separate native verification.
///
/// @author kongweiguang
#[tokio::test]
async fn agent_scoped_context_discovers_split_panes_and_keeps_explicit_targets() {
    let agent_id = AgentSessionId::new();
    let tab_id = TabId::new();
    let pane_a = PaneId::new();
    let pane_b = PaneId::new();
    let preferred_output = "preferred pane A output";
    let secondary_output = "secondary pane B output";

    let sessions = Arc::new(SplitSessions::default());
    let session_a = sessions
        .seed_ui_pane(&tab_id, &pane_a, preferred_output)
        .await;
    let session_b = sessions
        .seed_ui_pane(&tab_id, &pane_b, secondary_output)
        .await;

    let binding = AgentTargetBinding {
        binding_id: Some("binding-split-7".to_owned()),
        generation: 7,
        pane_id: Some(pane_a.clone()),
        tab_id: Some(tab_id.clone()),
        terminal_session_id: Some(session_a.clone()),
        target_ref: Some("local:split-a".to_owned()),
        target_kind: Some("local".to_owned()),
        cwd: Some("C:/fixture/split".to_owned()),
        shell: Some("split-fixture-shell".to_owned()),
        live_status: AgentTargetLiveStatus::Ready,
        last_seen_at: Some("1792200000000".to_owned()),
    };
    let (session, record) = agent_record(&agent_id, &tab_id, &binding);
    let view = AgentSessionView {
        session: session.clone(),
        terminal: Some(agent_cli(&agent_id)),
        resume_recovery: None,
        resume_capability: AgentResumeCapability::MetadataUnavailable,
    };
    let context = target_context(
        &agent_id,
        session,
        record,
        binding,
        session_a.clone(),
        preferred_output,
    );
    let agent = Arc::new(SplitAgent::new(view, context));
    let services = McpServices::new(sessions.clone())
        .with_agents(agent.clone())
        .for_agent_session(agent_id.clone());

    let first = agent_tools::target_context(
        &services,
        args(json!({ "agentSessionId": agent_id.as_str() })),
        CancellationToken::new(),
    )
    .await;
    let first = success_data(&first);
    assert_eq!(
        first["nextHints"],
        json!([]),
        "fixtures without injected preferences keep the old empty hint contract"
    );
    assert_eq!(first["data"]["targetBinding"]["paneId"], pane_a.as_str());
    assert_eq!(
        first["data"]["targetBinding"]["targetTerminalSessionId"],
        session_a.as_str()
    );

    let terminals = first["data"]["terminals"]
        .as_array()
        .expect("target context exposes terminal list");
    assert_eq!(terminals.len(), 2, "both split panes stay discoverable");
    let pane_sessions = terminals
        .iter()
        .filter_map(|terminal| {
            Some((
                terminal["paneId"].as_str()?.to_owned(),
                terminal["sessionId"].as_str()?.to_owned(),
            ))
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        pane_sessions.get(pane_a.as_str()).map(String::as_str),
        Some(session_a.as_str())
    );
    assert_eq!(
        pane_sessions.get(pane_b.as_str()).map(String::as_str),
        Some(session_b.as_str())
    );
    for terminal in terminals {
        assert_eq!(
            terminal["tabId"],
            tab_id.as_str(),
            "both panes retain the same Tab identity"
        );
    }

    let snapshot_b = terminal_tools::snapshot(
        &services,
        args(json!({
            "sessionId": session_b.as_str(),
            "agentSessionId": agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let snapshot_b = success_data(&snapshot_b);
    assert_eq!(snapshot_b["data"]["snapshot"]["data"], secondary_output);
    assert_eq!(
        snapshot_b["data"]["session"]["sessionId"],
        session_b.as_str()
    );
    assert_eq!(snapshot_b["entities"][0]["id"], session_b.as_str());
    assert_eq!(
        agent.recorded_targets().await,
        vec![session_b.clone()],
        "explicit snapshot must record the secondary pane, not the preferred pane"
    );

    let after_read = agent_tools::target_context(
        &services,
        args(json!({ "agentSessionId": agent_id.as_str() })),
        CancellationToken::new(),
    )
    .await;
    let after_read = success_data(&after_read);
    assert_eq!(
        after_read["data"]["targetBinding"]["paneId"],
        pane_a.as_str()
    );
    assert_eq!(
        after_read["data"]["targetBinding"]["targetTerminalSessionId"],
        session_a.as_str(),
        "reading another pane must not rebind the Agent preferred target"
    );

    let closed = terminal_tools::close(
        &services,
        args(json!({
            "sessionId": session_b.as_str(),
            "agentSessionId": agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        success_data(&closed)["entities"][0]["id"],
        session_b.as_str()
    );

    let closed_snapshot = terminal_tools::snapshot(
        &services,
        args(json!({
            "sessionId": session_b.as_str(),
            "agentSessionId": agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let closed_snapshot = closed_snapshot
        .structured_content
        .expect("closed explicit target still returns a structured error");
    assert_eq!(closed_snapshot["errorKind"], "not_found");
    assert!(
        !closed_snapshot.to_string().contains(preferred_output),
        "a closed explicit target must not fall back to the preferred pane"
    );

    let missing = SessionId::new();
    let missing_snapshot = terminal_tools::snapshot(
        &services,
        args(json!({
            "sessionId": missing.as_str(),
            "agentSessionId": agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let missing_snapshot = missing_snapshot
        .structured_content
        .expect("unknown explicit target returns a structured error");
    assert_eq!(missing_snapshot["errorKind"], "not_found");
    assert!(
        !missing_snapshot.to_string().contains(preferred_output),
        "an unknown explicit target must not resolve to any known pane"
    );

    let missing_close = terminal_tools::close(
        &services,
        args(json!({
            "sessionId": missing.as_str(),
            "agentSessionId": agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        missing_close
            .structured_content
            .expect("unknown close returns a structured error")["errorKind"],
        "not_found"
    );

    let final_context = agent_tools::target_context(
        &services,
        args(json!({ "agentSessionId": agent_id.as_str() })),
        CancellationToken::new(),
    )
    .await;
    let final_context = success_data(&final_context);
    assert_eq!(
        final_context["data"]["targetBinding"]["paneId"],
        pane_a.as_str()
    );
    assert_eq!(
        final_context["data"]["targetBinding"]["targetTerminalSessionId"],
        session_a.as_str(),
        "failed explicit targets must not replace or clear the original binding"
    );
}

/// Verify assistant identity through the real HTTP path, ensuring self-discovery and terminal
/// writes both read the same session scope.
///
/// @author kongweiguang
#[tokio::test]
async fn scoped_http_write_obeys_background_preference() {
    use rmcp::{
        ServiceExt,
        model::{CallToolRequestParams, ClientConfig},
        transport::streamable_http_client::{
            StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        },
    };

    let fixture = routing_fixture().await;
    let config = crate::McpServerConfig::new("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut server = crate::McpServer::start(
        &tokio::runtime::Handle::current(),
        fixture.services(Some(routing_preferences(false)), false),
        config,
    )
    .await
    .expect("启动隔离的回环 MCP 服务");
    let url = server.agent_endpoint(&fixture.agent_id);
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url),
        ))
        .await
        .expect("通过助手专用地址连接 MCP");
    let guide = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("kerminal_help").with_arguments(args(json!({
                "topic": "operation",
                "intent": "ssh-command"
            }))),
        )
        .await
        .expect("取得 scoped MCP 操作指南");
    assert_eq!(
        success_data(&guide)["data"]["workflow"][0]["toolId"],
        "kerminal_agent_target_context"
    );
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("terminal_write").with_arguments(args(json!({
                "sessionId": fixture.ui_session.as_str(),
                "data": "echo visible\n"
            }))),
        )
        .await
        .expect("收到结构化拒绝");
    assert_eq!(
        result.structured_content.unwrap()["data"]["route"],
        "background"
    );
    assert!(fixture.sessions.writes().await.is_empty());
    client.cancel().await.expect("关闭 MCP 客户端");
    server.shutdown().await.expect("关闭隔离的 MCP 服务");
}

/// Background mode rejects scoped visible-terminal writes while keeping explicit headless, global
/// tools, and read-only context.
///
/// The regression covers: implicit writes do not resolve preferred; explicit UI, Agent CLI, and
/// exited sessions cannot reach the writer; explicit Running MCP headless remains writable
/// (including when settings are unreadable); global calls with agentSessionId are unaffected by
/// this switch; implicit writes do not pass when settings are unreadable.
///
/// @author kongweiguang
#[tokio::test]
async fn background_routing_rejects_visible_writes_and_keeps_background_paths() {
    let fixture = routing_fixture().await;
    let services = fixture.services(Some(routing_preferences(false)), true);

    let implicit = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo implicit\n",
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let implicit = implicit
        .structured_content
        .expect("background implicit write returns a structured error");
    assert_eq!(implicit["errorKind"], "conflict");
    assert_eq!(implicit["data"]["route"], "background");
    for expected in ["ssh_command", "terminal_create"] {
        assert!(
            implicit["summary"].to_string().contains(expected),
            "rejection must point at {expected}"
        );
    }
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "implicit rejection must happen before the writer"
    );
    assert_eq!(
        fixture.agent.resolution_count().await,
        0,
        "implicit rejection must happen before preferred target resolution"
    );

    let ui = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo ui\n",
            "sessionId": fixture.ui_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        ui.structured_content
            .expect("background UI write returns a structured error")["errorKind"],
        "conflict"
    );
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "explicit UI rejection must happen before the writer"
    );

    // When the explicit headless id no longer exists, it must also fail before the writer and
    // prompt a re-create, not treat the application's generic not-found as a signal that it may
    // fall back to the visible terminal.
    let missing_session = SessionId::new();
    let missing = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo gone\n",
            "sessionId": missing_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let missing = missing
        .structured_content
        .expect("missing background session returns a structured error");
    assert_eq!(missing["errorKind"], "conflict");
    assert_eq!(missing["data"]["fallback"], "terminal_create");
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "missing background session must fail before the writer"
    );

    // The Agent's own CLI is not a background command landing point, just like the UI; only a
    // terminal_create MCP session is writable.
    let agent_cli_session = fixture
        .sessions
        .seed_agent_cli(fixture.agent_id.clone(), "agent cli output")
        .await;
    let agent_cli = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo agent\n",
            "sessionId": agent_cli_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let agent_cli = agent_cli
        .structured_content
        .expect("background Agent CLI write returns a structured error");
    assert_eq!(agent_cli["errorKind"], "conflict");
    assert_eq!(agent_cli["data"]["route"], "background");
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "Agent CLI rejection must happen before the writer"
    );

    // Although a Service session is also headless, it is an internal orchestration target;
    // background mode accepts only the MCP owner.
    let service_session = fixture
        .sessions
        .seed_session(
            SessionOwner::Service {
                name: "split-fixture-service".to_owned(),
            },
            "service output",
        )
        .await;
    let service = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo service\n",
            "sessionId": service_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let service = service
        .structured_content
        .expect("background service session write returns a structured error");
    assert_eq!(service["errorKind"], "conflict");
    assert_eq!(service["data"]["route"], "background");
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "internal service sessions are not background command targets"
    );

    // An exited explicit headless session cannot continue writing either; a leftover target is a
    // signal to re-create.
    let exited_session = fixture
        .sessions
        .seed_exited_headless("exited headless output")
        .await;
    let exited = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo exited\n",
            "sessionId": exited_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let exited = exited
        .structured_content
        .expect("exited background session returns a structured error");
    assert_eq!(exited["errorKind"], "conflict");
    assert_eq!(exited["data"]["fallback"], "terminal_create");
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "exited background session must fail before the writer"
    );

    // Even with an explicit agentSessionId, the global endpoint is not part of the right-side
    // scoped routing.
    let global = fixture.services(Some(routing_preferences(false)), false);
    let global_write = terminal_tools::write(
        &global,
        args(json!({
            "data": "echo external\n",
            "sessionId": fixture.ui_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    success_data(&global_write);

    let headless = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo headless\n",
            "sessionId": fixture.headless_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    success_data(&headless);
    let writes = fixture.sessions.writes().await;
    assert_eq!(
        writes.len(),
        2,
        "global and explicit headless writes execute"
    );
    assert_eq!(writes[0].0, fixture.ui_session);
    assert_eq!(writes[1].0, fixture.headless_session);

    let context = agent_tools::target_context(
        &services,
        args(json!({ "agentSessionId": fixture.agent_id.as_str() })),
        CancellationToken::new(),
    )
    .await;
    let hints = success_data(&context)["nextHints"].to_string();
    assert!(
        hints.contains("后台执行") && hints.contains("terminal_create"),
        "background hint must name background execution and local headless creation"
    );
    assert!(
        hints.contains("ssh_command"),
        "background hint must name the non-interactive SSH path"
    );

    let unreadable = fixture.services(Some(unreadable_routing_preferences()), true);
    let blocked = terminal_tools::write(
        &unreadable,
        args(json!({
            "data": "echo blocked\n",
            "sessionId": fixture.ui_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        blocked
            .structured_content
            .expect("unreadable settings returns a structured error")["errorKind"],
        "infrastructure"
    );
    assert_eq!(
        fixture.sessions.writes().await.len(),
        2,
        "unreadable settings must not silently fall back to visible mode"
    );

    // An explicit Running MCP headless session is already confirmed safe by owner/lifecycle, so it
    // should continue even without reading routing settings, avoiding a settings failure cutting
    // off the background recovery path.
    let unreadable_headless = terminal_tools::write(
        &unreadable,
        args(json!({
            "data": "echo unreadable headless\n",
            "sessionId": fixture.headless_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    success_data(&unreadable_headless);
    assert_eq!(
        fixture.sessions.writes().await.len(),
        3,
        "explicit running MCP headless stays writable when settings are unreadable"
    );

    // An implicit write cannot confirm whether the target is visible, so it must fail when
    // settings are unreadable and must not resolve the preferred binding.
    let unreadable_implicit = terminal_tools::write(
        &unreadable,
        args(json!({
            "data": "echo unreadable implicit\n",
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        unreadable_implicit
            .structured_content
            .expect("unreadable implicit write returns a structured error")["errorKind"],
        "infrastructure"
    );
    assert_eq!(
        fixture.agent.resolution_count().await,
        0,
        "unreadable implicit write must fail before preferred target resolution"
    );
    assert_eq!(
        fixture.sessions.writes().await.len(),
        3,
        "unreadable implicit write must not reach the writer"
    );
    let unreadable_context = agent_tools::target_context(
        &unreadable,
        args(json!({ "agentSessionId": fixture.agent_id.as_str() })),
        CancellationToken::new(),
    )
    .await;
    assert!(
        success_data(&unreadable_context)["nextHints"]
            .to_string()
            .contains("无法读取 Agent 命令路由设置"),
        "context read must surface the unreadable setting instead of pretending visible mode"
    );
}

/// Without an injected settings repository, a scoped write must not default to allowing the
/// visible terminal.
///
/// An explicit Running MCP headless session is the only write path not depending on routing
/// settings; the offline fixture's read-only context keeps the original empty-hint contract,
/// avoiding expanding test wiring just to add a settings repository.
///
/// @author kongweiguang
#[tokio::test]
async fn missing_routing_settings_fail_closed_except_explicit_mcp_headless() {
    let fixture = routing_fixture().await;
    let services = fixture.services(None, true);

    let implicit = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo implicit missing settings\n",
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    let implicit = implicit
        .structured_content
        .expect("missing settings implicit write returns a structured error");
    assert_eq!(implicit["errorKind"], "unsupported");
    assert_eq!(implicit["data"]["route"], "unavailable");
    assert_eq!(implicit["data"]["fallback"], "terminal_create");
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "missing settings must not fall back to the visible preferred target"
    );
    assert_eq!(
        fixture.agent.resolution_count().await,
        0,
        "missing settings must fail before preferred target resolution"
    );

    let ui = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo ui missing settings\n",
            "sessionId": fixture.ui_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        ui.structured_content
            .expect("missing settings UI write returns a structured error")["errorKind"],
        "unsupported"
    );
    assert!(
        fixture.sessions.writes().await.is_empty(),
        "missing settings must not allow an explicit visible target"
    );

    let headless = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo headless without settings\n",
            "sessionId": fixture.headless_session.as_str(),
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    success_data(&headless);
    assert_eq!(
        fixture.sessions.writes().await,
        vec![(
            fixture.headless_session.clone(),
            b"echo headless without settings\n".to_vec()
        )],
        "explicit running MCP headless does not depend on routing settings"
    );

    assert!(
        terminal_tools::agent_routing_hints(&services, true)
            .await
            .is_empty(),
        "fixtures without injected preferences keep the old empty hint contract"
    );
}

/// Visible mode keeps preferred-target resolution and writes, and hints the bound main terminal
/// Tab in scoped target_context.
///
/// @author kongweiguang
#[tokio::test]
async fn visible_routing_keeps_preferred_write_and_exposes_live_hint() {
    let fixture = routing_fixture().await;
    let services = fixture.services(Some(routing_preferences(true)), true);

    let write = terminal_tools::write(
        &services,
        args(json!({
            "data": "echo visible\n",
            "agentSessionId": fixture.agent_id.as_str()
        })),
        CancellationToken::new(),
    )
    .await;
    success_data(&write);
    let writes = fixture.sessions.writes().await;
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].0, fixture.ui_session,
        "visible routing still targets the preferred UI terminal"
    );
    assert_eq!(fixture.agent.resolution_count().await, 1);

    let context = agent_tools::target_context(
        &services,
        args(json!({ "agentSessionId": fixture.agent_id.as_str() })),
        CancellationToken::new(),
    )
    .await;
    let hints = success_data(&context)["nextHints"].to_string();
    assert!(
        hints.contains("绑定的主终端 Tab") && hints.contains("terminal_write"),
        "visible hint must name the bound main terminal Tab and write tool"
    );
    let unavailable = terminal_tools::agent_routing_hints(&services, false).await;
    assert!(unavailable[0].contains("没有可用的首选终端"));
    assert!(!unavailable[0].contains("terminal_write"));
}
