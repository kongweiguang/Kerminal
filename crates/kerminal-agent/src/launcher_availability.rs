//! Read-only PATH probing for the Agent Launcher; never executes CLIs or reads user command arguments.
//!
//! @author kongweiguang

use std::{
    env,
    ffi::{OsStr, OsString},
    path::Path,
};

use kerminal_application::{AppError, AppResult};
use tokio_util::sync::CancellationToken;

use crate::launch::AgentLauncherInstallationProbe;

/// Look up builtin Agent CLIs using the current process environment, without caching PATH results.
#[derive(Clone, Copy, Debug, Default)]
pub struct PathAgentLauncherInstallationProbe;

impl AgentLauncherInstallationProbe for PathAgentLauncherInstallationProbe {
    /// The fixed command only performs file-existence checks; missing PATH or files return false, cancellation propagates as an operation error.
    fn is_installed(&self, command: &str, cancellation: &CancellationToken) -> AppResult<bool> {
        executable_on_path(
            command,
            env::var_os("PATH").as_deref(),
            env::var_os("PATHEXT").as_deref(),
            cancellation,
        )
    }
}

/// Consistent with main's detection contract: only look up files via PATH/PATHEXT, never run version probing or a shell.
fn executable_on_path(
    command: &str,
    path_value: Option<&OsStr>,
    path_ext: Option<&OsStr>,
    cancellation: &CancellationToken,
) -> AppResult<bool> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled(
            "Agent launcher installation probe was cancelled",
        ));
    }
    if command.trim().is_empty() {
        return Ok(false);
    }
    let command_path = Path::new(command);
    if command_path.components().count() > 1 {
        return Ok(command_path.is_file());
    }
    let Some(path_value) = path_value else {
        return Ok(false);
    };
    let candidates = executable_names(command, path_ext);
    for directory in env::split_paths(path_value) {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled(
                "Agent launcher installation probe was cancelled",
            ));
        }
        for candidate in &candidates {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled(
                    "Agent launcher installation probe was cancelled",
                ));
            }
            if directory.join(candidate).is_file() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Windows looks up command scripts and executables through PATHEXT; other platforms use the exact command name.
fn executable_names(command: &str, path_ext: Option<&OsStr>) -> Vec<OsString> {
    #[cfg(windows)]
    {
        if Path::new(command).extension().is_some() {
            return vec![OsString::from(command)];
        }
        let extensions = path_ext
            .and_then(OsStr::to_str)
            .unwrap_or(".COM;.EXE;.BAT;.CMD");
        extensions
            .split(';')
            .filter(|extension| !extension.trim().is_empty())
            .map(|extension| OsString::from(format!("{command}{extension}")))
            .collect()
    }
    #[cfg(not(windows))]
    {
        let _ = path_ext;
        vec![OsString::from(command)]
    }
}

#[cfg(test)]
#[path = "../tests/unit/agent_launcher_installation_probe.rs"]
mod tests;
