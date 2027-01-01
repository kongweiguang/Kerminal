//! Agent provider resume launch mapping tests.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use kerminal_domain::{agents::AgentProvider, sessions::LocalSessionTarget};

use kerminal_application::PublicErrorCode;

use super::{
    PI_AGENT_RESUME_COMMAND, builtin_resume_argv, initial_provider_session,
    require_saved_resume_command, shell_command_target, validated_resume_command,
};

/// Pin recovery metadata compatible with fresh provider capabilities; Custom never guesses resumability from configuration.
#[test]
fn initial_provider_metadata_uses_frozen_resume_defaults() {
    let codex = initial_provider_session(AgentProvider::Codex);
    assert!(codex.resume_supported);
    assert_eq!(codex.resume_command.as_deref(), Some("codex resume --last"));

    let claude = initial_provider_session(AgentProvider::Claude);
    assert!(claude.resume_supported);
    assert_eq!(claude.resume_command.as_deref(), Some("claude --continue"));

    let pi = initial_provider_session(AgentProvider::Pi);
    assert!(pi.resume_supported);
    assert_eq!(pi.resume_command.as_deref(), Some(PI_AGENT_RESUME_COMMAND));

    let custom = initial_provider_session(AgentProvider::Custom);
    assert!(!custom.resume_supported);
    assert_eq!(custom.resume_command, None);
}

/// The provider-saved ID as a single argv takes precedence over the default last/continue resume modes.
#[test]
fn provider_identity_maps_to_one_argument() {
    assert_eq!(
        builtin_resume_argv(AgentProvider::Codex, Some("thread-42"))
            .expect("Codex has a frozen id mapping"),
        (
            "codex".to_owned(),
            vec!["resume".to_owned(), "thread-42".to_owned()]
        )
    );
    assert_eq!(
        builtin_resume_argv(AgentProvider::Claude, Some("session-42"))
            .expect("Claude has a frozen id mapping"),
        (
            "claude".to_owned(),
            vec!["--resume".to_owned(), "session-42".to_owned()]
        )
    );
}

/// Refuse explicitly while no frozen Pi ID semantics exist, instead of splicing the ID into unsupported commands.
#[test]
fn pi_identity_is_not_guessed() {
    assert!(builtin_resume_argv(AgentProvider::Pi, Some("session-42")).is_err());
}

/// Legacy shell commands stay a single raw argument so re-tokenization cannot change quoting, variables, or Chinese text.
#[test]
fn saved_shell_command_is_passed_as_one_argument() {
    let target = local_target("bash", &["--norc"]);
    let command = "claude --continue; printf '%s' '你好 $HOME'";
    let (program, args) = shell_command_target(&target, command)
        .expect("known Bash profile can carry a raw saved command");

    assert_eq!(program, "bash");
    assert_eq!(
        args,
        vec!["--norc".to_owned(), "-lc".to_owned(), command.to_owned()]
    );
}

/// Windows resume shell commands follow the managed Agent exit convention, cleaning NoExit only from the argument copy.
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn saved_powershell_resume_removes_noexit_without_mutating_profile() {
    let target = local_target(
        "pwsh.exe",
        &[
            "-NoE",
            "--noex",
            "/NOEXI",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
        ],
    );
    let command = "claude --continue; printf '%s' '你好 $HOME'";

    let (program, args) = shell_command_target(&target, command)
        .expect("known PowerShell profile can carry a raw saved command");

    assert_eq!(program, "pwsh.exe");
    assert_eq!(
        args,
        [
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-NoLogo",
            "-Command",
            command,
        ]
    );
    assert_eq!(
        target.args,
        [
            OsString::from("-NoE"),
            OsString::from("--noex"),
            OsString::from("/NOEXI"),
            OsString::from("-NoProfile"),
            OsString::from("-ExecutionPolicy"),
            OsString::from("Bypass"),
        ],
        "the saved ordinary shell profile remains unchanged"
    );
}

/// Profiles already in command mode or unknown shells must fail; never nest or guess interpreter semantics.
#[test]
fn saved_shell_command_rejects_ambiguous_profiles() {
    let command_mode = local_target("bash", &["-c", "echo existing"]);
    assert!(shell_command_target(&command_mode, "echo resume").is_err());

    let unknown = local_target("custom-shell", &[]);
    assert!(shell_command_target(&unknown, "echo resume").is_err());
}

/// Runtime must not fill a missing builtin command from provider default policy; Custom still fails explicitly with Unsupported.
///
/// @author kongweiguang
#[test]
fn resume_requires_persisted_command_for_supported_providers() {
    let mut codex = initial_provider_session(AgentProvider::Codex);
    codex.resume_command = None;
    let corrupt = require_saved_resume_command(&codex)
        .expect_err("supported builtin metadata must persist its command");
    assert_eq!(corrupt.public_code(), PublicErrorCode::ConfigurationCorrupt);

    let custom = initial_provider_session(AgentProvider::Custom);
    let unsupported = require_saved_resume_command(&custom)
        .expect_err("Custom without a saved command is not resumable");
    assert_eq!(unsupported.public_code(), PublicErrorCode::Unsupported);
}

/// Pi default resume commands saved before the upgrade still follow the builtin mapping; otherwise old sessions with a provider ID would be mistaken for custom commands.
#[test]
fn legacy_pi_resume_default_stays_frozen() {
    let mut pi = initial_provider_session(AgentProvider::Pi);
    pi.resume_command = Some("pi --approve --continue".to_owned());

    assert_eq!(
        validated_resume_command(&pi).expect("legacy default still validates"),
        "pi --approve --continue"
    );

    // The frozen mapping explicitly rejects Pi provider session IDs whose semantics are not yet defined, which serves as evidence of "still recognized as a builtin default".
    pi.provider_session_id = Some("pi-session-42".to_owned());
    assert!(validated_resume_command(&pi).is_err());
}

/// Build a profile containing only test inputs, without reading the user shell or machine configuration.
fn local_target(program: &str, args: &[&str]) -> LocalSessionTarget {
    LocalSessionTarget {
        program: OsString::from(program),
        args: args.iter().map(OsString::from).collect(),
        working_directory: Some(PathBuf::from("C:/agent-workspace")),
        environment: BTreeMap::new(),
    }
}
