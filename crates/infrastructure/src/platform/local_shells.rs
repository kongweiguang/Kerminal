//! By checking the limited file metadata, we can determine which local shells are available on the current platform.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult,
    local_shells::{LocalShellCandidate, LocalShellDiscovery, MAX_LOCAL_SHELL_CANDIDATES},
};
use tokio_util::sync::CancellationToken;

const MAX_PATH_DIRECTORIES: usize = 256;

/// The stateless platform detector only checks the installation path, without running any shells, VS initialization scripts, or user profiles.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemLocalShellDiscovery;

impl SystemLocalShellDiscovery {
    /// A stateless discovery agent is created, allowing the desktop composition to be explicitly injected into the system, thereby eliminating the need for the UI to directly access the system environment.
    pub const fn new() -> Self {
        Self
    }
}

impl LocalShellDiscovery for SystemLocalShellDiscovery {
    /// List existing and executable candidates based on the current operating system; cancel the effect between each boundary path detection.
    fn discover(&self, cancellation: &CancellationToken) -> AppResult<Vec<LocalShellCandidate>> {
        ensure_not_cancelled(cancellation)?;
        #[cfg(windows)]
        {
            discover_windows(cancellation)
        }
        #[cfg(unix)]
        {
            discover_unix(cancellation)
        }
        #[cfg(not(any(windows, unix)))]
        {
            Err(AppError::unsupported("当前平台不支持本地 Shell 候选发现"))
        }
    }
}

/// Cancel the response before each system metadata check to prevent closed editors from receiving outdated results.
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("本地 Shell 发现已取消"))
    } else {
        Ok(())
    }
}

