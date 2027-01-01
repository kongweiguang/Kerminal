//! It involves the use of OSC 133 to establish a local shell connection via SSH. No modifications are made to the user’s persistent configuration settings.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use kerminal_domain::{connections::RemoteShellDialect, sessions::LocalSessionTarget};
use uuid::Uuid;

mod remote_startup;
pub(crate) use remote_startup::remote_interactive_startup;

const BASH_HOOK: &str = include_str!("shell_integration/scripts/bash.sh");
const ZSH_ENV: &str = include_str!("shell_integration/scripts/zshenv.sh");
const ZSH_PROFILE: &str = include_str!("shell_integration/scripts/zprofile.sh");
const ZSH_RC: &str = include_str!("shell_integration/scripts/zshrc.sh");
const ZSH_HOOK: &str = include_str!("shell_integration/scripts/zsh_hook.sh");
const FISH_HOOK: &str = include_str!("shell_integration/scripts/fish.fish");
const POWERSHELL_HOOK: &str = include_str!("shell_integration/scripts/powershell.ps1");

/// The complete startup parameters and temporary script files used by the local PTY.
///
/// `args` contains the original parameters passed by the caller; all that is needed to start the
/// adapter is to combine these parameters with the original program. The “guard” must be placed
/// within the sub-process tree, so as to ensure that the directory isn’t deleted before the shell
/// has a chance to read the rc/bootstrap file.
pub struct LocalShellStartupPlan {
    pub args: Vec<OsString>,
    pub env: BTreeMap<OsString, OsString>,
    pub dialect: RemoteShellDialect,
    pub lifetime_guard: Option<Box<dyn Send + Sync + 'static>>,
    pub bootstrap_status: ShellIntegrationBootstrapStatus,
    pub unavailable_reason: Option<ShellIntegrationUnavailableReason>,
    /// It is a private protocol identifier that belongs only to this instance. This identifier is not propagated to the nested Shell through environment variables.
    pub editing_nonce: Option<String>,
}

/// Indicates whether a shell hook file that can be read by child processes is prepared; it does not mean that the prompt indicator has been reached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellIntegrationBootstrapStatus {
    Prepared,
    Unsupported,
}

/// Static reasons for the absence of a shell hook, used to display session status. Does not include path or free-form error texts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellIntegrationUnavailableReason {
    UnsupportedShell,
    IncompatibleStartupArguments,
    MissingUserConfigDirectory,
    TemporaryFilesUnavailable,
}

