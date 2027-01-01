//! Launch the default interactive shell via the SSH exec channel, ensuring that the PTY stdin is used solely for receiving user input.
//!
//! @author kongweiguang

use kerminal_application::{AppError, AppResult, connections::RemoteShellKind};
use kerminal_domain::connections::RemoteShellDialect;

use super::{BASH_HOOK, FISH_HOOK, POWERSHELL_HOOK, ZSH_ENV, ZSH_HOOK, ZSH_PROFILE, ZSH_RC};

const MAX_REMOTE_STARTUP_COMMAND_BYTES: usize = 64 * 1024;
const POSIX_CLEANUP_FUNCTION: &str = "__kerminal_cleanup() {\n\
    __kerminal_status=$?\n\
    trap - 0\n\
    if ! rm -rf -- \"$__kerminal_dir\"; then\n\
      printf '%s\\n' 'Kerminal: private shell startup cleanup failed' >&2\n\
      if [ \"$__kerminal_status\" -eq 0 ]; then __kerminal_status=125; fi\n\
    fi\n\
    exit \"$__kerminal_status\"\n\
  }";

#[cfg(test)]
#[path = "../../tests/unit/remote_startup.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "../../tests/unit/remote_startup_pty.rs"]
mod pty_tests;

#[cfg(all(test, windows))]
#[path = "../../tests/unit/remote_startup_wsl.rs"]
mod wsl_tests;

/// The exec startup script of the interactive shell; the PTY input channel no longer carries the startup script or the initial working directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RemoteInteractiveStartup {
    pub(crate) exec_command: String,
    /// This indicator only indicates that the hook is activated upon confirming the exec request. It does not mean that OSC 133 has actually been reached.
    pub(crate) shell_integration_enabled: bool,
    /// Generated along with the exec bootstrap. Nonces for other sessions that are recognized independently from remote outputs cannot be accepted.
    pub(crate) editing_nonce: Option<String>,
}

/// Builds the exec startup command from the exact shell kind; unknown shells keep the original request_shell path.<CR>
///
/// The current Bash path first sets up the controlled hook through the ENV startup file, then loads
/// it as a regular login/interactive shell. Similarly, Zsh/Fish/PowerShell also place the current
/// working directory and any additional hooks into the startup phase, after their own
/// configurations are completed. The startup script is transmitted via the exec channel, thereby
/// avoiding issues related to PTY canonical lines or competing processes during startup.
///
/// @author kongweiguang
pub(crate) fn remote_interactive_startup(
    kind: RemoteShellKind,
    dialect: RemoteShellDialect,
    working_directory: Option<&str>,
) -> AppResult<Option<RemoteInteractiveStartup>> {
    if working_directory.is_some_and(|directory| directory.contains('\0')) {
        return Err(AppError::invalid(
            "SSH terminal cwd contains an invalid character",
        ));
    }

    let Some(expected_dialect) = shell_kind_dialect(kind) else {
        if working_directory.is_some() {
            return Err(AppError::unsupported(
                "SSH shell identity is unknown; a working directory cannot be applied safely",
            ));
        }
        return Ok(None);
    };
    if dialect != RemoteShellDialect::Unknown && dialect != expected_dialect {
        return Err(AppError::unsupported(
            "SSH shell identity and trusted shell dialect do not match",
        ));
    }

    let editing_nonce = uuid::Uuid::new_v4().simple().to_string();
    let exec_command = match kind {
        RemoteShellKind::Bash => bash_startup_command(working_directory),
        RemoteShellKind::Zsh => zsh_startup_command(working_directory),
        RemoteShellKind::Fish => fish_startup_command(working_directory),
        RemoteShellKind::PowerShell => powershell_startup_command(working_directory),
        RemoteShellKind::Other | RemoteShellKind::Unknown => unreachable!("unknown handled above"),
    }
    .replace("__KERMINAL_EDIT_NONCE__", &editing_nonce);
    if exec_command.len() > MAX_REMOTE_STARTUP_COMMAND_BYTES {
        return Err(AppError::invalid(
            "SSH shell startup command exceeds the supported size",
        ));
    }

    Ok(Some(RemoteInteractiveStartup {
        exec_command,
        shell_integration_enabled: true,
        editing_nonce: Some(editing_nonce),
    }))
}

