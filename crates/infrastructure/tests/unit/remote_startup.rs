//! Network-free pure-logic regression for SSH shell exec startup commands.
//!
//! @author kongweiguang

use kerminal_application::connections::RemoteShellKind;
use kerminal_domain::connections::RemoteShellDialect;

use super::{
    POSIX_CLEANUP_FUNCTION, posix_exec_wrapper_body, posix_quote, powershell_quote,
    remote_interactive_startup, zsh_startup_scripts,
};

/// Unknown/Other keep using the native shell request and never guess usable syntax from cwd.
///
/// @author kongweiguang
#[test]
fn unknown_shell_falls_back_only_without_cwd() {
    for kind in [RemoteShellKind::Unknown, RemoteShellKind::Other] {
        assert!(
            remote_interactive_startup(kind, RemoteShellDialect::Unknown, None)
                .expect("unknown shell without cwd is valid")
                .is_none()
        );
        assert!(
            remote_interactive_startup(kind, RemoteShellDialect::Unknown, Some("/srv/work"),)
                .is_err()
        );
    }
}

/// Bash startup never writes commands into the PTY, preserves the real login profile, and sets the target cwd before the hook.
///
/// @author kongweiguang
#[test]
fn bash_exec_startup_keeps_login_profiles_and_quotes_cwd() {
    let startup = remote_interactive_startup(
        RemoteShellKind::Bash,
        RemoteShellDialect::Unknown,
        Some("/srv/user's work"),
    )
    .expect("Bash startup is valid")
    .expect("Bash kind has a managed startup");
    assert!(startup.shell_integration_enabled);
    let command = startup.exec_command;
    assert!(command.starts_with("/bin/sh -c "));
    assert!(command.contains("mktemp -d"));
    assert!(posix_exec_wrapper_body("").contains("trap '__kerminal_cleanup' 0"));
    assert!(POSIX_CLEANUP_FUNCTION.contains("if ! rm -rf -- \"$__kerminal_dir\"; then"));
    assert!(POSIX_CLEANUP_FUNCTION.contains("__kerminal_status=125"));
    assert!(POSIX_CLEANUP_FUNCTION.contains("exit \"$__kerminal_status\""));
    assert!(command.contains("ENV=\"$__kerminal_dir/bash-env\" bash --posix --login -i"));
    assert!(command.contains("set +o posix"));
    assert!(command.contains("/etc/profile"));
    assert!(command.contains("$HOME/.bash_profile"));
    assert!(command.contains("/srv/user"));
    assert!(command.contains("s work"));
    assert_eq!(
        posix_quote("cd -- '/srv/final' || exit 125"),
        "'cd -- '\\''/srv/final'\\'' || exit 125'"
    );
    assert!(command.contains("exit 125"));
    assert!(command.contains("__kerminal_finish_prompt"));
    assert!(!command.contains("printf '%b'"));
}

/// The Zsh hook/cwd comes after the user login profile, preventing .zlogin from overriding the specified target directory.
///
/// @author kongweiguang
#[test]
fn zsh_exec_startup_chains_user_zlogin_before_hook_and_cwd() {
    let startup = remote_interactive_startup(
        RemoteShellKind::Zsh,
        RemoteShellDialect::Posix,
        Some("/srv/final"),
    )
    .expect("Zsh startup is valid")
    .expect("Zsh kind has a managed startup");
    let command = startup.exec_command;
    let (zshenv, zprofile, zshrc, zlogin) = zsh_startup_scripts(Some("/srv/final"));

    assert!(command.contains("ZDOTDIR=\"$__kerminal_dir\" zsh -l -i"));
    assert!(
        zshenv.find("ZDOTDIR=$__kerminal_user_zdotdir").unwrap()
            < zshenv.find("source \"$ZDOTDIR/.zshenv\"").unwrap()
    );
    assert!(
        zprofile
            .find("ZDOTDIR=${__kerminal_user_zdotdir:-$HOME}")
            .unwrap()
            < zprofile.find("source \"$ZDOTDIR/.zprofile\"").unwrap()
    );
    let user_rc = zshrc.find("source \"$ZDOTDIR/.zshrc\"").unwrap();
    let hook_directory = zshrc.rfind("ZDOTDIR=$__kerminal_hook_zdotdir").unwrap();
    assert!(user_rc < hook_directory);

    let user_login = zlogin.find("source \"$ZDOTDIR/.zlogin\"").unwrap();
    let user_directory_update = zlogin
        .find("__kerminal_user_zdotdir=${ZDOTDIR:-$HOME}")
        .unwrap();
    let user_directory_restore = zlogin.find("ZDOTDIR=$__kerminal_user_zdotdir").unwrap();
    let cwd = zlogin.find("cd -- ").unwrap();
    let hook = zlogin.find("__kerminal_shell_integration_active").unwrap();
    assert!(user_login < user_directory_update);
    assert!(user_directory_update < user_directory_restore);
    assert!(user_directory_restore < cwd);
    assert!(cwd < hook);
}

