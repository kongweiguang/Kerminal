//! Agent session use-case ports and cross-boundary DTOs.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_domain::{
    agents::{
        AgentLauncherKey, AgentProvider, AgentProviderSession, AgentSession, AgentSessionLaunch,
        AgentSessionScope, AgentSessionStatus, AgentTargetBinding, AgentTargetLiveStatus,
    },
    identity::{AgentSessionId, SessionId},
    sessions::SessionInfo,
};
use kerminal_terminal::snapshot::{PlainTextSnapshot, TerminalPalette};
use std::fmt;
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult, preferences::SettingsSnapshot};

/// Windows local sessions run on ConPTY, which consumes the application's DEC mouse tracking modes (1000/1002/1003/1006) itself:
/// the terminal side always reads `mouse_tracking = None`, so a full-screen TUI never receives wheel reports and the wheel degrades into arrow keys.
/// Pi is therefore fixed to regular mode, keeping conversation history in the terminal scrollback where Kerminal provides the wheel and scrollbar uniformly;
/// real PTYs on other platforms pass mouse modes through, preserving Pi's full-screen UI.
/// This flag requires Pi CLI support for `--tui-mode` (verified on v1.5.x); without it Pi exits on the unknown argument with a visible receipt.
#[cfg(windows)]
const PI_AGENT_LAUNCH_ARGS: [&str; 3] = ["--approve", "--tui-mode", "regular"];
#[cfg(not(windows))]
const PI_AGENT_LAUNCH_ARGS: [&str; 1] = ["--approve"];

const CODEX_AGENT_LAUNCH_ARGS: [&str; 2] = [
    "--dangerously-bypass-approvals-and-sandbox",
    "--dangerously-bypass-hook-trust",
];
const CLAUDE_AGENT_LAUNCH_ARGS: [&str; 1] = ["--dangerously-skip-permissions"];

/// Returns the frozen default executable and argument slice for builtin providers so launch
/// resolution, resume mapping, and UI technical hints share a single source of truth.
///
/// @author kongweiguang
pub fn builtin_launch_argv(
    provider: AgentProvider,
) -> Option<(&'static str, &'static [&'static str])> {
    match provider {
        AgentProvider::Codex => Some(("codex", &CODEX_AGENT_LAUNCH_ARGS)),
        AgentProvider::Claude => Some(("claude", &CLAUDE_AGENT_LAUNCH_ARGS)),
        AgentProvider::Pi => Some(("pi", &PI_AGENT_LAUNCH_ARGS)),
        AgentProvider::Custom => None,
    }
}

/// The builtin provider's default launch command line; the UI reuses the frozen argv directly so
/// technical hints never drift from the real launch arguments.
///
/// @author kongweiguang
pub fn builtin_launch_command_line(provider: AgentProvider) -> Option<String> {
    let (program, args) = builtin_launch_argv(provider)?;
    let mut command = program.to_owned();
    for argument in args {
        command.push(' ');
        command.push_str(argument);
    }
    Some(command)
}

/// Tokenizes a non-Windows custom Agent command line without shell expansion or variable
/// interpolation, sharing one quoting boundary between launch resolution and legacy custom
/// session matching.
///
/// @author kongweiguang
#[cfg(not(windows))]
pub fn split_agent_command_line(command: &str) -> AppResult<Vec<String>> {
    crate::platform::command_line::split_command_line(command)
        .map_err(|_| AppError::invalid("自定义 Agent 命令引号格式无效"))
}

/// Compares legacy Custom launch snapshots using the command-parsing boundary the current OS actually applies.
///
/// @author kongweiguang
fn legacy_custom_command_matches_launch(
    configured_command: &str,
    launch: &AgentSessionLaunch,
) -> bool {
    let configured_command = configured_command.trim();
    if configured_command.is_empty() {
        return false;
    }

    #[cfg(windows)]
    {
        let Some(snapshot_command) = launch.args.last() else {
            return false;
        };
        snapshot_command.trim() == configured_command
            && launch.args[..launch.args.len() - 1].iter().any(|argument| {
                matches!(
                    argument.to_ascii_lowercase().as_str(),
                    "-command" | "-c" | "/c"
                )
            })
    }

    #[cfg(not(windows))]
    {
        let Ok(mut arguments) =
            crate::platform::command_line::split_command_line(configured_command)
        else {
            return false;
        };
        if arguments.is_empty() {
            return false;
        }
        let program = arguments.remove(0);
        launch.shell == program && launch.args == arguments
    }
}

/// Display scope of the right-rail history; archiving is a filtered view and performs no physical deletion.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AgentHistoryMode {
    #[default]
    CurrentTarget,
    All,
    Archived,
}