/// The “shell kind” itself represents the results of nonce detection, and it is sufficient to map this to a fixed script syntax. Unknown shells are not considered for guessing their language characteristics.
///
/// @author kongweiguang
fn shell_kind_dialect(kind: RemoteShellKind) -> Option<RemoteShellDialect> {
    match kind {
        RemoteShellKind::Bash | RemoteShellKind::Zsh => Some(RemoteShellDialect::Posix),
        RemoteShellKind::Fish => Some(RemoteShellDialect::Fish),
        RemoteShellKind::PowerShell => Some(RemoteShellDialect::PowerShell),
        RemoteShellKind::Other | RemoteShellKind::Unknown => None,
    }
}

/// Generates the Bash ENV launcher that installs the hook in the original login profile order before stdin is handed to readline.<CR>
///
/// @author kongweiguang
fn bash_startup_command(working_directory: Option<&str>) -> String {
    let cwd = working_directory.map_or_else(String::new, |directory| {
        format!("\ncd -- {} || exit 125\n", posix_quote(directory))
    });
    let env_script = format!(
        "set +o posix\nshopt -u inherit_errexit 2>/dev/null || :\nunset ENV\n\
         if shopt -q login_shell; then\n\
           if [ -r /etc/profile ]; then . /etc/profile; fi\n\
           for __kerminal_profile in \"$HOME/.bash_profile\" \"$HOME/.bash_login\" \"$HOME/.profile\"; do\n\
             if [ -r \"$__kerminal_profile\" ]; then . \"$__kerminal_profile\"; break; fi\n\
           done\n\
         fi\n\
         unset __kerminal_profile{cwd}\n{BASH_HOOK}"
    );
    posix_exec_wrapper(&format!(
        "__kerminal_write_script \"$__kerminal_dir/bash-env\" {} || exit 125\n\
         ENV=\"$__kerminal_dir/bash-env\" bash --posix --login -i\n\
         __kerminal_status=$?\nexit \"$__kerminal_status\"",
        posix_quote(&env_script)
    ))
}

/// Constructs temporary ZDOTDIR wrappers for Zsh so cwd and hook install after the user's .zlogin.<CR>
///
/// @author kongweiguang
fn zsh_startup_command(working_directory: Option<&str>) -> String {
    let (zshenv, zprofile, zshrc, zlogin) = zsh_startup_scripts(working_directory);
    posix_exec_wrapper(&format!(
        "__kerminal_original_zdotdir=${{ZDOTDIR:-${{HOME:-}}}}\n\
         __kerminal_write_script \"$__kerminal_dir/.zshenv\" {} || exit 125\n\
         __kerminal_write_script \"$__kerminal_dir/.zprofile\" {} || exit 125\n\
         __kerminal_write_script \"$__kerminal_dir/.zshrc\" {} || exit 125\n\
         __kerminal_write_script \"$__kerminal_dir/.zlogin\" {} || exit 125\n\
         KERMINAL_ORIGINAL_ZDOTDIR=\"$__kerminal_original_zdotdir\" \\
         ZDOTDIR=\"$__kerminal_dir\" zsh -l -i\n\
         __kerminal_status=$?\nexit \"$__kerminal_status\"",
        posix_quote(&zshenv),
        posix_quote(&zprofile),
        posix_quote(&zshrc),
        posix_quote(&zlogin),
    ))
}

/// In each Zsh initialization file, first switch back to the user directory, and then the shared packaging script will load the user files.
///
/// @author kongweiguang
fn zsh_startup_scripts(working_directory: Option<&str>) -> (String, String, String, String) {
    let zshenv = format!(
        "__kerminal_hook_zdotdir=$ZDOTDIR\n\
         __kerminal_user_zdotdir=${{KERMINAL_ORIGINAL_ZDOTDIR:-$HOME}}\n\
         unset KERMINAL_ORIGINAL_ZDOTDIR\n\
         ZDOTDIR=$__kerminal_user_zdotdir\n{ZSH_ENV}"
    );
    let zprofile = format!("ZDOTDIR=${{__kerminal_user_zdotdir:-$HOME}}\n{ZSH_PROFILE}");
    let zshrc = format!(
        "ZDOTDIR=${{__kerminal_user_zdotdir:-$HOME}}\n{ZSH_RC}\nZDOTDIR=$__kerminal_hook_zdotdir\n"
    );
    let cwd = working_directory.map_or_else(String::new, |directory| {
        format!("cd -- {} || exit 125\n", posix_quote(directory))
    });
    let zlogin = format!(
        "ZDOTDIR=${{__kerminal_user_zdotdir:-$HOME}}\n\
         if [[ -r \"$ZDOTDIR/.zlogin\" ]]; then source \"$ZDOTDIR/.zlogin\"; fi\n\
         __kerminal_user_zdotdir=${{ZDOTDIR:-$HOME}}\n\
         ZDOTDIR=$__kerminal_user_zdotdir\n{cwd}{ZSH_HOOK}"
    );
    (zshenv, zprofile, zshrc, zlogin)
}

