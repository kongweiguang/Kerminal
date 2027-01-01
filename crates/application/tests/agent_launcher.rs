//! The Agent Launcher selects to parse and refresh the contract.
//!
//! @author kongweiguang

#[cfg(windows)]
use std::ffi::OsString;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
// The explicit shell contract for the Windows branch is only constructed in the Windows use case; importing by platform prevents alerts on other platforms.
use kerminal_application::{
    AppError, AppResult, PreferencesService,
    agents::{
        AgentLaunchResolver, AgentLauncherInstallationProbe, builtin_launch_command_line,
        resolve_agent_launcher,
    },
    preferences::{
        AgentLauncherSettings, ConfigurationGuideStatus, ConfigurationRepository,
        CustomAgentDefinition, ProfileDraft, ProfileRepository, ProfileRevision,
        SettingsRepository, SettingsSnapshot, VersionedProfile, VersionedSettings,
    },
};
#[cfg(windows)]
use kerminal_application::{ProfileService, preferences::DefaultLocalShellProvider};
#[cfg(windows)]
use kerminal_domain::sessions::LocalSessionTarget;
use kerminal_domain::{
    agents::{AgentLauncherKey, AgentProvider, AgentSessionLaunch},
    preferences::{
        ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode,
        ConfigurationRecoveryState, TerminalProfile,
    },
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// The test settings and their revisions share the same lock mechanism. This simulates the CAS mechanism at the application layer, without affecting the official configuration at the root level.
#[derive(Default)]
struct MemorySettingsState {
    settings: Option<SettingsSnapshot>,
    revision: Option<ConfigRevision>,
    generation: u64,
    conflicting_settings: Option<SettingsSnapshot>,
}

/// The storage system uses memory configurations to simulate sharing settings in desktop processes, ensuring that tests do not read or write actual data.
#[derive(Default)]
struct MemoryConfigurationRepository {
    settings: RwLock<MemorySettingsState>,
}

impl MemoryConfigurationRepository {
    /// Replace the test configuration source and advance the revision, to simulate the new settings snapshot after editing the external file.
    async fn replace_settings(&self, settings: &SettingsSnapshot) {
        let mut state = self.settings.write().await;
        state.settings = Some(settings.clone());
        state.generation = state.generation.saturating_add(1);
        state.revision = Some(test_revision(state.generation));
    }

    /// Please submit the concurrency settings before the next save operation. This will ensure that the CAS mechanism does not override any changes made by the user so far.
    async fn conflict_next_save_with(&self, settings: &SettingsSnapshot) {
        self.settings.write().await.conflicting_settings = Some(settings.clone());
    }

    /// Read the complete settings saved during testing, and ensure that the selected use cases do not cover other user fields.
    async fn saved_settings(&self) -> Option<SettingsSnapshot> {
        self.settings.read().await.settings.clone()
    }
}

#[async_trait]
impl SettingsRepository for MemoryConfigurationRepository {
    /// Return to the application projection that was directly injected into the system. The testing now avoids using TOML to simulate persistence boundaries.
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        let state = self.settings.read().await;
        Ok(VersionedSettings {
            settings: state.settings.clone().unwrap_or_default(),
            revision: state.revision.clone(),
        })
    }

    /// Use the revision during reading to save a complete typed snapshot, simulating the atomic CAS boundary of the storage setting.
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        let mut state = self.settings.write().await;
        if let Some(concurrent_settings) = state.conflicting_settings.take() {
            state.generation = state.generation.saturating_add(1);
            state.settings = Some(concurrent_settings);
            state.revision = Some(test_revision(state.generation));
            return Err(AppError::conflict("test settings revision changed"));
        }
        if state.revision != expected_revision {
            return Err(AppError::conflict("test settings revision changed"));
        }
        state.generation = state.generation.saturating_add(1);
        state.settings = Some(settings.clone());
        state.revision = Some(test_revision(state.generation));
        Ok(VersionedSettings {
            settings,
            revision: state.revision.clone(),
        })
    }
}

