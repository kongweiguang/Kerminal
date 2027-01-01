//! Resolves the default local terminal program from the current operating-system environment.
//!
//! @author kongweiguang

#[cfg(windows)]
use std::env;
use std::ffi::OsString;

use kerminal_application::{AppResult, preferences::DefaultLocalShellProvider};
use kerminal_domain::sessions::LocalSessionTarget;
#[cfg(unix)]
use portable_pty::CommandBuilder;

#[cfg(not(windows))]
use kerminal_application::AppError;
#[cfg(unix)]
use std::path::Path;

/// Resolves only the platform default target; explicit profiles are always preferred by ProfileService.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemDefaultLocalShellProvider;

impl SystemDefaultLocalShellProvider {
    /// Creates the stateless platform adapter so the UI never guesses the current system's shell and arguments itself.
    pub const fn new() -> Self {
        Self
    }
}

impl DefaultLocalShellProvider for SystemDefaultLocalShellProvider {
    /// Builds the PTY target from the platform account default shell and keeps the exported SHELL consistent with the actual program.
    ///
    /// @author kongweiguang
    fn resolve_default(&self) -> AppResult<LocalSessionTarget> {
        #[cfg(windows)]
        let (program, args) = windows_shell();

        #[cfg(unix)]
        let (program, args) = unix_shell()?;

        #[cfg(not(any(windows, unix)))]
        return Err(AppError::unsupported("当前平台没有默认本地 shell 适配器"));

        #[cfg(windows)]
        let environment: std::collections::BTreeMap<OsString, OsString> = Default::default();

        #[cfg(unix)]
        let mut environment: std::collections::BTreeMap<OsString, OsString> = Default::default();

        // Only the Unix default-shell provider can prove the program itself is the account shell; Windows PowerShell
        // must not masquerade as a Unix $SHELL, and explicit profiles still keep their original environment at the caller.
        #[cfg(unix)]
        environment.insert(OsString::from("SHELL"), program.clone());

        #[cfg(any(windows, unix))]
        Ok(LocalSessionTarget {
            program,
            args,
            working_directory: None,
            environment,
        })
    }
}

/// Keeps the existing Windows PowerShell default entry so shell selection stays out of the UI and terminal services.
#[cfg(windows)]
fn windows_shell() -> (OsString, Vec<OsString>) {
    let system_root = env::var_os("SystemRoot").map(std::path::PathBuf::from);
    let system_powershell = system_root.map(|root| {
        root.join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe")
    });
    let program = system_powershell
        .filter(|path| path.is_file())
        .map(|path| path.into_os_string())
        .unwrap_or_else(|| OsString::from("powershell.exe"));
    (program, vec![OsString::from("-NoLogo")])
}

/// Reuses portable-pty's account-shell resolution; rejects relative paths and directories before querying the passwd shell.
///
/// @author kongweiguang
#[cfg(unix)]
fn unix_shell() -> AppResult<(OsString, Vec<OsString>)> {
    let mut builder = CommandBuilder::new_default_prog();
    let selected = builder.get_shell();
    if usable_unix_shell(&selected) {
        let arguments = default_unix_shell_arguments(&selected, cfg!(target_os = "macos"));
        return Ok((OsString::from(selected), arguments));
    }

    // get_shell() reads the builder's SHELL environment first; invalid values must be cleared before passwd can be queried deterministically.
    builder.env_remove("SHELL");
    let account_shell = builder.get_shell();
    if usable_unix_shell(&account_shell) {
        let arguments = default_unix_shell_arguments(&account_shell, cfg!(target_os = "macos"));
        return Ok((OsString::from(account_shell), arguments));
    }
    Err(AppError::unsupported("未找到可用的本地 shell"))
}

/// macOS GUI apps launched from Finder/Dock do not inherit the interactive login PATH;
/// zsh/fish, whose shell integration fully supports `-l`, get `-l` by default so Homebrew/Cargo PATH entries are ready,
/// while bash keeps empty arguments to avoid a conflict between `--rcfile` and `-l`.
///
/// @author kongweiguang
#[cfg(any(unix, test))]
fn default_unix_shell_arguments(shell: &str, is_macos: bool) -> Vec<OsString> {
    if !is_macos {
        return Vec::new();
    }
    let name = std::path::Path::new(shell)
        .file_name()
        .and_then(|segment| segment.to_str())
        .map(str::to_ascii_lowercase);
    match name.as_deref() {
        Some("zsh" | "fish") => vec![OsString::from("-l")],
        _ => Vec::new(),
    }
}

/// Accepts only absolute files chosen by portable-pty's account resolver, avoiding relative shells launched from the GUI working directory.
///
/// @author kongweiguang
#[cfg(unix)]
fn usable_unix_shell(shell: &str) -> bool {
    let path = Path::new(shell);
    path.is_absolute() && path.is_file()
}

#[cfg(test)]
#[path = "../../tests/unit/default_shell.rs"]
mod tests;