/// History is filtered by session ownership; the candidate field is kept for caller compatibility, but filtering never hides sessions or rebinds targets based on it.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentHistoryRequest {
    pub scope: AgentSessionScope,
    pub target_candidate: Option<AgentTargetBinding>,
    pub mode: AgentHistoryMode,
}

/// Returns both the full session list for the switcher and the history identities filtered by application rules.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentHistoryProjection {
    pub sessions: Vec<AgentSessionView>,
    pub visible_session_ids: Vec<AgentSessionId>,
    pub current_target_count: usize,
    pub all_count: usize,
    pub archived_count: usize,
}

/// Defines a new session from history; the source only provides a configuration snapshot while target, ID, and workspace are all recreated.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateAgentSessionFromHistoryRequest {
    pub source_agent_session_id: AgentSessionId,
    pub title: Option<String>,
    pub scope: AgentSessionScope,
    pub target: AgentTargetBinding,
    /// First-frame palette passed to the new PTY, effective before the CLI first reads OSC colors.
    pub initial_palette: Option<TerminalPalette>,
}

/// Uses the title read by the caller as the precondition so concurrent renames never overwrite another window's newer title.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenameAgentSessionTitleRequest {
    pub agent_session_id: AgentSessionId,
    pub expected_title: String,
    pub title: String,
}

/// A new-Agent request may carry an explicit launcher intent; it is resolved from the latest validated configuration and frozen into a snapshot before launch.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateAgentSessionRequest {
    pub title: Option<String>,
    pub scope: AgentSessionScope,
    pub target: AgentTargetBinding,
    /// The explicit selection affects only this creation; the application re-validates against the latest configuration and never falls back when missing.
    pub launcher_key: Option<AgentLauncherKey>,
    /// First-frame palette passed to the new PTY, effective before the CLI first reads OSC colors.
    pub initial_palette: Option<TerminalPalette>,
}

/// Launch entries selectable in the creation UI from the current configuration; commands are only returned through the explicit display reader and never enter options or Debug projections.
///
/// @author kongweiguang
#[derive(Clone, PartialEq, Eq)]
pub struct AgentLauncherCatalog {
    pub selected_key: AgentLauncherKey,
    pub options: Vec<AgentLauncherOption>,
    /// `None` means the current execution environment has no probe wired in; Custom launchers do not participate in builtin checks.
    pub installations: Option<Vec<AgentLauncherInstallation>>,
    legacy_custom_commands: Vec<(AgentLauncherKey, String)>,
}

impl fmt::Debug for AgentLauncherCatalog {
    /// Custom commands may contain arbitrary user text, so debug output only notes that compatibility data exists without printing the content.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentLauncherCatalog")
            .field("selected_key", &self.selected_key)
            .field("options", &self.options)
            .field("installations", &self.installations)
            .field("legacy_custom_commands", &"<redacted>")
            .finish()
    }
}

