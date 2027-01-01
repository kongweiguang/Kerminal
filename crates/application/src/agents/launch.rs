//! Resolves the currently validated Launcher preferences into one-shot CLI launch snapshots.
//!
//! @author kongweiguang

use std::{fmt, sync::Arc};

#[cfg(not(windows))]
use crate::platform::command_line::split_command_line;
use kerminal_domain::agents::{
    AgentLauncherKey, AgentProvider, AgentProviderSession, AgentSessionLaunch,
};
use kerminal_domain::sessions::LocalSessionTarget;

use crate::{
    AppError, AppResult, PreferencesService, ProfileService,
    agents::{AgentLauncherCatalog, AgentLauncherOption},
    preferences::{CustomAgentDefinition, SettingsSnapshot},
};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
type ProfileShellTarget = LocalSessionTarget;
#[cfg(not(windows))]
type ProfileShellTarget = ();

/// Windows local sessions run on ConPTY, which consumes the application's DEC mouse tracking modes (1000/1002/1003/1006) itself:
/// the terminal side always reads `mouse_tracking = None`, so a full-screen TUI never receives wheel reports and the wheel degrades into arrow keys.
/// Pi is therefore fixed to regular mode, keeping conversation history in the terminal scrollback where Kerminal provides the wheel and scrollbar uniformly;
/// real PTYs on other platforms pass mouse modes through, preserving Pi's full-screen UI.
/// This flag requires Pi CLI support for `--tui-mode` (verified on v1.5.x); without it Pi exits on the unknown argument with a visible receipt.
#[cfg(windows)]
const PI_AGENT_LAUNCH_ARGS: [&str; 3] = ["--approve", "--tui-mode", "regular"];
#[cfg(not(windows))]
const PI_AGENT_LAUNCH_ARGS: [&str; 1] = ["--approve"];

#[cfg(windows)]
const PI_AGENT_RESUME_COMMAND: &str = "pi --approve --tui-mode regular --continue";
#[cfg(not(windows))]
const PI_AGENT_RESUME_COMMAND: &str = "pi --approve --continue";

/// The Pi default resume command saved before the upgrade; still treated as the built-in default so old sessions are not misclassified as user-custom commands and lose resume.
const PI_AGENT_LEGACY_RESUME_COMMAND: &str = "pi --approve --continue";

const CODEX_AGENT_LAUNCH_ARGS: [&str; 2] = [
    "--dangerously-bypass-approvals-and-sandbox",
    "--dangerously-bypass-hook-trust",
];
const CLAUDE_AGENT_LAUNCH_ARGS: [&str; 1] = ["--dangerously-skip-permissions"];
const MAX_SAVED_RESUME_COMMAND_BYTES: usize = 8 * 1024;
const MAX_PROVIDER_SESSION_ID_BYTES: usize = 1024;

/// The resolved launch command; read only when creating a new session, never as the configuration source of a running session.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedAgentLauncher {
    pub provider: AgentProvider,
    pub launcher_key: AgentLauncherKey,
    pub command_label: String,
    pub program: String,
    pub args: Vec<String>,
}

impl fmt::Debug for ResolvedAgentLauncher {
    /// CLI arguments may contain secrets the user placed on the command line, so debug output only presents the argument count.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedAgentLauncher")
            .field("provider", &self.provider)
            .field("launcher_key", &self.launcher_key)
            .field("command_label", &self.command_label)
            .field("argument_count", &self.args.len())
            .field("command_values", &"<redacted>")
            .finish()
    }
}

impl ResolvedAgentLauncher {
    /// Freezes the configuration selection into a domain object snapshot; cwd is determined by the isolated workspace the application creates.
    pub fn into_session_launch(self, cwd: String) -> AppResult<AgentSessionLaunch> {
        let launch = AgentSessionLaunch {
            command_label: self.command_label,
            shell: self.program,
            args: self.args,
            cwd,
        };
        launch
            .validate()
            .map_err(|error| AppError::invalid("Agent 启动定义无效").with_source(error))?;
        Ok(launch)
    }
}

/// Every creation reads the configuration freshly; this resolver neither caches preferences nor touches existing session snapshots.
pub struct AgentLaunchResolver {
    preferences: Arc<PreferencesService>,
    profile_service: Option<Arc<ProfileService>>,
    installation_probe: Option<Arc<dyn AgentLauncherInstallationProbe>>,
}