/// Installs OSC hooks only for interactive shells clearly identified and safe to take over startup: Bash, Zsh, Fish and PowerShell.<CR>
///
/// When users use explicit commands or override the hook entries, the original argv/env remains
/// intact, and the result is “Unknown”. The PowerShell `-NoProfile` function only disables
/// user-defined profiles; it does not prevent the application from loading its temporary hooks. In
/// this way, ordinary terminals can still be used, but workflows will not report any undetected
/// shell states as successful.
///
/// @author kongweiguang
pub fn prepare_local_shell(target: &LocalSessionTarget) -> AppResult<LocalShellStartupPlan> {
    let Some(kind) = LocalShellKind::from_program(&target.program) else {
        return Ok(LocalShellStartupPlan::passthrough(
            target,
            ShellIntegrationUnavailableReason::UnsupportedShell,
        ));
    };
    if !kind.accepts_arguments(&target.args) {
        return Ok(LocalShellStartupPlan::passthrough(
            target,
            ShellIntegrationUnavailableReason::IncompatibleStartupArguments,
        ));
    }

    let original_zdotdir = if matches!(kind, LocalShellKind::Zsh) {
        match original_zdotdir(target) {
            Ok(path) => Some(path),
            Err(_) => {
                return Ok(LocalShellStartupPlan::passthrough(
                    target,
                    ShellIntegrationUnavailableReason::MissingUserConfigDirectory,
                ));
            }
        }
    } else {
        None
    };
    let temporary = match TemporaryShellFiles::create() {
        Ok(temporary) => temporary,
        Err(error) => {
            tracing::warn!(error_code = ?error.public_code(), "shell hook 临时目录不可用，保留原 shell 启动参数");
            return Ok(LocalShellStartupPlan::passthrough(
                target,
                ShellIntegrationUnavailableReason::TemporaryFilesUnavailable,
            ));
        }
    };
    let mut env_overrides = BTreeMap::new();
    let mut args = target.args.clone();
    let dialect = kind.dialect();
    let editing_nonce = uuid::Uuid::new_v4().simple().to_string();

    let write_result = (|| -> AppResult<()> {
        match kind {
            LocalShellKind::Bash => {
                let rc_path = temporary.directory.join("bashrc");
                let user_rc = "if [ -n \"${HOME-}\" ] && [ -r \"$HOME/.bashrc\" ]; then\n  . \"$HOME/.bashrc\"\nfi\n";
                temporary.write_script(
                    &rc_path,
                    &format!("{user_rc}{BASH_HOOK}")
                        .replace("__KERMINAL_EDIT_NONCE__", &editing_nonce),
                )?;
                args.splice(0..0, [OsString::from("--rcfile"), rc_path.into_os_string()]);
            }
            LocalShellKind::Zsh => {
                let user_zdotdir = original_zdotdir.as_deref().unwrap_or_default();
                temporary.write_script(
                    &temporary.directory.join(".zshenv"),
                    &format!(
                        "{}{}",
                        zsh_wrapper_prelude(user_zdotdir, &temporary.directory, true),
                        ZSH_ENV
                    ),
                )?;
                temporary.write_script(
                    &temporary.directory.join(".zprofile"),
                    &format!(
                        "{}{}",
                        zsh_wrapper_prelude(user_zdotdir, &temporary.directory, false),
                        ZSH_PROFILE
                    ),
                )?;
                temporary.write_script(
                    &temporary.directory.join(".zshrc"),
                    &format!(
                        "{}{}{}",
                        zsh_wrapper_prelude(user_zdotdir, &temporary.directory, false),
                        ZSH_RC,
                        ZSH_HOOK.replace("__KERMINAL_EDIT_NONCE__", &editing_nonce)
                    ),
                )?;
                env_overrides.insert(
                    OsString::from("ZDOTDIR"),
                    temporary.directory.as_os_str().to_owned(),
                );
            }
            LocalShellKind::Fish => {
                let hook_path = temporary.directory.join("fish.fish");
                temporary.write_script(
                    &hook_path,
                    &FISH_HOOK.replace("__KERMINAL_EDIT_NONCE__", &editing_nonce),
                )?;
                args.extend([
                    OsString::from("--init-command"),
                    OsString::from(format!("source {}", fish_quote(&hook_path)?)),
                ]);
            }
            LocalShellKind::PowerShell => {
                let hook_path = temporary.directory.join("powershell.ps1");
                temporary.write_script(
                    &hook_path,
                    &POWERSHELL_HOOK.replace("__KERMINAL_EDIT_NONCE__", &editing_nonce),
                )?;
                args.extend([
                    OsString::from("-NoExit"),
                    OsString::from("-Command"),
                    OsString::from(format!(". {}", powershell_quote(&hook_path)?)),
                ]);
            }
        }
        Ok(())
    })();
    if let Err(error) = write_result {
        tracing::warn!(error_code = ?error.public_code(), "shell hook 文件不可用，保留原 shell 启动参数");
        return Ok(LocalShellStartupPlan::passthrough(
            target,
            ShellIntegrationUnavailableReason::TemporaryFilesUnavailable,
        ));
    }

    Ok(LocalShellStartupPlan {
        args,
        env: env_overrides,
        dialect,
        lifetime_guard: Some(Box::new(temporary)),
        bootstrap_status: ShellIntegrationBootstrapStatus::Prepared,
        unavailable_reason: None,
        editing_nonce: Some(editing_nonce),
    })
}

/// Only returns the shell type when the actual basename of the target program matches exactly with the implemented startup scheme.
fn local_shell_kind(program: &OsStr) -> Option<LocalShellKind> {
    let name = Path::new(program)
        .file_stem()?
        .to_str()?
        .to_ascii_lowercase();
    match name.as_str() {
        "bash" => Some(LocalShellKind::Bash),
        "zsh" => Some(LocalShellKind::Zsh),
        "fish" => Some(LocalShellKind::Fish),
        "pwsh" | "powershell" => Some(LocalShellKind::PowerShell),
        _ => None,
    }
}