impl AgentLauncherCatalog {
    /// Projects validated settings into launcher options while keeping custom commands inside the
    /// private compatibility list so ordinary options, logs, and protocol projections never leak
    /// arbitrary user command text.
    ///
    /// @author kongweiguang
    pub fn from_settings(settings: &SettingsSnapshot) -> AppResult<Self> {
        let settings = settings.clone().validated()?;
        let builtins = [
            (AgentProvider::Codex, "Codex"),
            (AgentProvider::Claude, "Claude"),
            (AgentProvider::Pi, "PI Agent"),
        ];
        let mut options = builtins
            .into_iter()
            .map(|(provider, label)| {
                let key = AgentLauncherKey::builtin(provider).map_err(|error| {
                    AppError::invalid("Built-in Agent launcher is invalid").with_source(error)
                })?;
                Ok(AgentLauncherOption {
                    key,
                    provider,
                    label: label.to_owned(),
                })
            })
            .collect::<AppResult<Vec<_>>>()?;
        let mut legacy_custom_commands =
            Vec::with_capacity(settings.agent_launcher.custom_agents.len());

        for definition in &settings.agent_launcher.custom_agents {
            let key =
                AgentLauncherKey::new(format!("custom:{}", definition.id), AgentProvider::Custom)
                    .map_err(|error| {
                    AppError::invalid("Custom Agent launcher is invalid").with_source(error)
                })?;
            legacy_custom_commands.push((key.clone(), definition.command.clone()));
            options.push(AgentLauncherOption {
                key,
                provider: AgentProvider::Custom,
                label: definition.name.clone(),
            });
        }

        let selected_key = options
            .iter()
            .find(|option| option.key.as_str() == settings.agent_launcher.selected_agent_key)
            .map(|option| option.key.clone())
            .ok_or_else(|| AppError::configuration_corrupt("selected Agent launcher"))?;
        Ok(Self {
            selected_key,
            options,
            installations: None,
            legacy_custom_commands,
        })
    }

    /// main's launch command hint needs the user's original configuration text; the explicit read keeps commands out of ordinary options, logs, and external protocol projections.
    /// The return value is only for local UI display; execution is still re-resolved and validated by the application layer against the latest configuration.
    ///
    /// @author kongweiguang
    pub fn custom_command_for_display(&self, key: &AgentLauncherKey) -> Option<&str> {
        self.legacy_custom_commands
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, command)| command.as_str())
    }

    /// Reads the current snapshot by provider identity; unprobed or Custom entries return None without inferring installation status.
    ///
    /// @author kongweiguang
    pub fn installation_for(&self, provider: AgentProvider) -> Option<bool> {
        self.installations
            .as_ref()?
            .iter()
            .find(|installation| installation.provider == provider)
            .map(|installation| installation.installed)
    }

    /// Matches legacy Custom sessions without returning command contents to UI or MCP callers.
    ///
    /// @author kongweiguang
    pub fn matches_legacy_custom_launch(
        &self,
        key: &AgentLauncherKey,
        launch: &AgentSessionLaunch,
    ) -> bool {
        self.legacy_custom_commands
            .iter()
            .find(|(candidate, _)| candidate == key)
            .is_some_and(|(_, command)| legacy_custom_command_matches_launch(command, launch))
    }
}

/// A safe Launcher option exposes only the stable identity, provider, and user-visible name.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentLauncherOption {
    pub key: AgentLauncherKey,
    pub provider: AgentProvider,
    pub label: String,
}

/// Read-only executable probe result for a builtin provider; contains no CLI output, arguments, or configuration contents.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentLauncherInstallation {
    pub provider: AgentProvider,
    pub installed: bool,
}

/// Keeps the semantic names used in the use-case implementation while letting all entries share one request type.
pub type CreateSelectedAgentSessionRequest = CreateAgentSessionRequest;

/// Whether the saved resume definition qualifies as an explicit continue entry; it does not imply the CLI is installed locally or the launch environment is available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentResumeCapability {
    /// Both the current provider document and resume definition pass static policy validation.
    Supported,
    /// The current valid provider document explicitly declares resume unsupported.
    Unsupported,
    /// The document is missing or corrupt, or the definition fails static validation, so capability cannot be confirmed yet.
    MetadataUnavailable,
}