/// Fish's official init-command point is after user configuration; commands go through exec directly rather than PTY input.
///
/// @author kongweiguang
#[test]
fn fish_exec_startup_runs_init_after_configuration() {
    let startup = remote_interactive_startup(
        RemoteShellKind::Fish,
        RemoteShellDialect::Fish,
        Some("/srv/a'b"),
    )
    .expect("Fish startup is valid")
    .expect("Fish kind has a managed startup");
    let command = startup.exec_command;

    assert!(command.contains("fish --login --interactive --init-command"));
    assert!(command.contains("KERMINAL_HOOK_DIR"));
    assert!(command.contains("/srv/a"));
    assert!(command.contains("or exit 125"));
}

/// PowerShell starts the child with login arguments and preserves the user profile, without --NoProfile or PTY bootstrap.
///
/// @author kongweiguang
#[test]
fn powershell_exec_startup_preserves_login_profiles_and_cleanup() {
    let startup = remote_interactive_startup(
        RemoteShellKind::PowerShell,
        RemoteShellDialect::PowerShell,
        Some("C:\\work\\user's"),
    )
    .expect("PowerShell startup is valid")
    .expect("PowerShell kind has a managed startup");
    let command = startup.exec_command;

    assert!(command.contains("'-NoLogo', '-NoExit', '-Command'"));
    assert!(command.contains("@('-Login') + $__kerminal_args"));
    assert_eq!(powershell_quote("C:\\work\\user's"), "'C:\\work\\user''s'");
    assert!(command.contains("Set-Location -LiteralPath"));
    assert!(command.contains("-ErrorAction Stop"));
    assert!(command.contains("[IO.Directory]::CreateDirectory($__kerminal_candidate)"));
    assert!(command.contains("[System.StringComparison]::OrdinalIgnoreCase"));
    assert!(command.contains("[IO.Directory]::Delete($__kerminal_cleanup_path, $true)"));
    assert!(command.contains("Kerminal: private shell startup cleanup failed"));
    assert!(!command.contains("New-Item -ItemType Directory"));
    let cleanup = command
        .split("finally {")
        .nth(1)
        .expect("startup cleanup finally block is present")
        .split("};")
        .next()
        .expect("cleanup block closes before child status handling");
    assert!(!cleanup.contains("SilentlyContinue"));
    assert!(!command.contains("-NoProfile"));
}

/// When a probed shell conflicts with an existing trusted dialect, generation of syntactically mismatched startup scripts is refused.
///
/// @author kongweiguang
#[test]
fn mismatched_known_shell_and_dialect_is_unsupported() {
    assert!(
        remote_interactive_startup(RemoteShellKind::Bash, RemoteShellDialect::PowerShell, None,)
            .is_err()
    );
}

/// NUL can never be safely passed into a shell as remote filename data and must be rejected before the exec string is generated.
///
/// @author kongweiguang
#[test]
fn cwd_with_nul_is_rejected() {
    assert!(
        remote_interactive_startup(
            RemoteShellKind::Bash,
            RemoteShellDialect::Posix,
            Some("/tmp/bad\0path"),
        )
        .is_err()
    );
}