/// Search for absolutely executable files along the specified path, and skip over variable relative entries such as those in the current directory.
fn find_in_path(name: &OsStr, cancellation: &CancellationToken) -> AppResult<Option<PathBuf>> {
    let path_value = env::var_os("PATH").unwrap_or_default();
    for directory in env::split_paths(&path_value).take(MAX_PATH_DIRECTORIES) {
        ensure_not_cancelled(cancellation)?;
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(name);
        if is_executable_file(&candidate) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Only ordinary files are accepted. Unix also requires at least one execution bit. In Windows, the selection is determined by the `.exe` path and the existence of the file itself.
fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        path.extension()
            .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("exe"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// The same shell only returns one PATH preference, and enforces the restrictions on the number of cancellations and candidates throughout the collection process.
fn push_candidate(
    candidates: &mut Vec<LocalShellCandidate>,
    seen_ids: &mut HashSet<String>,
    id: &str,
    display_name: &str,
    program: PathBuf,
    args: Vec<OsString>,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    ensure_not_cancelled(cancellation)?;
    if candidates.len() >= MAX_LOCAL_SHELL_CANDIDATES || seen_ids.contains(id) {
        return Ok(());
    }
    if !program.is_absolute() || !is_executable_file(&program) {
        return Ok(());
    }
    seen_ids.insert(id.to_owned());
    candidates.push(LocalShellCandidate::new(
        id,
        display_name,
        program.into_os_string(),
        args,
    )?);
    Ok(())
}

/// In Windows, the candidates are sorted according to the common development process. The system directory fallback mechanism does not change the existing default PowerShell parsing behavior.
#[cfg(windows)]
fn discover_windows(cancellation: &CancellationToken) -> AppResult<Vec<LocalShellCandidate>> {
    let mut candidates = Vec::new();
    let mut seen_ids = HashSet::new();
    let system_root = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute());

    for (id, label, executable, args) in [
        (
            "pwsh",
            "PowerShell 7",
            OsString::from("pwsh.exe"),
            vec![OsString::from("-NoLogo")],
        ),
        (
            "powershell",
            "Windows PowerShell",
            OsString::from("powershell.exe"),
            vec![OsString::from("-NoLogo")],
        ),
        (
            "cmd",
            "Command Prompt",
            OsString::from("cmd.exe"),
            Vec::new(),
        ),
        (
            "wsl",
            "WSL (default distribution)",
            OsString::from("wsl.exe"),
            Vec::new(),
        ),
    ] {
        ensure_not_cancelled(cancellation)?;
        let mut selected_path = find_in_path(&executable, cancellation)?;
        if selected_path.is_none() {
            selected_path = match (id, system_root.as_deref()) {
                ("pwsh", _) => find_installed_pwsh(cancellation)?,
                ("powershell", Some(root)) => Some(
                    root.join("System32")
                        .join("WindowsPowerShell")
                        .join("v1.0")
                        .join(&executable),
                ),
                ("cmd" | "wsl", Some(root)) => Some(root.join("System32").join(&executable)),
                _ => None,
            }
            .filter(|path| is_executable_file(path));
        }
        if let Some(path) = selected_path {
            push_candidate(
                &mut candidates,
                &mut seen_ids,
                id,
                label,
                path,
                args,
                cancellation,
            )?;
        }
    }

    if let Some(path) = find_git_bash(cancellation)? {
        push_candidate(
            &mut candidates,
            &mut seen_ids,
            "git-bash",
            "Git Bash",
            path,
            vec![OsString::from("--login")],
            cancellation,
        )?;
    }
    discover_visual_studio_prompts(&mut candidates, &mut seen_ids, cancellation)?;
    Ok(candidates)
}

/// Search the common installation directory in PowerShell for official versions, preview versions, and long-term support versions of the software that are not listed in the PATH environment variable.
#[cfg(windows)]
fn find_installed_pwsh(cancellation: &CancellationToken) -> AppResult<Option<PathBuf>> {
    for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
        let Some(root) = env::var_os(variable).map(PathBuf::from) else {
            continue;
        };
        if !root.is_absolute() {
            continue;
        }
        for version in ["7", "7-preview", "7-lts"] {
            ensure_not_cancelled(cancellation)?;
            let candidate = root.join("PowerShell").join(version).join("pwsh.exe");
            if is_executable_file(&candidate) {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

/// Locate the bash.exe file in the typical Git for Windows installation directory or within the PATH environment variable. Ensure that no other Bash versions are mistakenly identified as Git Bash.
#[cfg(windows)]
fn find_git_bash(cancellation: &CancellationToken) -> AppResult<Option<PathBuf>> {
    let mut known_paths = Vec::new();
    for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = env::var_os(variable).map(PathBuf::from) {
            known_paths.push(root.join("Git").join("bin").join("bash.exe"));
        }
    }
    if let Some(local_app_data) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        known_paths.push(
            local_app_data
                .join("Programs")
                .join("Git")
                .join("bin")
                .join("bash.exe"),
        );
    }
    for path in known_paths {
        ensure_not_cancelled(cancellation)?;
        if path.is_absolute() && is_git_bash_path(&path) && is_executable_file(&path) {
            return Ok(Some(path));
        }
    }

    let path_value = env::var_os("PATH").unwrap_or_default();
    for directory in env::split_paths(&path_value).take(MAX_PATH_DIRECTORIES) {
        ensure_not_cancelled(cancellation)?;
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join("bash.exe");
        if is_git_bash_path(&candidate) && is_executable_file(&candidate) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Check whether there is a directory containing the Git for Windows installation file in the path. This helps prevent duplicate displays of information related to other Bash distributions.
#[cfg(windows)]
fn is_git_bash_path(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("Git")
    })
}

/// Only versions and editions with specific IDs are listed. Additionally, the first available VsDevCmd startup item for each version is returned.
#[cfg(windows)]
fn discover_visual_studio_prompts(
    candidates: &mut Vec<LocalShellCandidate>,
    seen_ids: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    let command_prompt = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| root.join("System32").join("cmd.exe"))
        .filter(|path| path.is_absolute() && is_executable_file(path));
    let Some(command_prompt) = command_prompt else {
        return Ok(());
    };

    if let Some(install) = env::var_os("VSINSTALLDIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        let script = install.join("Common7").join("Tools").join("VsDevCmd.bat");
        if script.is_file() {
            add_vs_prompt(
                candidates,
                seen_ids,
                "vsdevcmd-current",
                "Visual Studio Developer Command Prompt",
                &command_prompt,
                &script,
                cancellation,
            )?;
        }
    }

    let roots = [
        env::var_os("ProgramFiles(x86)"),
        env::var_os("ProgramFiles"),
    ];
    for year in ["2026", "2022", "2019", "2017"] {
        let mut found_for_year = false;
        for root in &roots {
            let Some(root) = root.as_ref().map(PathBuf::from) else {
                continue;
            };
            if !root.is_absolute() {
                continue;
            }
            for edition in [
                "Community",
                "Professional",
                "Enterprise",
                "BuildTools",
                "Preview",
            ] {
                ensure_not_cancelled(cancellation)?;
                let script = root
                    .join("Microsoft Visual Studio")
                    .join(year)
                    .join(edition)
                    .join("Common7")
                    .join("Tools")
                    .join("VsDevCmd.bat");
                if !script.is_file() {
                    continue;
                }
                let id = format!("vsdevcmd-{year}");
                let label = format!("VS Developer Command Prompt {year} ({edition})");
                add_vs_prompt(
                    candidates,
                    seen_ids,
                    &id,
                    &label,
                    &command_prompt,
                    &script,
                    cancellation,
                )?;
                found_for_year = true;
                break;
            }
            if found_for_year {
                break;
            }
        }
    }
    Ok(())
}

/// The identified Microsoft developer batch processes are listed as candidate parameters. These processes will only be executed after the user makes a decision regarding them.
#[cfg(windows)]
fn add_vs_prompt(
    candidates: &mut Vec<LocalShellCandidate>,
    seen_ids: &mut HashSet<String>,
    id: &str,
    label: &str,
    command_prompt: &Path,
    startup_script: &Path,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    let command = format!("call \"{}\"", startup_script.display());
    push_candidate(
        candidates,
        seen_ids,
        id,
        label,
        command_prompt.to_path_buf(),
        vec![OsString::from("/K"), OsString::from(command)],
        cancellation,
    )
}

/// The Unix shell provides stable identities based on platform priorities; it only checks the
/// common binary directories within the PATH. On macOS, the default shell is zsh (the built-in bash
/// is outdated at version 3.2). When starting the system from `.app`, a login parameter is added to
/// zsh/fish to load `.zprofile`/Homebrew PATH, while maintaining all shell functionalities.
///
/// @author kongweiguang
#[cfg(unix)]
fn discover_unix(cancellation: &CancellationToken) -> AppResult<Vec<LocalShellCandidate>> {
    let mut candidates = Vec::new();
    let mut seen_ids = HashSet::new();
    for (id, label, command) in unix_shell_specs(cfg!(target_os = "macos")) {
        ensure_not_cancelled(cancellation)?;
        if let Some(path) = find_in_path(OsStr::new(command), cancellation)?
            .or(find_in_unix_system_dirs(command, cancellation)?)
        {
            push_candidate(
                &mut candidates,
                &mut seen_ids,
                id,
                label,
                path,
                unix_shell_default_arguments(id, cfg!(target_os = "macos")),
                cancellation,
            )?;
        }
    }
    Ok(candidates)
}

/// Returns a list of Unix shell options, sorted by platform preference. For macOS, zsh is given priority; for Linux, bash remains the preferred option.
///
/// @author kongweiguang
#[cfg(any(unix, test))]
fn unix_shell_specs(is_macos: bool) -> [(&'static str, &'static str, &'static str); 8] {
    if is_macos {
        [
            ("zsh", "Zsh", "zsh"),
            ("bash", "Bash", "bash"),
            ("fish", "Fish", "fish"),
            ("sh", "POSIX Shell", "sh"),
            ("dash", "Dash", "dash"),
            ("ksh", "KornShell", "ksh"),
            ("mksh", "MirBSD Korn Shell", "mksh"),
            ("pwsh", "PowerShell 7", "pwsh"),
        ]
    } else {
        [
            ("bash", "Bash", "bash"),
            ("zsh", "Zsh", "zsh"),
            ("fish", "Fish", "fish"),
            ("sh", "POSIX Shell", "sh"),
            ("dash", "Dash", "dash"),
            ("ksh", "KornShell", "ksh"),
            ("mksh", "MirBSD Korn Shell", "mksh"),
            ("pwsh", "PowerShell 7", "pwsh"),
        ]
    }
}

/// Add `-l` to the shells that support login mode in macOS, with all other parameters remaining empty.
///
/// @author kongweiguang
#[cfg(any(unix, test))]
fn unix_shell_default_arguments(id: &str, is_macos: bool) -> Vec<OsString> {
    if is_macos && matches!(id, "zsh" | "fish") {
        vec![OsString::from("-l")]
    } else {
        Vec::new()
    }
}

/// Fallback to a small number of standard installation directories for searching, still requiring absolute paths and Unix execution permissions.
#[cfg(unix)]
fn find_in_unix_system_dirs(
    command: &str,
    cancellation: &CancellationToken,
) -> AppResult<Option<PathBuf>> {
    for directory in ["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
        ensure_not_cancelled(cancellation)?;
        let candidate = Path::new(directory).join(command);
        if is_executable_file(&candidate) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "../../tests/unit/local_shells.rs"]
mod tests;