/// A read-only application port; the adapter only checks whether a fixed CLI exists and never launches the command.
pub trait AgentLauncherInstallationProbe: Send + Sync {
    /// Checks a builtin command in the current process PATH, letting the caller cancel long directory scans.
    fn is_installed(&self, command: &str, cancellation: &CancellationToken) -> AppResult<bool>;
}

impl AgentLaunchResolver {
    /// Reuses the desktop composition root's PreferencesService so the UI and Agent creation share one configuration source.
    pub fn new(preferences: Arc<PreferencesService>) -> Self {
        Self {
            preferences,
            profile_service: None,
            installation_probe: None,
        }
    }

    /// Reuses the main workbench's profile selection; Windows custom commands are only handed to a recognized real shell.
    pub fn with_profile_service(mut self, profile_service: Arc<ProfileService>) -> Self {
        self.profile_service = Some(profile_service);
        self
    }

    /// Injects a read-only executable probe; unassembled tests and non-desktop callers stay in the unknown state.
    ///
    /// @author kongweiguang
    pub fn with_installation_probe(
        mut self,
        installation_probe: Arc<dyn AgentLauncherInstallationProbe>,
    ) -> Self {
        self.installation_probe = Some(installation_probe);
        self
    }

    /// Builds the catalog from validated settings and an optional read-only probe; never writes command contents or execution results into the configuration.
    ///
    /// @author kongweiguang
    pub async fn launcher_catalog(
        &self,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("Agent launcher catalog was cancelled"));
        }
        let settings = self.preferences.load_settings().await?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("Agent launcher catalog was cancelled"));
        }
        self.catalog_with_installations(&settings.settings, cancellation)
    }

    /// Only modifies the selected key and reuses the read-time revision verbatim for CAS, avoiding overwriting concurrent settings edits.
    ///
    /// @author kongweiguang
    pub async fn select_launcher(
        &self,
        key: AgentLauncherKey,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "Agent launcher selection was cancelled",
            ));
        }
        let current = self.preferences.load_settings().await?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "Agent launcher selection was cancelled",
            ));
        }
        let current_catalog = self.catalog_with_installations(&current.settings, cancellation)?;
        if !current_catalog
            .options
            .iter()
            .any(|option| option.key == key)
        {
            return Err(AppError::not_found(
                "Agent launcher is no longer configured",
            ));
        }
        if current_catalog.selected_key == key {
            return Ok(current_catalog);
        }

        let mut settings = current.settings;
        settings.agent_launcher.selected_agent_key = key.as_str().to_owned();
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "Agent launcher selection was cancelled",
            ));
        }
        let saved = self
            .preferences
            .save_settings(settings, current.revision)
            .await?;
        let mut catalog = launcher_catalog_from_settings(&saved.settings)?;
        catalog.installations = current_catalog.installations;
        Ok(catalog)
    }

    /// Status probing targets only fixed builtin commands and completes before any settings write to preserve commit semantics.
    ///
    /// @author kongweiguang
    fn catalog_with_installations(
        &self,
        settings: &SettingsSnapshot,
        cancellation: &CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        let mut catalog = launcher_catalog_from_settings(settings)?;
        let Some(probe) = self.installation_probe.as_ref() else {
            return Ok(catalog);
        };
        let mut installations = Vec::with_capacity(3);
        for (provider, command) in [
            (AgentProvider::Codex, "codex"),
            (AgentProvider::Claude, "claude"),
            (AgentProvider::Pi, "pi"),
        ] {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("Agent launcher probe was cancelled"));
            }
            installations.push(crate::agents::AgentLauncherInstallation {
                provider,
                installed: probe.is_installed(command, cancellation)?,
            });
        }
        catalog.installations = Some(installations);
        Ok(catalog)
    }

    /// Reads and validates the current selection; external edits affect later creations but never restart an active CLI.
    ///
    /// @author kongweiguang
    pub async fn resolve_selected(&self) -> AppResult<ResolvedAgentLauncher> {
        self.resolve_for_key(None, &CancellationToken::new()).await
    }

    /// Resolves the launch command from this call's explicit key or the latest persisted selection; a missing explicit key never falls back to the default.
    ///
    /// @author kongweiguang
    pub async fn resolve_for_key(
        &self,
        requested_key: Option<&AgentLauncherKey>,
        cancellation: &CancellationToken,
    ) -> AppResult<ResolvedAgentLauncher> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "Agent launcher resolution was cancelled",
            ));
        }
        let versioned = self.preferences.load_settings().await?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "Agent launcher resolution was cancelled",
            ));
        }
        let catalog = launcher_catalog_from_settings(&versioned.settings)?;
        let key = requested_key
            .cloned()
            .unwrap_or_else(|| catalog.selected_key.clone());
        if !catalog.options.iter().any(|option| option.key == key) {
            return Err(AppError::not_found(
                "Requested Agent launcher is no longer configured",
            ));
        }
        let mut settings = versioned.settings;
        settings.agent_launcher.selected_agent_key = key.as_str().to_owned();
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "Agent launcher resolution was cancelled",
            ));
        }
        #[cfg(windows)]
        if settings
            .agent_launcher
            .selected_agent_key
            .starts_with("custom:")
        {
            let profiles = self.profile_service.as_ref().ok_or_else(|| {
                AppError::unsupported("Windows 自定义 Agent 需要已装配的本地 profile 服务")
            })?;
            let shell = profiles.default_local_session_target().await?;
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled(
                    "Agent launcher resolution was cancelled",
                ));
            }
            return resolve_agent_launcher_with_shell(&settings, &shell);
        }
        resolve_agent_launcher(&settings)
    }

    /// Resumes from persisted provider metadata under the current frozen policy, sharing the pure resume-definition validation with the list projection.
    /// At runtime, missing commands are never derived from the provider type, and profile or CLI availability is never written as a metadata capability.
    ///
    /// @author kongweiguang
    pub(super) async fn resolve_resume_launch(
        &self,
        metadata: &AgentProviderSession,
        cwd: String,
    ) -> AppResult<AgentSessionLaunch> {
        let command = validated_resume_command(metadata)?;
        let (command_label, shell, args) =
            if is_frozen_default_resume_command(metadata.provider, command) {
                let (program, args) = builtin_resume_argv(
                    metadata.provider,
                    metadata.provider_session_id.as_deref(),
                )?;
                (resume_label(metadata.provider), program, args)
            } else {
                let (program, args) = self.resolve_profile_shell_command(command).await?;
                (resume_label(metadata.provider), program, args)
            };

        let launch = AgentSessionLaunch {
            command_label,
            shell,
            args,
            cwd,
        };
        launch
            .validate()
            .map_err(|error| AppError::invalid("Agent 恢复启动定义无效").with_source(error))?;
        Ok(launch)
    }

    /// Hands legacy single-line commands to the exactly recognized default shell; never guesses quoting rules or splits argv itself.
    async fn resolve_profile_shell_command(
        &self,
        command: &str,
    ) -> AppResult<(String, Vec<String>)> {
        let profiles = self.profile_service.as_ref().ok_or_else(|| {
            AppError::unsupported("恢复旧 Agent 命令需要已装配的本地 shell profile")
        })?;
        let target = profiles.default_local_session_target().await?;
        shell_command_target(&target, command)
    }
}