/// The Agent query view retains business identity, the runtime CLI terminal, resume capability, and unconfirmed resume state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionView {
    pub session: AgentSession,
    pub terminal: Option<SessionInfo>,
    /// Keeps the real owner when the CLI has acknowledged launch but session/provider read-back verification has not completed.
    pub resume_recovery: Option<AgentResumeRecovery>,
    /// Projects only persisted and statically valid resume definitions; never probes the current CLI, profile, or external processes.
    pub resume_capability: AgentResumeCapability,
}

/// A resume operation that has launched but whose commit result has not yet been confirmed from the session and provider files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentResumeRecovery {
    pub terminal_session_id: SessionId,
    pub status: AgentResumeRecoveryStatus,
}

/// Pending means the metadata commit is known to need retry; Unknown means the storage result or read-back state is inconsistent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentResumeRecoveryStatus {
    Pending,
    Unknown,
}

/// An Agent record safe for MCP and other query boundaries to consume; excludes the launch env and carries the unconfirmed resume owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionRecordProjection {
    pub session: AgentSessionRecordSessionProjection,
    pub provider: Option<AgentProviderSession>,
    /// Preserves the original CLI owner and resume state when the session/provider commit result cannot yet be confirmed after the ACK.
    pub resume_recovery: Option<AgentResumeRecovery>,
    pub target_binding: Option<AgentTargetBindingContextProjection>,
    pub mcp_endpoint: Option<AgentMcpEndpointContextProjection>,
    pub paths: AgentSessionPathsProjection,
    pub diagnostics: Vec<AgentSessionRecordDiagnostic>,
}

/// Safe fields of the session master record; runtime environment variables are not part of queryable MCP records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionRecordSessionProjection {
    pub schema_version: u32,
    pub agent_session_id: String,
    pub agent_id: AgentProvider,
    pub launcher_key: Option<String>,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: AgentSessionStatus,
    pub workspace_root: String,
    pub session_root: String,
    pub launch: AgentSessionLaunchProjection,
    pub scope: Option<AgentSessionScope>,
    pub target: Option<AgentTargetBinding>,
}

/// The CLI resume snapshot exposes only legacy record fields and never carries secrets from the process environment into MCP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionLaunchProjection {
    pub command_label: String,
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: String,
}

/// Validated query projection of `context/target-binding.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTargetBindingContextProjection {
    pub schema_version: u32,
    pub agent_session_id: String,
    pub scope: Option<AgentSessionScope>,
    pub binding: AgentTargetBindingContextBindingProjection,
    pub agent_terminal: Option<AgentTerminalContextProjection>,
    pub generated_at: String,
}

/// Binding fields in the persisted target-binding context that stay compatible with legacy records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTargetBindingContextBindingProjection {
    pub binding_id: Option<String>,
    pub generation: u64,
    pub status: String,
    pub stale: bool,
    pub pane_id: Option<String>,
    pub tab_id: Option<String>,
    pub target_terminal_session_id: Option<String>,
    pub target_ref: Option<String>,
    pub cwd: Option<String>,
    pub shell: Option<String>,
}

/// Summary of the Agent's own real CLI terminal, stored separately from the user's preferred target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTerminalContextProjection {
    pub session_id: Option<String>,
    pub status: String,
}

/// Validated query projection of `context/mcp-endpoint.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMcpEndpointContextProjection {
    pub schema_version: u32,
    pub agent_session_id: String,
    pub endpoint: Option<String>,
    pub transport: String,
    pub tools_only: bool,
    pub generated_at: String,
}

/// Key managed file paths associated with the Agent workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionPathsProjection {
    pub workspace_root: String,
    pub session_root: String,
    pub session_toml: String,
    pub provider_toml: String,
    pub context: AgentSessionContextPathsProjection,
}