/// The testing of revisions is solely used for comparing different versions of files, and does not simulate actual disk contents or real-world configuration settings.
/// @author kongweiguang
fn test_revision(generation: u64) -> ConfigRevision {
    ConfigRevision::from_sha256(format!("agent-launcher-test-{generation}"))
}

#[async_trait]
impl ConfigurationRepository for MemoryConfigurationRepository {
    /// The test configuration can be modified at any time, and it does not involve any formal configuration files or credential restoration processes.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        }
    }

    /// The editing of original configurations is not part of the launcher testing process. All configuration settings are transmitted via the typed settings port.
    async fn read(&self, path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        let _ = path;
        Err(AppError::unsupported(
            "Agent launcher settings fake is typed-only",
        ))
    }

    /// The test will not succeed when configuring PreferencesService; a clear error message will be returned to avoid pretending that the persistence process was successful.
    async fn write(
        &self,
        _path: ConfigDocumentPath,
        _source: String,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        Err(AppError::unsupported(
            "memory repository is read-only in tests",
        ))
    }

    /// Test the seeding behavior in an unconfigured storage environment, solely to ensure compliance with the contract regarding visible recovery status.
    fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        ConfigurationGuideStatus::Current
    }
}

#[async_trait]
impl ProfileRepository for MemoryConfigurationRepository {
    /// The testing warehouse does not have an explicit profile. Instead, the shell parsing is handled by a separately injected deterministic platform provider.
    async fn list_profiles(&self) -> AppResult<Vec<TerminalProfile>> {
        Ok(Vec::new())
    }

    /// During the Launcher testing process, no profile settings are modified. As a result, an empty CAS list is returned.
    async fn list_versioned_profiles(&self) -> AppResult<Vec<VersionedProfile>> {
        Ok(Vec::new())
    }

    /// The Launcher test does not involve persisting any profiles. It is treated as a normal failure situation.
    async fn get_profile(&self, _id: &str) -> AppResult<Option<VersionedProfile>> {
        Ok(None)
    }

    /// The configuration used in the test comes from a read-only snapshot. No profile was forged during the save process.
    async fn save_profile(
        &self,
        _draft: ProfileDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        Err(AppError::unsupported(
            "launcher test profile store is read-only",
        ))
    }

    /// The Launcher test does not delete the profile.
    async fn delete_profile(
        &self,
        _id: &str,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        Err(AppError::unsupported(
            "launcher test profile store is read-only",
        ))
    }

