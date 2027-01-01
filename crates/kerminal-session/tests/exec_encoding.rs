//! End-to-end checks of SSH exec quoting against local shells.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, process::Command};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use kerminal_application::connections::{ExecRequest, ShellScriptRequest};
use kerminal_domain::connections::RemoteShellDialect;

#[allow(
    dead_code,
    reason = "测试通过 path import 复用产品模块，但只覆盖其中一部分能力"
)]
#[path = "../src/connections/exec.rs"]
mod exec;

use exec::{ExecEncodingError, encode_exec_command, encode_shell_script};

/// Builds an executable PowerShell structured request whose arguments contain shell characters that would trigger variable expansion.
fn request(program: &str, args: &[&str]) -> ExecRequest {
    ExecRequest {
        program: program.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        environment: BTreeMap::new(),
        working_directory: None,
    }
}

/// Explicitly provides a test environment for the raw shell script, covering the same safe encoding path used by the legacy MCP ephemeral agent environment.
fn shell_script(script: &str, environment: &[(&str, &str)]) -> ShellScriptRequest {
    ShellScriptRequest {
        script: script.to_owned(),
        environment: environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

/// Verifies the encoding result through pwsh; the Windows probe must disable console windows so background tests never steal focus.
fn run_powershell(command: &str) -> Option<std::process::Output> {
    let mut process = Command::new("pwsh");
    #[cfg(windows)]
    process.creation_flags(0x0800_0000);
    process
        .args(["-NoProfile", "-NonInteractive", "-Command", command])
        .output()
        .ok()
}

/// Verifies the encoding result with fish when available; neither the native process nor the WSL probe may create a console window on Windows.
/// wsl.exe can still start and return a non-zero exit code when fish is missing, so availability must be probed separately; a missing tool must not be mistaken for an encoding failure.
fn run_fish(command: &str) -> Option<std::process::Output> {
    let mut native = Command::new("fish");
    #[cfg(windows)]
    native.creation_flags(0x0800_0000);
    if let Ok(output) = native.args(["-c", command]).output() {
        return Some(output);
    }

    let mut probe = Command::new("wsl.exe");
    #[cfg(windows)]
    probe.creation_flags(0x0800_0000);
    let available = probe
        .args(["-e", "fish", "--version"])
        .output()
        .is_ok_and(|output| output.status.success());
    if !available {
        return None;
    }

    let mut wsl = Command::new("wsl.exe");
    #[cfg(windows)]
    wsl.creation_flags(0x0800_0000);
    wsl.args(["-e", "fish", "-c", command]).output().ok()
}

/// Confirms the expression-injection payload reaches the target program as the original argument text.
#[test]
fn powershell_preserves_shell_metacharacters_as_argument_data() {
    let request = request("Write-Output", &["$(throw 'executed'); 'quoted'"]);
    let command = encode_exec_command(&request, RemoteShellDialect::PowerShell).unwrap();
    let Some(output) = run_powershell(&command) else {
        eprintln!("pwsh is unavailable; skipping shell execution check");
        return;
    };

    assert!(output.status.success(), "encoded PowerShell command failed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "$(throw 'executed'); 'quoted'"
    );
}

/// Confirms a native program's non-zero exit status is not swallowed by the PowerShell wrapper layer.
#[test]
fn powershell_preserves_native_nonzero_exit_code() {
    let request = request("cmd.exe", &["/c", "exit", "37"]);
    let command = encode_exec_command(&request, RemoteShellDialect::PowerShell).unwrap();
    let Some(output) = run_powershell(&command) else {
        eprintln!("pwsh is unavailable; skipping shell execution check");
        return;
    };
    if !cfg!(windows) {
        eprintln!("cmd.exe is unavailable on this platform; skipping native exit-code check");
        return;
    }

    assert_eq!(output.status.code(), Some(37));
}

/// Confirms a launch failure does not inherit the previous command's exit code and masquerade as success.
#[test]
fn powershell_reports_missing_program_as_failure() {
    let request = request("kerminal-program-that-does-not-exist", &[]);
    let command = encode_exec_command(&request, RemoteShellDialect::PowerShell).unwrap();
    let Some(output) = run_powershell(&command) else {
        eprintln!("pwsh is unavailable; skipping shell execution check");
        return;
    };

    assert!(!output.status.success());
}

/// Rejects program names starting with a hyphen so POSIX shell builtins cannot interpret them as options.
#[test]
fn option_like_program_is_rejected() {
    let request = request("-program", &[]);
    assert_eq!(
        encode_exec_command(&request, RemoteShellDialect::Posix),
        Err(ExecEncodingError::OptionLikeProgram)
    );
}

/// Raw scripts without extra environment values keep the native script semantics of SSH exec, including hosts with unknown dialects.
#[test]
fn raw_shell_script_without_environment_is_passed_through() {
    let request = shell_script("printf '%s\\n' user-script", &[]);
    assert_eq!(
        encode_shell_script(&request, RemoteShellDialect::Unknown),
        Ok(request.script)
    );
}

/// PowerShell environment values are encoded literally; the script itself remains the shell source explicitly submitted by the caller.
#[test]
fn powershell_shell_environment_value_is_literal() {
    let request = shell_script(
        "Write-Output $env:KERNEL_TEST_PROXY",
        &[("KERNEL_TEST_PROXY", "$(throw 'injected'); value")],
    );
    let command = encode_shell_script(&request, RemoteShellDialect::PowerShell).unwrap();
    let Some(output) = run_powershell(&command) else {
        eprintln!("pwsh is unavailable; skipping shell execution check");
        return;
    };

    assert!(output.status.success(), "encoded shell environment failed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "$(throw 'injected'); value"
    );
}

/// A known shell dialect is only required when setting environment variables, avoiding mis-encoded assignments on unknown dialects.
#[test]
fn shell_environment_rejects_unknown_dialect_and_invalid_names() {
    let request = shell_script("true", &[("VALID_NAME", "value")]);
    assert_eq!(
        encode_shell_script(&request, RemoteShellDialect::Unknown),
        Err(ExecEncodingError::UnknownShellDialect)
    );
    let request = shell_script("true", &[("BAD;NAME", "value")]);
    assert_eq!(
        encode_shell_script(&request, RemoteShellDialect::Posix),
        Err(ExecEncodingError::InvalidEnvironmentName)
    );
}

/// Fish argv encoding must hand single quotes, backslashes, newlines, CJK characters, and command substitution characters verbatim to the target program.
#[test]
fn fish_preserves_quotes_newlines_and_unicode_as_argument_data() {
    let payload = "中文\nquote' backslash\\ ; printf KERM_INJECTED $(printf INJECTED)";
    let request = request("printf", &["<%s>\n", payload]);
    let command = encode_exec_command(&request, RemoteShellDialect::Fish).unwrap();
    let Some(output) = run_fish(&command) else {
        eprintln!("fish is unavailable; skipping shell execution check");
        return;
    };

    assert!(output.status.success(), "encoded fish command failed");
    assert_eq!(output.stdout, format!("<{payload}>\n").as_bytes());
}

/// Fish exported variables share the same exec shell scope as the raw script, and environment values are never reinterpreted.
#[test]
fn fish_shell_environment_stays_in_scope_and_literal() {
    let payload = "中文\nquoted' slash\\ $(printf INJECTED)";
    let request = shell_script(
        "printf '<%s>\\n' \"$KERM_TEST_VALUE\"",
        &[("KERM_TEST_VALUE", payload)],
    );
    let command = encode_shell_script(&request, RemoteShellDialect::Fish).unwrap();
    let Some(output) = run_fish(&command) else {
        eprintln!("fish is unavailable; skipping shell execution check");
        return;
    };

    assert!(output.status.success(), "encoded fish environment failed");
    assert_eq!(output.stdout, format!("<{payload}>\n").as_bytes());
}