/// Fish's --init-command runs the short hook and cwd after the user config.fish but before interactive input.<CR>
///
/// @author kongweiguang
fn fish_startup_command(working_directory: Option<&str>) -> String {
    let cwd = working_directory.map_or_else(String::new, |directory| {
        format!("cd -- {}; or exit 125; ", fish_quote(directory))
    });
    let init_command = format!("{cwd}source \"$KERMINAL_HOOK_DIR/fish.fish\"");
    let wrapper = format!(
        "__kerminal_write_script \"$__kerminal_dir/fish.fish\" {} || exit 125\n\
         KERMINAL_HOOK_DIR=\"$__kerminal_dir\" fish --login --interactive --init-command {}\n\
         __kerminal_status=$?\nexit \"$__kerminal_status\"",
        posix_quote(FISH_HOOK),
        posix_quote(&init_command),
    );
    fish_exec_wrapper(&wrapper)
}

/// PowerShell keeps profiles enabled, runs the hook and cwd via child -Login/-NoExit, and cleans up the private directory in finally.<CR>
///
/// @author kongweiguang
fn powershell_startup_command(working_directory: Option<&str>) -> String {
    let cwd = working_directory.map_or_else(String::new, |directory| {
        format!(
            "Set-Location -LiteralPath {} -ErrorAction Stop",
            powershell_quote(directory)
        )
    });
    let child_steps = if cwd.is_empty() {
        String::new()
    } else {
        format!("; {cwd}")
    };
    let child_prefix = powershell_quote("try { . ");
    let child_suffix = powershell_quote(&format!(
        "{child_steps}; }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 125 }}"
    ));
    let write_hook = powershell_quote(POWERSHELL_HOOK);
    format!(
        "$ErrorActionPreference = 'Stop'; \
         $__kerminal_temp_root = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()); \
         $__kerminal_separator = [string][IO.Path]::DirectorySeparatorChar; \
         if (-not $__kerminal_temp_root.EndsWith($__kerminal_separator, [System.StringComparison]::Ordinal)) {{ $__kerminal_temp_root += $__kerminal_separator }}; \
         $__kerminal_path_comparison = [System.StringComparison]::Ordinal; \
         if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {{ $__kerminal_path_comparison = [System.StringComparison]::OrdinalIgnoreCase }}; \
         $__kerminal_candidate = [IO.Path]::GetFullPath([IO.Path]::Combine($__kerminal_temp_root, ('kerminal-' + [guid]::NewGuid().ToString('N')))); \
         if (-not $__kerminal_candidate.StartsWith($__kerminal_temp_root, $__kerminal_path_comparison)) {{ throw 'private directory path escaped the temporary root' }}; \
         if ([IO.Directory]::Exists($__kerminal_candidate) -or [IO.File]::Exists($__kerminal_candidate)) {{ throw 'private directory name is already occupied' }}; \
         $__kerminal_dir = $null; $__kerminal_directory_created = $false; $__kerminal_cleanup_failed = $false; $__kerminal_status = $null; \
         try {{ \
           $__kerminal_directory_info = [IO.Directory]::CreateDirectory($__kerminal_candidate); \
           $__kerminal_dir = [IO.Path]::GetFullPath($__kerminal_directory_info.FullName); $__kerminal_directory_created = $true; \
           if (-not [string]::Equals($__kerminal_dir, $__kerminal_candidate, $__kerminal_path_comparison) -or -not $__kerminal_dir.StartsWith($__kerminal_temp_root, $__kerminal_path_comparison)) {{ throw 'private directory path validation failed' }}; \
           $__kerminal_directory_attributes = [IO.File]::GetAttributes($__kerminal_dir); \
           if (($__kerminal_directory_attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {{ throw 'private directory must not be a reparse point' }}; \
           if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {{ & chmod 700 -- $__kerminal_dir; if ($LASTEXITCODE -ne 0) {{ throw 'temporary directory permissions failed' }} }}; \
           [IO.File]::WriteAllText((Join-Path $__kerminal_dir 'powershell.ps1'), {write_hook}, [Text.UTF8Encoding]::new($false)); \
           $__kerminal_hook_literal = \"'\" + (Join-Path $__kerminal_dir 'powershell.ps1').Replace(\"'\", \"''\") + \"'\"; \
           $__kerminal_child_command = {child_prefix} + $__kerminal_hook_literal + {child_suffix}; \
           $__kerminal_executable = (Get-Process -Id $PID -ErrorAction Stop).Path; \
           if (-not $__kerminal_executable) {{ throw 'current shell executable path is unavailable' }}; \
           $__kerminal_args = @('-NoLogo', '-NoExit', '-Command', $__kerminal_child_command); \
           if ($PSVersionTable.PSVersion.Major -ge 6 -and [Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {{ $__kerminal_args = @('-Login') + $__kerminal_args }}; \
           $__kerminal_status = 0; \
           & $__kerminal_executable @__kerminal_args; \
           if ($null -ne $LASTEXITCODE) {{ $__kerminal_status = $LASTEXITCODE }}; \
         }} finally {{ \
           if ($__kerminal_directory_created) {{ \
             try {{ \
               $__kerminal_cleanup_path = [IO.Path]::GetFullPath($__kerminal_dir); \
               if (-not [string]::Equals($__kerminal_cleanup_path, $__kerminal_candidate, $__kerminal_path_comparison) -or -not $__kerminal_cleanup_path.StartsWith($__kerminal_temp_root, $__kerminal_path_comparison)) {{ throw 'private directory cleanup path validation failed' }}; \
               $__kerminal_cleanup_attributes = [IO.File]::GetAttributes($__kerminal_cleanup_path); \
               if (($__kerminal_cleanup_attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {{ throw 'private directory cleanup rejected a reparse point' }}; \
               [IO.Directory]::Delete($__kerminal_cleanup_path, $true); \
               if ([IO.Directory]::Exists($__kerminal_cleanup_path)) {{ throw 'private directory still exists after cleanup' }}; \
             }} catch {{ [Console]::Error.WriteLine('Kerminal: private shell startup cleanup failed'); $__kerminal_cleanup_failed = $true }} \
           }} \
         }}; \
         if ($__kerminal_cleanup_failed -and ($null -eq $__kerminal_status -or $__kerminal_status -eq 0)) {{ exit 125 }}; \
         if ($null -ne $__kerminal_status) {{ exit $__kerminal_status }}"
    )
}