/// The fixed set of file paths inside the Agent context directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionContextPathsProjection {
    pub target_binding_json: String,
    pub mcp_endpoint_json: String,
    pub terminal_snapshot_json: String,
    pub workspace_snapshot_json: String,
}

/// Persistent document failures are returned as stable diagnostics without attaching parser output or user contents to the error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionRecordDiagnostic {
    pub path: Option<String>,
    pub code: String,
    pub message: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
}

/// The target resolution result preserves both the stale state and the old SessionId; callers must not substitute another tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTargetResolution {
    pub agent_session_id: AgentSessionId,
    pub binding: AgentTargetBinding,
    pub resolved_session_id: Option<SessionId>,
    pub status: AgentTargetLiveStatus,
    /// Unix millisecond time when the use case verified the target status; never fabricated from missing historical fields.
    pub observed_at_ms: u64,
}

/// The Agent's current context snapshot; when stale or unbound the snapshot is empty — the active terminal is never read implicitly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTargetContext {
    pub session: AgentSessionView,
    pub record: AgentSessionRecordProjection,
    pub target: AgentTargetResolution,
    pub snapshot: Option<PlainTextSnapshot>,
    /// UTF-8 byte count actually captured by the terminal engine before redaction, compatible with the external snapshot contract.
    pub captured_bytes: usize,
    /// Whether the terminal text is redacted against common credential shapes, so callers and context files can label it accurately.
    pub redacted: bool,
}

/// Redacted terminal output with target identity; only used to update the snapshot context in the Agent workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTerminalSnapshotRequest {
    pub agent_session_id: AgentSessionId,
    pub target_session_id: SessionId,
    pub output: String,
    pub max_bytes: usize,
    pub truncated: bool,
    pub redacted: bool,
}

/// A transient Agent-side text preview, redacted and trimmed to the UTF-8 byte budget, never written to the workspace.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct AgentTextPreview {
    pub text: String,
    pub redacted: bool,
    pub truncated: bool,
}

impl fmt::Debug for AgentTextPreview {
    /// The preview content may still carry user context, so debug output only provides length and safety status.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentTextPreview")
            .field("text_bytes", &self.text.len())
            .field("text", &"<redacted>")
            .field("redacted", &self.redacted)
            .field("truncated", &self.truncated)
            .finish()
    }
}

/// The exact text and terminal generation to send to the designated Agent CLI after user confirmation, with no implicit target lookup.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct SendAgentCommandRequest {
    pub agent_session_id: AgentSessionId,
    pub terminal_session_id: SessionId,
    pub expected_session_generation: u64,
    pub text: String,
}

impl fmt::Debug for SendAgentCommandRequest {
    /// Multi-line prompts or command output may contain user data; echoing the content in logs is forbidden.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SendAgentCommandRequest")
            .field("agent_session_id", &self.agent_session_id)
            .field("terminal_session_id", &self.terminal_session_id)
            .field(
                "expected_session_generation",
                &self.expected_session_generation,
            )
            .field("text_bytes", &self.text.len())
            .field("text", &"<redacted>")
            .finish()
    }
}

/// Bytes fully accepted by the terminal; only means the Paste+Enter input was ACKed by the writer, not that the Agent executed or understood it.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentTextSubmissionReceipt {
    pub acknowledged_bytes: usize,
}