/// Projects validated settings into launcher options; builtin display names match the main selector, while command identity is still decided by the stable key.
/// Custom commands live only in private catalog fields for exact matching and explicit local hint reads.
///
/// @author kongweiguang
fn launcher_catalog_from_settings(settings: &SettingsSnapshot) -> AppResult<AgentLauncherCatalog> {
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
        let key = AgentLauncherKey::new(format!("custom:{}", definition.id), AgentProvider::Custom)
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
    Ok(AgentLauncherCatalog {
        selected_key,
        options,
        installations: None,
        legacy_custom_commands,
    })
}

/// Compares legacy Custom launch snapshots using the command-parsing boundary the current OS actually applies.
///
/// @author kongweiguang
pub(super) fn legacy_custom_command_matches_launch(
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
        let Ok(mut arguments) = split_command_line(configured_command) else {
            return false;
        };
        if arguments.is_empty() {
            return false;
        }
        let program = arguments.remove(0);
        launch.shell == program && launch.args == arguments
    }
}

/// Builds initial metadata for the current provider; the caller passes the provider only after AgentSession domain validation.
///
/// This function only creates the persisted value — it writes no files and launches no CLI; Custom never guesses the resume command or provider session ID.
///
/// @author kongweiguang
pub fn initial_provider_session(provider: AgentProvider) -> AgentProviderSession {
    let (resume_supported, resume_command) = match provider {
        AgentProvider::Codex => (true, Some("codex resume --last".to_owned())),
        AgentProvider::Claude => (true, Some("claude --continue".to_owned())),
        AgentProvider::Pi => (true, Some(PI_AGENT_RESUME_COMMAND.to_owned())),
        AgentProvider::Custom => (false, None),
    };
    AgentProviderSession {
        schema_version: 1,
        provider,
        provider_session_id: None,
        resume_command,
        resume_supported,
        last_resume_at: None,
    }
}

