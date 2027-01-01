//! The isolated Agent panel service ensures that interface testing does not access real configurations, CLI, or user workpaces.
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PreferencesService,
    agents::{
        AgentHistoryProjection, AgentHistoryRequest, AgentLaunchResolver, AgentLauncherCatalog,
        AgentResumeCapability, AgentService, AgentSessionView, AgentTargetContext,
        AgentTargetResolution, AgentTerminalSnapshotRequest, AgentTextPreview,
        AgentTextSubmissionReceipt, CreateAgentSessionFromHistoryRequest,
        CreateAgentSessionRequest, RenameAgentSessionTitleRequest, SendAgentCommandRequest,
    },
    preferences::{
        ConfigurationRepository, SettingsRepository, SettingsSnapshot, VersionedSettings,
    },
};
use kerminal_domain::{
    agents::{
        AgentLauncherKey, AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionScope,
        AgentTargetBinding,
    },
    identity::{AgentSessionId, SessionId},
    preferences::{
        ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode,
        ConfigurationRecoveryState,
    },
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// The default settings are handled by the real parser, thereby avoiding any need for manual manipulation of incomplete launcher directories.
struct ReadOnlySettings;

#[async_trait]
impl SettingsRepository for ReadOnlySettings {
    /// The default configuration isolates the memory snapshot and does not read from the user's workspace.
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        Ok(VersionedSettings {
            settings: SettingsSnapshot::default(),
            revision: None,
        })
    }

    /// Interface testing only reads the directory contents; it does not allow saving the configurations as if they were successfully processed.
    async fn save_settings(
        &self,
        _: SettingsSnapshot,
        _: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        Err(AppError::unsupported(
            "Agent visual fixture cannot save settings",
        ))
    }
}

#[async_trait]
impl ConfigurationRepository for ReadOnlySettings {
    /// The test configuration remains in a readable/writable state in memory. However, any actual writes are rejected.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        }
    }

    /// The launcher directory does not rely on configuration files for its operation.
    async fn read(&self, _: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        Err(AppError::unsupported(
            "Agent visual fixture does not read documents",
        ))
    }

    /// Without modifying the actual configuration, accidental writes must fail explicitly.
    async fn write(
        &self,
        _: ConfigDocumentPath,
        _: String,
        _: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        Err(AppError::unsupported(
            "Agent visual fixture cannot write documents",
        ))
    }
}

/// Historical requests can be temporarily blocked, allowing tests to observe the actual state of updates without relying on timing competitions.
pub(crate) struct FixtureAgentService {
    view: AgentSessionView,
    catalog: AgentLauncherCatalog,
    hold_history: AtomicBool,
    fail_history: AtomicBool,
    history_gate: Semaphore,
    history_loads: AtomicUsize,
    /// Record any unimplemented operations that are triggered during the testing process. Distinguish between cases where the operation fails to start, and those where the attempt to start fails.
    unsupported_operations: Mutex<Vec<&'static str>>,
}

impl FixtureAgentService {
    /// Use the default settings to parse the actual Launcher directory; the test session is independent of any local paths.
    pub(crate) async fn new(view: AgentSessionView) -> Self {
        let preferences = Arc::new(PreferencesService::new(Arc::new(ReadOnlySettings)));
        let resolver = AgentLaunchResolver::new(preferences);
        let catalog = resolver
            .launcher_catalog(&CancellationToken::new())
            .await
            .expect("default launcher catalog");
        Self {
            view,
            catalog,
            hold_history: AtomicBool::new(false),
            fail_history: AtomicBool::new(false),
            history_gate: Semaphore::new(0),
            history_loads: AtomicUsize::new(0),
            unsupported_operations: Mutex::new(Vec::new()),
        }
    }

    /// Count the number of times an unimplemented operation is actually called as a result of certain triggers. 0 indicates that the interface never initiates such actions at all.
    pub(crate) fn unsupported_operation_count(&self, name: &str) -> usize {
        self.unsupported_operations
            .lock()
            .expect("fixture unsupported operation lock")
            .iter()
            .filter(|operation| **operation == name)
            .count()
    }

    /// Expose the actual number of historical queries, so that regression testing can distinguish between “only updating candidates” and “rereading history”.
    pub(crate) fn history_loads(&self) -> usize {
        self.history_loads.load(Ordering::SeqCst)
    }

    /// This will block the next historical query, allowing the test to check the actual layout during the refresh period.
    pub(crate) fn hold_history(&self) {
        self.hold_history.store(true, Ordering::SeqCst);
    }

    /// After freeing up the blocked queries, normal queries can continue to be processed.
    pub(crate) fn release_history(&self) {
        self.hold_history.store(false, Ordering::SeqCst);
        self.history_gate.add_permits(1);
    }

    /// Simulate failures and recover operations through actual query results. Do not directly alter the verified status of the panels.
    pub(crate) fn set_history_failure(&self, fail: bool) {
        self.fail_history.store(fail, Ordering::SeqCst);
    }
}