/// It determines whether the startup mode allows the installation of the rc/bootstrap hook, based
/// on the input parameters rather than guessing the path. PowerShell’s `-NoProfile` function only
/// disables user profiles; this application can still explicitly load its own temporary hook.
/// However, in case of explicit commands, scripts, or non-interactive modes, the integration
/// mechanism remains unchanged.
///
/// @author kongweiguang
fn accepts_shell_arguments(kind: LocalShellKind, args: &[OsString]) -> bool {
    for argument in args {
        let Some(argument) = argument.to_str() else {
            return false;
        };
        let option = argument.to_ascii_lowercase();
        if kind == LocalShellKind::PowerShell && option == "-noprofile" {
            continue;
        }
        if !option.starts_with('-') {
            return false;
        }
        let forbidden = match kind {
            LocalShellKind::Bash => {
                option == "--"
                    || option.starts_with("--command")
                    || option.starts_with("--rcfile")
                    || option.starts_with("--init-file")
                    || option.starts_with("--norc")
                    || option.starts_with("--noprofile")
                    || option.starts_with("--login")
                    || option.starts_with("-c")
                    || (option.starts_with('-') && option[1..].contains('c'))
                    || (option.starts_with('-') && option[1..].contains('l'))
            }
            LocalShellKind::Zsh => {
                option == "--"
                    || option.starts_with("--command")
                    || option.starts_with("--no-rcs")
                    || option.starts_with("--no-global-rcs")
                    || (option.starts_with('-')
                        && option[1..]
                            .chars()
                            .any(|option| matches!(option, 'c' | 'f')))
            }
            LocalShellKind::Fish => {
                option == "--"
                    || option.starts_with("--command")
                    || option.starts_with("--init-command")
                    || option.starts_with("--no-config")
                    || option.starts_with("-c")
                    || option.starts_with("-n")
            }
            LocalShellKind::PowerShell => [
                "-command",
                "-c",
                "-file",
                "-f",
                "-encodedcommand",
                "-e",
                "-noninteractive",
                "-noprofile",
                "-configurationfile",
                "-settingsfile",
                "-inputformat",
            ]
            .iter()
            .any(|prefix| {
                option == *prefix
                    || option.starts_with(&format!("{prefix}:"))
                    || option.starts_with(&format!("{prefix}="))
            }),
        };
        if forbidden {
            return false;
        }
    }
    true
}

/// Read the user’s current Zsh configuration directory. If the specified path is unknown or not in UTF-8 format, no attempt will be made to load the startup directory.
fn original_zdotdir(target: &LocalSessionTarget) -> AppResult<String> {
    let target_value = target.environment.get(OsStr::new("ZDOTDIR"));
    let inherited_value = env::var_os("ZDOTDIR");
    let home_value = target
        .environment
        .get(OsStr::new("HOME"))
        .cloned()
        .or_else(|| env::var_os("HOME"));
    target_value
        .or(inherited_value.as_ref())
        .or(home_value.as_ref())
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            AppError::unsupported("无法安全确定 Zsh 用户配置目录，未启用 shell integration")
        })
}

/// Configure the Zsh wrapper to point to the user's directory. Also, retain the temporary ZDOTDIR during file reading operations.
fn zsh_wrapper_prelude(
    original_zdotdir: &str,
    temporary_directory: &Path,
    initialize: bool,
) -> String {
    let original = shell_single_quote(original_zdotdir);
    let temporary = shell_single_quote(&temporary_directory.to_string_lossy());
    if initialize {
        format!(
            "# 先加载原用户启动文件，再返回临时目录读取后续 wrapper。\n__kerminal_hook_zdotdir={temporary}\n__kerminal_user_zdotdir={original}\nZDOTDIR=$__kerminal_user_zdotdir\n"
        )
    } else {
        "# 后续 wrapper 继承上一用户启动文件更新后的 ZDOTDIR。\nZDOTDIR=${__kerminal_user_zdotdir:-$HOME}\n".to_owned()
    }
}