/// The POSIX exec wrapper exclusively owns this mktemp directory and cleans it up via trap after the interactive child returns.<CR>
///
/// @author kongweiguang
fn posix_exec_wrapper(child_script: &str) -> String {
    format!(
        "/bin/sh -c {}",
        posix_quote(&posix_exec_wrapper_body(child_script))
    )
}

/// This operation only cleans the POSIX structures related to this private directory, allowing the launcher to share these structures and verify their internal order directly.
///
/// @author kongweiguang
fn posix_exec_wrapper_body(child_script: &str) -> String {
    let wrapper = format!(
        "umask 077\n\
         __kerminal_dir=$(mktemp -d \"${{TMPDIR:-/tmp}}/kerminal.XXXXXXXXXX\") || exit 125\n\
         {POSIX_CLEANUP_FUNCTION}\n\
         __kerminal_write_script() {{ printf '%s' \"$2\" > \"$1\"; }}\n\
         trap '__kerminal_cleanup' 0\n\
         trap 'exit 129' HUP\ntrap 'exit 130' INT\ntrap 'exit 143' TERM\n\
         {child_script}"
    );
    wrapper
}

/// Fish's outer command encodes the complete POSIX wrapper with its single-quote rules, never mixing shell syntax into PTY input.<CR>
///
/// @author kongweiguang
fn fish_exec_wrapper(child_script: &str) -> String {
    let wrapper = posix_exec_wrapper_body(child_script);
    format!("'/bin/sh' -c {}", fish_quote(&wrapper))
}

/// POSIX shell single-quoting only permits closing the quote then re-encoding the quote character, preventing cwd/script from escaping the data context.<CR>
///
/// @author kongweiguang
fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The Fish literal single quote rule treats backslashes and quotes differently during escaping process. It does not allow reuse of POSIX quotation functions.
///
/// @author kongweiguang
fn fish_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// In PowerShell, literal strings containing single quotes are denoted by paired quotation marks. This prevents any execution of content located within those quotes.
///
/// @author kongweiguang
fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