/// Create a isolated session with the Running Agent-owned PTY for reuse in the first frame of testing with the built-in AgentLauncher.
///
/// @author kongweiguang
pub(crate) fn fixture_agent_view() -> AgentSessionView {
    let id = AgentSessionId::new();
    let session = AgentSession::new(
        id.clone(),
        AgentProvider::Codex,
        None,
        "Codex".to_owned(),
        // The persistence format is a string representing the Unix epoch in seconds. The value of this parameter should be the same as that used in the production environment’s file paths, to avoid any potential issues related to parsing errors.
        "1792368000".to_owned(),
        "workspace".to_owned(),
        "workspace/agents/session".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "workspace/agents/session".to_owned(),
        },
        Some(AgentSessionScope::Global),
        None,
    )
    .expect("valid isolated Agent session");
    AgentSessionView {
        session,
        terminal: Some(SessionInfo {
            session_id: SessionId::new(),
            target: SessionTarget::Local(LocalSessionTarget {
                program: "codex".into(),
                args: Vec::new(),
                working_directory: None,
                environment: Default::default(),
            }),
            owner: SessionOwner::Agent {
                agent_session_id: id,
            },
            size: TerminalSize::default(),
            lifecycle: SessionLifecycle::Running,
            exit_status: None,
        }),
        resume_capability: AgentResumeCapability::MetadataUnavailable,
        resume_recovery: None,
    }
}

macro_rules! impl_fixture_service {
    ($( $name:ident ($($arg:ident : $ty:ty),*) -> $result:ty; )*) => {
        #[async_trait]
        impl AgentService for FixtureAgentService {
    $(
        /// Only the queries required for this test are implemented. Operations that are not covered
        /// cannot create false successes. The invocation names are recorded for differentiation
        /// between "no actions initiated on the interface" and "actions initiated but service
        /// failed".
        async fn $name(&self, $($arg: $ty),*) -> AppResult<$result> {
            $(let _ = $arg;)*
            self.unsupported_operations
                .lock()
                .expect("fixture unsupported operation lock")
                .push(stringify!($name));
            Err(AppError::unsupported("unused Agent visual fixture operation"))
        }
    )*

    /// Use the parsed directory to ensure that the menu entries match exactly with the actual product catalog.
    async fn launcher_catalog(&self, _: CancellationToken) -> AppResult<AgentLauncherCatalog> {
        Ok(self.catalog.clone())
    }

    /// A controlled receipt always retains the same running session, and accepts cancellations
    /// during the waiting period to avoid leaving tasks unresolved. When a real query is initiated,
    /// the count is reset, allowing regression testing to ensure that any proposed changes do not
    /// inadvertently overwrite existing history.
    async fn history(&self, _: AgentHistoryRequest, cancellation: CancellationToken) -> AppResult<AgentHistoryProjection> {
        self.history_loads.fetch_add(1, Ordering::SeqCst);
        if self.hold_history.load(Ordering::SeqCst) {
            tokio::select! {
                permit = self.history_gate.acquire() => { permit.expect("fixture gate remains open").forget(); }
                _ = cancellation.cancelled() => return Err(AppError::cancelled("fixture history cancelled")),
            }
        }
        if self.fail_history.load(Ordering::SeqCst) {
            return Err(AppError::infrastructure("isolated history read failed"));
        }
        Ok(AgentHistoryProjection {
            sessions: vec![self.view.clone()],
            visible_session_ids: vec![self.view.session.agent_session_id.clone()],
            current_target_count: 1,
            all_count: 1,
            archived_count: 0,
        })
    }

        }
    };
}

impl_fixture_service! {
    configure_mcp_endpoint(endpoint: Option<String>, cancellation: CancellationToken) -> ();
    select_launcher(key: AgentLauncherKey, cancellation: CancellationToken) -> AgentLauncherCatalog;
    create(request: CreateAgentSessionRequest, cancellation: CancellationToken) -> AgentSessionView;
    list(cancellation: CancellationToken) -> Vec<AgentSessionView>;
    create_from_history(request: CreateAgentSessionFromHistoryRequest, cancellation: CancellationToken) -> AgentSessionView;
    rename_title(request: RenameAgentSessionTitleRequest, cancellation: CancellationToken) -> AgentSessionView;
    get(id: AgentSessionId, cancellation: CancellationToken) -> AgentSessionView;
    resume(id: AgentSessionId, cancellation: CancellationToken) -> AgentSessionView;
    archive(id: AgentSessionId, cancellation: CancellationToken) -> AgentSessionView;
    bind_preferred_target(id: AgentSessionId, binding: AgentTargetBinding, cancellation: CancellationToken) -> AgentSessionView;
    resolve_preferred_target(id: AgentSessionId, cancellation: CancellationToken) -> AgentTargetResolution;
    target_context(id: AgentSessionId, max_snapshot_bytes: usize, cancellation: CancellationToken) -> AgentTargetContext;
    preview_text(id: AgentSessionId, text: String, max_bytes: usize, cancellation: CancellationToken) -> AgentTextPreview;
    send_command_block_text(request: SendAgentCommandRequest, cancellation: CancellationToken) -> AgentTextSubmissionReceipt;
    record_terminal_snapshot(request: AgentTerminalSnapshotRequest, cancellation: CancellationToken) -> ();
}