/// Use shell-safe literals to represent the user configuration paths that will be read by the shell during the temporary directory creation process.
fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Generate an absolute path that properly escapes Fish’s init command, specifically handling cases where the command contains single quotes.
fn fish_quote(path: &Path) -> AppResult<String> {
    let path = path
        .to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .ok_or_else(|| AppError::unsupported("Fish hook 路径不是安全的 UTF-8 路径"))?;
    Ok(format!(
        "'{}'",
        path.replace('\\', "\\\\").replace('\'', "\\'")
    ))
}

/// A PowerShell single-quoted string is generated, where the path components are not interpreted as expressions.
fn powershell_quote(path: &Path) -> AppResult<String> {
    let path = path
        .to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .ok_or_else(|| AppError::unsupported("PowerShell hook 路径不是安全的 UTF-8 路径"))?;
    Ok(format!("'{}'", path.replace('\'', "''")))
}

/// The unique directory holds multiple shell startup files, which are cleared together after the process tree is terminated.
struct TemporaryShellFiles {
    directory: PathBuf,
}

impl TemporaryShellFiles {
    /// Use UUID for double anti-collision protection, along with methods like create_dir and create_new, to create private temporary configuration directories.
    fn create() -> AppResult<Self> {
        let base = env::temp_dir();
        for _ in 0..8 {
            let directory = base.join(format!("kerminal-shell-{}", Uuid::new_v4()));
            match fs::create_dir(&directory) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Err(source) =
                            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
                        {
                            let _ = fs::remove_dir_all(&directory);
                            return Err(shell_file_error("设置 shell hook 目录权限失败", source));
                        }
                    }
                    return Ok(Self { directory });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(shell_file_error("创建 shell hook 临时目录失败", source));
                }
            }
        }
        Err(AppError::conflict("无法分配独立 shell hook 临时目录"))
    }

    /// Use exclusive creation and fsync operations in scripts to avoid accessing partially completed files or relying on external symbolic links.
    fn write_script(&self, path: &Path, contents: &str) -> AppResult<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .map_err(|source| shell_file_error("创建 shell hook 文件失败", source))?;
        file.write_all(contents.as_bytes())
            .map_err(|source| shell_file_error("写入 shell hook 文件失败", source))?;
        file.sync_all()
            .map_err(|source| shell_file_error("同步 shell hook 文件失败", source))
    }
}

impl Drop for TemporaryShellFiles {
    /// After the PTY process tree releases its guards, the independent script directories are cleaned up.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// Convert file system errors into public infrastructure errors that do not include temporary paths.
fn shell_file_error(context: &'static str, source: io::Error) -> AppError {
    AppError::infrastructure_with_source(context, source)
}

impl LocalShellStartupPlan {
    /// When the shell is unknown, or there are conflicts with explicit user-defined startup constraints, the original startup semantics are retained without modification.
    fn passthrough(target: &LocalSessionTarget, reason: ShellIntegrationUnavailableReason) -> Self {
        Self {
            args: target.args.clone(),
            env: BTreeMap::new(),
            dialect: RemoteShellDialect::Unknown,
            lifetime_guard: None,
            bootstrap_status: ShellIntegrationBootstrapStatus::Unsupported,
            unavailable_reason: Some(reason),
            editing_nonce: None,
        }
    }
}

/// The shell that can be hooked in this module does not use the standard POSIX dialect for its implementation details.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalShellKind {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

impl LocalShellKind {
    /// It only accepts the names of executable files for which the startup hook has already been implemented. It does not attempt to infer the shell environment variables based on default values.
    fn from_program(program: &OsStr) -> Option<Self> {
        local_shell_kind(program)
    }

    /// Converts the specific shell implementation into a terminal command wrapper, ensuring that it adheres to the required security syntax rules.
    fn dialect(self) -> RemoteShellDialect {
        match self {
            Self::Bash | Self::Zsh => RemoteShellDialect::Posix,
            Self::Fish => RemoteShellDialect::Fish,
            Self::PowerShell => RemoteShellDialect::PowerShell,
        }
    }

    /// Reject command mode and disable the argv parameter in configurations, to prevent the script from being hooked into one-time commands or shells without a rc mechanism.
    fn accepts_arguments(self, args: &[OsString]) -> bool {
        accepts_shell_arguments(self, args)
    }
}