/// Reuses the resume entry's pure metadata validation so the list projection never reads the current shell profile or probes external CLIs.
///
/// @author kongweiguang
pub(super) fn validated_resume_command(metadata: &AgentProviderSession) -> AppResult<&str> {
    metadata.validate().map_err(|error| {
        AppError::configuration_corrupt("Agent provider metadata").with_source(error)
    })?;
    let command = require_saved_resume_command(metadata)?;
    if is_frozen_default_resume_command(metadata.provider, command) {
        builtin_resume_argv(metadata.provider, metadata.provider_session_id.as_deref())?;
    }
    Ok(command)
}

/// Requires a persisted resume command according to the current capability flag; missing builtin metadata must not be masked at runtime by the default policy.
///
/// @author kongweiguang
fn require_saved_resume_command(metadata: &AgentProviderSession) -> AppResult<&str> {
    if !metadata.resume_supported {
        return Err(AppError::unsupported(
            "此 Agent provider 未声明会话恢复能力",
        ));
    }
    let Some(command) = metadata.resume_command.as_deref() else {
        return Err(if metadata.provider == AgentProvider::Custom {
            AppError::unsupported("自定义 Agent 缺少已保存的恢复命令")
        } else {
            AppError::configuration_corrupt("Agent provider metadata")
        });
    };
    validate_saved_resume_command(command)
}

/// Validates persisted single-line commands so newlines, NULs, or overlong content never enter shell launch arguments.
fn validate_saved_resume_command(command: &str) -> AppResult<&str> {
    let command = command.trim();
    if command.is_empty()
        || command.len() > MAX_SAVED_RESUME_COMMAND_BYTES
        || command.chars().any(char::is_control)
    {
        return Err(AppError::invalid("Agent provider 恢复命令无效"));
    }
    Ok(command)
}

/// Accepts only bounded, control-character-free provider IDs and passes each as its own argv entry to the CLI.
fn validate_provider_session_id(session_id: &str) -> AppResult<&str> {
    let session_id = session_id.trim();
    if session_id.is_empty()
        || session_id.len() > MAX_PROVIDER_SESSION_ID_BYTES
        || session_id.chars().any(char::is_control)
        || session_id.starts_with('-')
    {
        return Err(AppError::invalid("Agent provider 会话 ID 无效"));
    }
    Ok(session_id)
}

/// Validates the current builtin provider's session identity and produces the frozen argv, sharing one policy between runtime and one-shot migration.
///
/// @author kongweiguang
pub fn builtin_resume_argv(
    provider: AgentProvider,
    provider_session_id: Option<&str>,
) -> AppResult<(String, Vec<String>)> {
    let provider_session_id = provider_session_id
        .map(validate_provider_session_id)
        .transpose()?;
    let (program, args) = match (provider, provider_session_id) {
        (AgentProvider::Codex, Some(id)) => ("codex", vec!["resume".to_owned(), id.to_owned()]),
        (AgentProvider::Codex, None) => ("codex", vec!["resume".to_owned(), "--last".to_owned()]),
        (AgentProvider::Claude, Some(id)) => ("claude", vec!["--resume".to_owned(), id.to_owned()]),
        (AgentProvider::Claude, None) => ("claude", vec!["--continue".to_owned()]),
        (AgentProvider::Pi, None) => (
            "pi",
            PI_AGENT_LAUNCH_ARGS
                .iter()
                .map(|argument| (*argument).to_owned())
                .chain(std::iter::once("--continue".to_owned()))
                .collect(),
        ),
        (AgentProvider::Pi, Some(_)) => {
            return Err(AppError::unsupported(
                "Pi provider 会话 ID 没有冻结的恢复参数映射",
            ));
        }
        (AgentProvider::Custom, _) => {
            return Err(AppError::unsupported(
                "自定义 Agent 只能使用显式保存的恢复命令",
            ));
        }
    };
    Ok((program.to_owned(), args))
}