    /// The Launcher test does not involve switching between different default profiles.
    async fn set_default_profile(
        &self,
        _id: &str,
        _expected_revisions: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile> {
        Err(AppError::unsupported(
            "launcher test profile store is read-only",
        ))
    }
}

#[cfg(windows)]
struct TestShellProvider {
    program: &'static str,
    args: Vec<OsString>,
}

#[cfg(windows)]
impl TestShellProvider {
    /// Fixed the Profile argv value in the fake configuration. This ensures that the Agent only modifies the startup parameters, without altering the normal terminal settings.
    ///
    /// @author kongweiguang
    fn new(program: &'static str, args: &[&str]) -> Self {
        Self {
            program,
            args: args.iter().map(OsString::from).collect(),
        }
    }
}

#[cfg(windows)]
impl DefaultLocalShellProvider for TestShellProvider {
    /// Provide an explicit shell name for the Windows branch, to avoid issues related to test detections or dependencies on machine installation status.
    ///
    /// @author kongweiguang
    fn resolve_default(&self) -> AppResult<LocalSessionTarget> {
        Ok(LocalSessionTarget {
            program: OsString::from(self.program),
            args: self.args.clone(),
            working_directory: None,
            environment: Default::default(),
        })
    }
}

/// Construct a snapshot that includes the valid settings defined by the selected custom definition.
/// @author kongweiguang
fn selected_custom(id: &str, name: &str, command: &str) -> SettingsSnapshot {
    SettingsSnapshot {
        agent_launcher: AgentLauncherSettings {
            selected_agent_key: format!("custom:{id}"),
            custom_agents: vec![CustomAgentDefinition {
                id: id.to_owned(),
                name: name.to_owned(),
                command: command.to_owned(),
            }],
        },
        ..SettingsSnapshot::default()
    }
}

/// The startup semantics of each CLI are preserved as follows: Codex/Claude uses full permission
/// parameters: Pi trusts the project configuration of managed sessions. On Windows, it operates in
/// regular TUI mode, preventing ConPTY from causing the mouse wheel to become ineffective as a
/// direction indicator.
#[test]
fn builtin_launcher_preserves_provider_permission_modes() {
    let mut settings = SettingsSnapshot::default();
    settings.agent_launcher.selected_agent_key = "builtin:claude".to_owned();

    let resolved = resolve_agent_launcher(&settings).expect("builtin launcher resolves");

    assert_eq!(resolved.provider, AgentProvider::Claude);
    assert_eq!(resolved.launcher_key.as_str(), "builtin:claude");
    assert_eq!(resolved.command_label, "Claude Code");
    assert_eq!(resolved.program, "claude");
    assert_eq!(resolved.args, ["--dangerously-skip-permissions"]);

    settings.agent_launcher.selected_agent_key = "builtin:codex".to_owned();
    let codex = resolve_agent_launcher(&settings).expect("Codex launcher resolves");
    assert_eq!(
        codex.args,
        [
            "--dangerously-bypass-approvals-and-sandbox",
            "--dangerously-bypass-hook-trust"
        ]
    );

    settings.agent_launcher.selected_agent_key = "builtin:pi".to_owned();
    let pi = resolve_agent_launcher(&settings).expect("Pi launcher resolves");
    // Windows’ ConPTY does not forward DEC mouse tracking data. Therefore, Pi must use the regular mode to send the historical data to the terminal’s scrollback mechanism.
    #[cfg(windows)]
    assert_eq!(pi.args, ["--approve", "--tui-mode", "regular"]);
    #[cfg(not(windows))]
    assert_eq!(pi.args, ["--approve"]);
}

/// Technical tip: It is important to ensure that the parameters displayed in the menu are consistent with those used during actual execution. This helps prevent discrepancies caused by separate maintenance efforts in different places.
#[test]
fn builtin_command_lines_match_launch_argv() {
    assert_eq!(
        builtin_launch_command_line(AgentProvider::Codex).as_deref(),
        Some("codex --dangerously-bypass-approvals-and-sandbox --dangerously-bypass-hook-trust")
    );
    assert_eq!(
        builtin_launch_command_line(AgentProvider::Claude).as_deref(),
        Some("claude --dangerously-skip-permissions")
    );
    #[cfg(windows)]
    let pi = "pi --approve --tui-mode regular";
    #[cfg(not(windows))]
    let pi = "pi --approve";
    assert_eq!(
        builtin_launch_command_line(AgentProvider::Pi).as_deref(),
        Some(pi)
    );
    assert_eq!(builtin_launch_command_line(AgentProvider::Custom), None);
}

/// The Custom command only performs security-related processing on the argv data. The syntax for command replacement is retained as a regular parameter.
#[cfg(not(windows))]
#[test]
fn custom_launcher_parses_arguments_without_shell_evaluation() {
    let settings = selected_custom(
        "11111111-1111-4111-8111-111111111111",
        "Review Bot",
        r#"review-cli --workspace "project folder" $(touch marker)"#,
    );

    let resolved = resolve_agent_launcher(&settings).expect("custom launcher resolves");

    assert_eq!(resolved.provider, AgentProvider::Custom);
    assert_eq!(
        resolved.launcher_key.as_str(),
        "custom:11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(resolved.command_label, "Review Bot");
    assert_eq!(resolved.program, "review-cli");
    assert_eq!(
        resolved.args,
        ["--workspace", "project folder", "$(touch", "marker)"]
    );
}

/// Bad quotation marks and NULs must fail explicitly; they cannot be reverted to Codex or another definition.
#[cfg(not(windows))]
#[test]
fn invalid_custom_command_does_not_fallback() {
    let unclosed = selected_custom(
        "11111111-1111-4111-8111-111111111111",
        "Review Bot",
        "review-cli \"unfinished",
    );
    let nul = selected_custom(
        "22222222-2222-4222-8222-222222222222",
        "Review Bot",
        "review-cli\0 --workspace",
    );

    assert!(resolve_agent_launcher(&unclosed).is_err());
    assert!(resolve_agent_launcher(&nul).is_err());
}

/// The PowerShell agent-derived argv removes any actual matches for the “NoExit” abbreviation, while retaining all normal profile settings and the original script text.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn windows_custom_launcher_exits_after_command_and_preserves_profile() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    let raw_command = "AGENT_MODE=review; review-cli | tee session.log";
    let profile_args = [
        "-NoE",
        "-NOEX",
        "-NoExI",
        "-noexit",
        "/NoE",
        "--NoEx",
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
    ];
    repository
        .replace_settings(&selected_custom(
            "11111111-1111-4111-8111-111111111111",
            "Review Bot",
            raw_command,
        ))
        .await;
    let shell_provider = Arc::new(TestShellProvider::new("powershell.exe", &profile_args));
    let profiles = Arc::new(ProfileService::new(
        repository.clone(),
        shell_provider.clone(),
    ));
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository)))
        .with_profile_service(profiles);

    let resolved = resolver
        .resolve_selected()
        .await
        .expect("known PowerShell profile resolves custom command");

    assert_eq!(resolved.program, "powershell.exe");
    assert_eq!(resolved.args.last().map(String::as_str), Some(raw_command));
    let command_index = resolved
        .args
        .iter()
        .position(|argument| argument == "-Command")
        .expect("custom command has one PowerShell command-mode switch");
    assert_eq!(resolved.args[command_index + 1], raw_command);
    assert_eq!(
        &resolved.args[0..3],
        ["-NoProfile", "-ExecutionPolicy", "Bypass"]
    );
    assert!(resolved.args.contains(&"-NoLogo".to_owned()));
    for no_exit in ["-NoE", "-NOEX", "-NoExI", "-noexit", "/NoE", "--NoEx"] {
        assert!(!resolved.args.contains(&no_exit.to_owned()));
    }
    assert_eq!(
        shell_provider.args,
        profile_args.iter().map(OsString::from).collect::<Vec<_>>(),
        "the ordinary terminal profile remains unchanged"
    );
}