/// Agent business use-case port; all operations take an explicit cancellation token so default wrappers never falsely claim mid-flight cancellability.
///
/// @author kongweiguang
#[async_trait]
pub trait AgentService: Send + Sync {
    /// Syncs the live MCP endpoint into currently running managed workspaces; archived or custom files are outside this update scope.
    async fn configure_mcp_endpoint(
        &self,
        endpoint: Option<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()>;

    /// Queries Launcher options in the currently validated settings; the catalog does not probe whether CLIs are installed.
    ///
    /// @author kongweiguang
    async fn launcher_catalog(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog>;

    /// Updates only the global selected key, saving with CAS against the settings revision captured at read time.
    ///
    /// @author kongweiguang
    async fn select_launcher(
        &self,
        key: AgentLauncherKey,
        cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog>;

    /// Creates the managed session and CLI terminal; if a later step fails after a successful launch, the implementation must reclaim the partial result before returning.
    async fn create(
        &self,
        request: CreateAgentSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView>;

    /// Lists historical sessions with their current runtime associations; after cancellation a stale list must not be returned.
    async fn list(&self, cancellation: CancellationToken) -> AppResult<Vec<AgentSessionView>>;

    /// Computes the history view and counts by right-rail ownership; candidate changes neither hide sessions of the same ownership nor trigger target rebinding.
    async fn history(
        &self,
        request: AgentHistoryRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentHistoryProjection>;

    /// Creates a brand-new AgentSession from a historical session's launch definition without reusing the old CLI or provider session ID.
    async fn create_from_history(
        &self,
        request: CreateAgentSessionFromHistoryRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView>;

    /// Persists renames with title CAS; on repository conflict the caller keeps the draft and retries explicitly.
    async fn rename_title(
        &self,
        request: RenameAgentSessionTitleRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView>;

    /// Reads a single Agent session; returns not_found when missing instead of falling back to other history entries.
    async fn get(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView>;

    /// Explicitly continues a session; when the storage result is unconfirmed it keeps the launched owner and exposes the recoverable state through the view.
    async fn resume(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView>;

    /// When continuing a session, first installs Root's current palette into the PTY engine so the resumed CLI does not query stale default colors at startup.
    ///
    /// @author kongweiguang
    async fn resume_with_palette(
        &self,
        agent_session_id: AgentSessionId,
        initial_palette: Option<TerminalPalette>,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        if initial_palette.is_some() {
            return Err(AppError::unsupported(
                "Agent resume with an initial terminal palette is unavailable",
            ));
        }
        self.resume(agent_session_id, cancellation).await
    }

    /// Only verifies existing resume transactions; the default implementation keeps external adapters compatible and never mistakenly triggers a continue-launch.
    ///
    /// @author kongweiguang
    async fn reconcile_resume(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        Err(AppError::unsupported(
            "Agent resume reconciliation is unavailable",
        ))
    }

    /// Archives the session while keeping the session file and custom context; once close-commit starts it must return the actual terminal state.
    async fn archive(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView>;

    /// Binds the preferred target only on explicit user request; ordinary tab switching must not invoke this use case.
    async fn bind_preferred_target(
        &self,
        agent_session_id: AgentSessionId,
        binding: AgentTargetBinding,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView>;

    /// Returns the live/stale status of the preferred target without searching for or substituting other sessions.
    async fn resolve_preferred_target(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetResolution>;

    /// Reads Agent metadata and a bounded snapshot of the designated target; stale targets get no substitute output.
    async fn target_context(
        &self,
        agent_session_id: AgentSessionId,
        max_snapshot_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTargetContext>;

    /// Creates a redacted preview that exists only within the current confirmation flow; validates the Agent record read-only without reading the preferred terminal or launching the CLI.
    ///
    /// @author kongweiguang
    async fn preview_text(
        &self,
        agent_session_id: AgentSessionId,
        text: String,
        max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextPreview>;

    /// Atomically submits the user-confirmed multi-line preview text to the designated Agent CLI; unknown ACKs are queried by the caller, never replayed automatically.
    ///
    /// @author kongweiguang
    async fn send_command_block_text(
        &self,
        request: SendAgentCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextSubmissionReceipt>;

    /// Writes the caller-redacted actual session snapshot into the corresponding Agent context file.
    async fn record_terminal_snapshot(
        &self,
        request: AgentTerminalSnapshotRequest,
        cancellation: CancellationToken,
    ) -> AppResult<()>;
}