/// The builtin provider's default launch command line; the UI reuses the frozen argv directly so technical hints never drift from the real launch arguments.
///
/// @author kongweiguang
pub fn builtin_launch_command_line(provider: AgentProvider) -> Option<String> {
    let (program, args): (&str, &[&str]) = match provider {
        AgentProvider::Codex => ("codex", &CODEX_AGENT_LAUNCH_ARGS),
        AgentProvider::Claude => ("claude", &CLAUDE_AGENT_LAUNCH_ARGS),
        AgentProvider::Pi => ("pi", &PI_AGENT_LAUNCH_ARGS),
        AgentProvider::Custom => return None,
    };
    let mut command = program.to_owned();
    for argument in args {
        command.push(' ');
        command.push_str(argument);
    }
    Some(command)
}

/// Only text identical to the frozen default command takes the structured builtin argument mapping.
/// Pi also accepts the pre-upgrade saved default (without `--tui-mode`) so historic sessions are not misclassified as user-custom commands.
fn is_frozen_default_resume_command(provider: AgentProvider, command: &str) -> bool {
    match provider {
        AgentProvider::Pi => {
            command == PI_AGENT_RESUME_COMMAND || command == PI_AGENT_LEGACY_RESUME_COMMAND
        }
        AgentProvider::Codex => command == "codex resume --last",
        AgentProvider::Claude => command == "claude --continue",
        AgentProvider::Custom => false,
    }
}

/// Provides a stable provider label for the UI without copying the potentially user-data-bearing resume command into the label.
fn resume_label(provider: AgentProvider) -> String {
    format!("{} resume", provider.as_str())
}

#[cfg(test)]
#[path = "../../tests/unit/agent_resume.rs"]
mod tests;

/// Recognizes command semantics purely by shell executable name, then preserves profile arguments and appends the original command; Windows Agent resume also strips persisted NoExit.
///
/// @author kongweiguang
fn shell_command_target(
    target: &LocalSessionTarget,
    command: &str,
) -> AppResult<(String, Vec<String>)> {
    let program = target
        .program
        .to_str()
        .ok_or_else(|| AppError::unsupported("本地 profile shell 路径不是有效文本"))?
        .to_owned();
    let basename = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&program)
        .to_ascii_lowercase();
    let mut args = target
        .args
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| AppError::unsupported("本地 profile shell 参数不是有效文本"))
        })
        .collect::<AppResult<Vec<_>>>()?;

    match basename.as_str() {
        "bash" | "zsh" => {
            reject_existing_command_mode(&args, &["-c", "--command"])?;
            args.push("-lc".to_owned());
            args.push(command.to_owned());
        }
        "sh" | "dash" | "ksh" | "mksh" => {
            reject_existing_command_mode(&args, &["-c", "--command"])?;
            args.push("-c".to_owned());
            args.push(command.to_owned());
        }
        "fish" => {
            reject_existing_command_mode(&args, &["-c", "--command"])?;
            args.extend([
                "--login".to_owned(),
                "--command".to_owned(),
                command.to_owned(),
            ]);
        }
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => {
            reject_existing_command_mode(
                &args,
                &["-command", "-c", "-file", "-encodedcommand", "-e"],
            )?;
            #[cfg(windows)]
            remove_powershell_noexit_switches(&mut args);
            args.extend([
                "-NoLogo".to_owned(),
                "-Command".to_owned(),
                command.to_owned(),
            ]);
        }
        "cmd" | "cmd.exe" => {
            reject_existing_command_mode(&args, &["/c", "/k"])?;
            args.extend([
                "/d".to_owned(),
                "/s".to_owned(),
                "/c".to_owned(),
                command.to_owned(),
            ]);
        }
        _ => {
            return Err(AppError::unsupported(
                "本地 profile shell 方言未识别，无法恢复旧命令",
            ));
        }
    }
    Ok((program, args))
}

/// Avoids interpreter semantic ambiguity caused by appending a command after the user profile has already entered command mode.
fn reject_existing_command_mode(args: &[String], flags: &[&str]) -> AppResult<()> {
    if args
        .iter()
        .any(|argument| flags.iter().any(|flag| argument.eq_ignore_ascii_case(flag)))
    {
        return Err(AppError::unsupported("本地 profile shell 已指定命令模式"));
    }
    Ok(())
}