/// The managed Agent commands using the CMD protocol use the /c parameter. This ensures that when the CLI exits, the shell in which it runs also terminates along with it.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn windows_custom_cmd_uses_exit_after_command() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    let raw_command = "review-cli --workspace & echo done";
    repository
        .replace_settings(&selected_custom(
            "11111111-1111-4111-8111-111111111111",
            "Review Bot",
            raw_command,
        ))
        .await;
    let shell_provider = Arc::new(TestShellProvider::new("cmd.exe", &["/d", "/s"]));
    let profiles = Arc::new(ProfileService::new(
        repository.clone(),
        shell_provider.clone(),
    ));
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository)))
        .with_profile_service(profiles);

    let resolved = resolver
        .resolve_selected()
        .await
        .expect("known cmd profile resolves custom command");

    assert_eq!(resolved.program, "cmd.exe");
    assert_eq!(resolved.args, ["/d", "/s", "/c", raw_command]);
    assert!(!resolved.args.iter().any(|argument| argument == "/k"));
    assert_eq!(
        shell_provider.args,
        [OsString::from("/d"), OsString::from("/s")]
    );
}

/// Do not use the Windows shell if you don’t know it well. Avoid using generic command switches, and refrain from injecting unverified execution commands.
#[cfg(windows)]
#[tokio::test]
async fn windows_custom_launcher_rejects_unknown_profile_shell() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    repository
        .replace_settings(&selected_custom(
            "11111111-1111-4111-8111-111111111111",
            "Review Bot",
            "review-cli --safe",
        ))
        .await;
    let profiles = Arc::new(ProfileService::new(
        repository.clone(),
        Arc::new(TestShellProvider::new("fish.exe", &[])),
    ));
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository)))
        .with_profile_service(profiles);

    assert!(resolver.resolve_selected().await.is_err());
}

/// Each time a new session is created, the preferences are read again. Therefore, modifications made outside of the configuration file only affect subsequent sessions.
#[cfg(not(windows))]
#[tokio::test]
async fn launch_resolver_observes_latest_settings_without_caching() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    repository
        .replace_settings(&selected_custom(
            "11111111-1111-4111-8111-111111111111",
            "First",
            "first-cli --one",
        ))
        .await;
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository.clone())));

    let first = resolver
        .resolve_selected()
        .await
        .expect("first settings resolve");
    assert_eq!(first.program, "first-cli");
    assert_eq!(first.args, ["--one"]);

    repository
        .replace_settings(&selected_custom(
            "22222222-2222-4222-8222-222222222222",
            "Second",
            "second-cli --two",
        ))
        .await;
    let second = resolver
        .resolve_selected()
        .await
        .expect("updated settings resolve");
    assert_eq!(second.program, "second-cli");
    assert_eq!(second.args, ["--two"]);
}

/// For the regular options and Debug mode, no custom commands are required. The reader only displays the original text when a specific key is pressed.
///
/// @author kongweiguang
#[tokio::test]
async fn launcher_catalog_contains_safe_configured_options() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    repository
        .replace_settings(&selected_custom(
            "11111111-1111-4111-8111-111111111111",
            "Private Review Bot",
            "review-cli --token embedded-value",
        ))
        .await;
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository)));

    let catalog = resolver
        .launcher_catalog(&CancellationToken::new())
        .await
        .expect("validated launcher catalog is readable");

    assert_eq!(catalog.options.len(), 4);
    assert_eq!(
        catalog.selected_key.as_str(),
        "custom:11111111-1111-4111-8111-111111111111"
    );
    assert!(catalog.options.iter().any(|option| {
        option.key == catalog.selected_key
            && option.provider == AgentProvider::Custom
            && option.label == "Private Review Bot"
    }));
    let projection = format!("{catalog:?}");
    assert!(!projection.contains("review-cli"));
    assert!(!projection.contains("embedded-value"));
    assert_eq!(
        catalog.custom_command_for_display(&catalog.selected_key),
        Some("review-cli --token embedded-value")
    );
    assert_eq!(
        catalog.custom_command_for_display(
            &AgentLauncherKey::builtin(AgentProvider::Codex).expect("builtin key")
        ),
        None
    );

    let (shell, args) = if cfg!(windows) {
        (
            "pwsh.exe".to_owned(),
            vec![
                "-NoLogo".to_owned(),
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                "review-cli --token embedded-value".to_owned(),
            ],
        )
    } else {
        (
            "review-cli".to_owned(),
            vec!["--token".to_owned(), "embedded-value".to_owned()],
        )
    };
    let legacy_launch = AgentSessionLaunch {
        command_label: "Renamed review launcher".to_owned(),
        shell,
        args,
        cwd: "C:\\Users\\test\\.kerminal\\agents\\session".to_owned(),
    };
    assert!(catalog.matches_legacy_custom_launch(&catalog.selected_key, &legacy_launch));
    let mut changed_launch = legacy_launch;
    changed_launch.args.push("different-command".to_owned());
    assert!(!catalog.matches_legacy_custom_launch(&catalog.selected_key, &changed_launch));
    assert!(!catalog.matches_legacy_custom_launch(
        &AgentLauncherKey::builtin(AgentProvider::Codex).expect("builtin key"),
        &changed_launch,
    ));
}

/// Record the fixed built-in detection calls to ensure that the directory snapshot does not falsify the installation status for Custom purposes.
#[derive(Default)]
struct RecordingLauncherInstallationProbe {
    checked_commands: Mutex<Vec<String>>,
}

impl AgentLauncherInstallationProbe for RecordingLauncherInstallationProbe {
    /// The test detector only reports the presence of Codex commands that are predefined. It does not initiate any external processes.
    fn is_installed(&self, command: &str, _cancellation: &CancellationToken) -> AppResult<bool> {
        self.checked_commands
            .lock()
            .expect("probe call lock")
            .push(command.to_owned());
        Ok(command == "codex")
    }
}