/// Maps the validated settings' selected key to a builtin CLI or the specified Custom argv.
pub fn resolve_agent_launcher(settings: &SettingsSnapshot) -> AppResult<ResolvedAgentLauncher> {
    resolve_agent_launcher_inner(settings, None)
}

/// Runs Windows custom commands in the known shell actually selected in the main workbench; the persisted result remains shell+args.
#[cfg(windows)]
fn resolve_agent_launcher_with_shell(
    settings: &SettingsSnapshot,
    shell: &LocalSessionTarget,
) -> AppResult<ResolvedAgentLauncher> {
    resolve_agent_launcher_inner(settings, Some(shell))
}

/// Only the Windows custom branch needs shell injection; other providers keep a deterministic executable and arguments.
fn resolve_agent_launcher_inner(
    settings: &SettingsSnapshot,
    shell: Option<&ProfileShellTarget>,
) -> AppResult<ResolvedAgentLauncher> {
    #[cfg(not(windows))]
    let _ = shell;
    let settings = settings.clone().validated()?;
    let selected = settings.agent_launcher.selected_agent_key.as_str();
    let (provider, key, command_label, program, args) = match selected {
        "builtin:codex" => (
            AgentProvider::Codex,
            selected.to_owned(),
            "Codex".to_owned(),
            "codex".to_owned(),
            CODEX_AGENT_LAUNCH_ARGS
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
        ),
        "builtin:claude" => (
            AgentProvider::Claude,
            selected.to_owned(),
            "Claude Code".to_owned(),
            "claude".to_owned(),
            CLAUDE_AGENT_LAUNCH_ARGS
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
        ),
        "builtin:pi" => (
            AgentProvider::Pi,
            selected.to_owned(),
            "Pi".to_owned(),
            "pi".to_owned(),
            PI_AGENT_LAUNCH_ARGS
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
        ),
        custom_key => {
            #[cfg(windows)]
            {
                let shell = shell.ok_or_else(|| {
                    AppError::unsupported("Windows 自定义 Agent 需要按实际本地 shell 解析启动命令")
                })?;
                resolve_custom_launcher(custom_key, &settings.agent_launcher.custom_agents, shell)?
            }
            #[cfg(not(windows))]
            {
                resolve_custom_launcher(custom_key, &settings.agent_launcher.custom_agents)?
            }
        }
    };
    let launcher_key = AgentLauncherKey::new(key, provider)
        .map_err(|error| AppError::invalid("Agent launcher key 无效").with_source(error))?;
    Ok(ResolvedAgentLauncher {
        provider,
        launcher_key,
        command_label,
        program,
        args,
    })
}