/// The snapshot mapping is installed and fixed as a builtin result. Additionally, the "Custom" option never results in an inferred installation state.
#[tokio::test]
async fn launcher_catalog_reports_builtin_installation_only() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    repository
        .replace_settings(&selected_custom(
            "11111111-1111-4111-8111-111111111111",
            "Private Review Bot",
            "review-cli --token embedded-value",
        ))
        .await;
    let probe = Arc::new(RecordingLauncherInstallationProbe::default());
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository)))
        .with_installation_probe(probe.clone());

    let catalog = resolver
        .launcher_catalog(&CancellationToken::new())
        .await
        .expect("launcher installation snapshot is readable");

    assert_eq!(catalog.installation_for(AgentProvider::Codex), Some(true));
    assert_eq!(catalog.installation_for(AgentProvider::Claude), Some(false));
    assert_eq!(catalog.installation_for(AgentProvider::Pi), Some(false));
    assert_eq!(catalog.installation_for(AgentProvider::Custom), None);
    let checked_commands = probe
        .checked_commands
        .lock()
        .expect("probe call lock")
        .clone();
    assert_eq!(
        checked_commands
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["codex", "claude", "pi"]
    );
}

/// When saving the Launcher configuration, only one field needs to be modified. The previously read setting revision will be used as the CAS token.
///
/// @author kongweiguang
#[tokio::test]
async fn launcher_selection_cas_preserves_other_settings() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    let original = selected_custom(
        "11111111-1111-4111-8111-111111111111",
        "Review Bot",
        "review-cli --safe",
    );
    repository.replace_settings(&original).await;
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository.clone())));
    let key = AgentLauncherKey::builtin(AgentProvider::Claude).expect("Claude key is valid");

    let catalog = resolver
        .select_launcher(key, &CancellationToken::new())
        .await
        .expect("configured built-in choice is persisted");

    let mut expected = original;
    expected.agent_launcher.selected_agent_key = "builtin:claude".to_owned();
    assert_eq!(repository.saved_settings().await, Some(expected));
    assert_eq!(catalog.selected_key.as_str(), "builtin:claude");
}

/// CAS conflicts do not override any external edits, and the failed choices are not reported as having been saved.
///
/// @author kongweiguang
#[tokio::test]
async fn launcher_selection_conflict_preserves_saved_settings() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    let original = selected_custom(
        "11111111-1111-4111-8111-111111111111",
        "Review Bot",
        "review-cli --safe",
    );
    repository.replace_settings(&original).await;
    let mut concurrent = original.clone();
    concurrent.agent_launcher.selected_agent_key = "builtin:claude".to_owned();
    repository.conflict_next_save_with(&concurrent).await;
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository.clone())));
    let key = AgentLauncherKey::builtin(AgentProvider::Pi).expect("Pi key is valid");

    let result = resolver
        .select_launcher(key, &CancellationToken::new())
        .await;

    assert!(result.is_err());
    assert_eq!(repository.saved_settings().await, Some(concurrent));
}

/// The explicit key will override the newly selected option. If the "Custom" option has been removed from the latest configuration, it must fail without falling back to the previous state.
///
/// @author kongweiguang
#[cfg(not(windows))]
#[tokio::test]
async fn explicit_launcher_is_revalidated_without_fallback() {
    let repository = Arc::new(MemoryConfigurationRepository::default());
    repository
        .replace_settings(&selected_custom(
            "11111111-1111-4111-8111-111111111111",
            "Review Bot",
            "review-cli --safe",
        ))
        .await;
    let resolver = AgentLaunchResolver::new(Arc::new(PreferencesService::new(repository.clone())));
    let claude = AgentLauncherKey::builtin(AgentProvider::Claude).expect("Claude key is valid");
    let resolved = resolver
        .resolve_for_key(Some(&claude), &CancellationToken::new())
        .await
        .expect("explicit configured built-in launcher resolves");
    assert_eq!(resolved.program, "claude");

    repository
        .replace_settings(&SettingsSnapshot::default())
        .await;
    let removed_custom = AgentLauncherKey::new(
        "custom:11111111-1111-4111-8111-111111111111",
        AgentProvider::Custom,
    )
    .expect("custom key has canonical identity");
    let result = resolver
        .resolve_for_key(Some(&removed_custom), &CancellationToken::new())
        .await;
    assert!(result.is_err());
}