/// The Agent CLI must take the PTY down with it when it exits, so only the derived arguments strip PowerShell's NoExit switch; ordinary terminal profiles are kept verbatim.
/// PowerShell's official parser matches NoExit by case-insensitive shortest prefix `noe`, spanning 3 to 6 characters.
/// Reference: https://github.com/PowerShell/PowerShell/blob/master/src/Microsoft.PowerShell.ConsoleHost/host/msh/CommandLineParameterParser.cs
///
/// @author kongweiguang
#[cfg(windows)]
fn resolve_custom_launcher(
    selected_key: &str,
    definitions: &[CustomAgentDefinition],
    shell: &LocalSessionTarget,
) -> AppResult<(AgentProvider, String, String, String, Vec<String>)> {
    let id = selected_key
        .strip_prefix("custom:")
        .ok_or_else(|| AppError::invalid("Agent 选择项无效"))?;
    let definition = definitions
        .iter()
        .find(|definition| definition.id == id)
        .ok_or_else(|| AppError::invalid("所选自定义 Agent 定义不存在"))?;
    if definition.command.contains('\0') {
        return Err(AppError::invalid("自定义 Agent 命令包含无效字符"));
    }
    let program = shell
        .program
        .to_str()
        .ok_or_else(|| AppError::invalid("本地 profile shell 路径必须是有效文本"))?
        .to_owned();
    let basename = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&program)
        .to_ascii_lowercase();
    let mut args = shell
        .args
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| AppError::invalid("本地 profile shell 参数必须是有效文本"))
        })
        .collect::<AppResult<Vec<_>>>()?;
    match basename.as_str() {
        "powershell.exe" | "powershell" | "pwsh.exe" | "pwsh" => {
            if args.iter().any(|argument| {
                matches!(
                    argument.to_ascii_lowercase().as_str(),
                    "-command" | "-c" | "-file" | "-encodedcommand" | "-e"
                )
            }) {
                return Err(AppError::invalid(
                    "本地 PowerShell profile 已指定命令模式，无法安全追加 Agent 命令",
                ));
            }
            remove_powershell_noexit_switches(&mut args);
            push_flag_if_missing(&mut args, "-NoLogo");
            push_flag_if_missing(&mut args, "-NoProfile");
            args.push("-Command".to_owned());
            args.push(definition.command.clone());
        }
        "cmd.exe" | "cmd" => {
            if args
                .iter()
                .any(|argument| matches!(argument.to_ascii_lowercase().as_str(), "/c" | "/k"))
            {
                return Err(AppError::invalid(
                    "本地 cmd profile 已指定命令模式，无法安全追加 Agent 命令",
                ));
            }
            push_flag_if_missing(&mut args, "/d");
            push_flag_if_missing(&mut args, "/s");
            args.push("/c".to_owned());
            args.push(definition.command.clone());
        }
        _ => {
            return Err(AppError::unsupported(
                "当前本地 profile shell 不支持受管 Agent shell 命令",
            ));
        }
    }
    Ok((
        AgentProvider::Custom,
        selected_key.to_owned(),
        definition.name.clone(),
        program,
        args,
    ))
}

/// When the PowerShell CLI finishes, the existing PTY lifecycle should observe the exit, so only matchable NoExit switches in the copied profile arguments are stripped.
/// The PowerShell parser accepts `-`, `--`, and Windows `/` prefixes, is case-insensitive, and allows the bounded abbreviations `noe` through `noexit`.
///
/// @author kongweiguang
#[cfg(windows)]
fn remove_powershell_noexit_switches(args: &mut Vec<String>) {
    args.retain(|argument| !is_powershell_noexit_switch(argument));
}

/// Recognizes NoExit by PowerShell's shortest-prefix rule without falsely stripping other profile arguments.
///
/// @author kongweiguang
#[cfg(windows)]
fn is_powershell_noexit_switch(argument: &str) -> bool {
    let key = argument
        .strip_prefix("--")
        .or_else(|| argument.strip_prefix('-'))
        .or_else(|| argument.strip_prefix('/'));
    let Some(key) = key else {
        return false;
    };
    let key = key.to_ascii_lowercase();
    (3..=6).contains(&key.len()) && "noexit".starts_with(&key)
}

/// Preserves switches already configured in the profile and avoids adding duplicate shell initialization arguments.
#[cfg(windows)]
fn push_flag_if_missing(args: &mut Vec<String>, flag: &str) {
    if !args
        .iter()
        .any(|argument| argument.eq_ignore_ascii_case(flag))
    {
        args.push(flag.to_owned());
    }
}

/// Unix custom commands keep the legacy shell-free tokenization, never guessing pipes or variable expansion into executable behavior.
#[cfg(not(windows))]
fn resolve_custom_launcher(
    selected_key: &str,
    definitions: &[CustomAgentDefinition],
) -> AppResult<(AgentProvider, String, String, String, Vec<String>)> {
    let id = selected_key
        .strip_prefix("custom:")
        .ok_or_else(|| AppError::invalid("Agent 选择项无效"))?;
    let definition = definitions
        .iter()
        .find(|definition| definition.id == id)
        .ok_or_else(|| AppError::invalid("所选自定义 Agent 定义不存在"))?;
    if definition.command.contains('\0') {
        return Err(AppError::invalid("自定义 Agent 命令包含无效字符"));
    }
    let mut args = split_command_line(&definition.command)
        .map_err(|_| AppError::invalid("自定义 Agent 命令引号格式无效"))?;
    if args.is_empty() || args[0].trim().is_empty() {
        return Err(AppError::invalid("自定义 Agent 命令缺少可执行程序"));
    }
    let program = args.remove(0);
    Ok((
        AgentProvider::Custom,
        selected_key.to_owned(),
        definition.name.clone(),
        program,
        args,
    ))
}
