//! Testing the public contract between the shell startup plan and remote bootstrap.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use kerminal_domain::{connections::RemoteShellDialect, sessions::LocalSessionTarget};
use kerminal_infrastructure::shell_integration::{
    ShellIntegrationBootstrapStatus, ShellIntegrationUnavailableReason, prepare_local_shell,
};

/// Construct a minimal local execution environment, allowing the test to directly execute the specified program with the original argv.
fn target(program: &str, args: &[&str]) -> LocalSessionTarget {
    LocalSessionTarget {
        program: OsString::from(program),
        args: args.iter().map(OsString::from).collect(),
        working_directory: Some(PathBuf::from(".")),
        environment: BTreeMap::new(),
    }
}

/// Bash only adds hooks during maintainable and interactive startup processes, while retaining the parameters passed by the caller.
#[test]
fn local_bash_plan_keeps_arguments_and_owns_temporary_files() {
    let plan = prepare_local_shell(&target("bash", &["-i"])).expect("prepare bash startup");

    assert_eq!(
        plan.bootstrap_status,
        ShellIntegrationBootstrapStatus::Prepared
    );
    assert_eq!(plan.unavailable_reason, None);
    assert_eq!(plan.dialect, RemoteShellDialect::Posix);
    assert!(plan.lifetime_guard.is_some());
    assert_eq!(plan.args[0], "--rcfile");
    assert!(plan.args.iter().any(|argument| argument == "-i"));
}

/// The command mode should not be encapsulated into a continuous session. The original argv will continue to be passed to the regular shell for execution.
#[test]
fn command_mode_is_preserved_without_managed_integration() {
    let request = target("bash", &["-lc", "pwd"]);
    let plan = prepare_local_shell(&request).expect("preserve bash command mode");

    assert_eq!(plan.args, request.args);
    assert_eq!(
        plan.bootstrap_status,
        ShellIntegrationBootstrapStatus::Unsupported
    );
    assert_eq!(
        plan.unavailable_reason,
        Some(ShellIntegrationUnavailableReason::IncompatibleStartupArguments)
    );
    assert!(plan.lifetime_guard.is_none());
    assert_eq!(plan.dialect, RemoteShellDialect::Unknown);
}

/// `-NoProfile` only skips the configurations set by the user. However, it still allows adding temporary bootstrap files for this application in the interactive shell.
///
/// @author kongweiguang
#[test]
fn local_powershell_noprofile_keeps_managed_bootstrap() {
    let request = target("powershell.exe", &["-NoLogo", "-NoProfile"]);
    let plan = prepare_local_shell(&request).expect("prepare PowerShell startup");

    assert_eq!(
        plan.bootstrap_status,
        ShellIntegrationBootstrapStatus::Prepared
    );
    assert_eq!(plan.unavailable_reason, None);
    assert_eq!(plan.dialect, RemoteShellDialect::PowerShell);
    assert!(plan.lifetime_guard.is_some());
    assert_eq!(&plan.args[..request.args.len()], request.args.as_slice());
    assert_eq!(plan.args[request.args.len()], "-NoExit");
    assert_eq!(plan.args[request.args.len() + 1], "-Command");
    assert!(
        plan.args[request.args.len() + 2]
            .to_string_lossy()
            .contains("powershell.ps1")
    );
}

/// `-NoProfile` will not convert scripts, explicit commands, or non-interactive modes into interactive shells.
///
/// @author kongweiguang
#[test]
fn local_powershell_noprofile_keeps_explicit_execution_modes_unmanaged() {
    let cases: [&[&str]; 6] = [
        &["-NoProfile", "-Command", "Get-Date"],
        &["-NoProfile", "-File", "script.ps1"],
        &["-NoProfile", "-EncodedCommand", "R2V0LURhdGU="],
        &["-NoProfile", "-NonInteractive"],
        &["-NoProfile:unexpected"],
        &["-NoProfile=unexpected"],
    ];

    for arguments in cases {
        let request = target("powershell.exe", arguments);
        let plan = prepare_local_shell(&request).expect("preserve explicit PowerShell mode");

        assert_eq!(plan.args, request.args);
        assert_eq!(
            plan.bootstrap_status,
            ShellIntegrationBootstrapStatus::Unsupported
        );
        assert_eq!(
            plan.unavailable_reason,
            Some(ShellIntegrationUnavailableReason::IncompatibleStartupArguments)
        );
        assert!(plan.lifetime_guard.is_none());
        assert_eq!(plan.dialect, RemoteShellDialect::Unknown);
    }
}

/// Execute the actual script in the system's built-in PowerShell, and verify the old PSReadLine
/// along with OSC7 bytes containing Chinese characters, spaces, #, and %. The sub-process disables
/// the profile and only modifies its own key bindings; the custom-defined Enter key must be
/// retained intact, and it cannot appear as if integration is enabled. After clearing the host's
/// PSModulePath, the default module path is recreated by this shell to avoid accidentally loading a
/// new version of PSReadLine through pwsh during testing. Failed cmdlets must not reuse the global
/// LASTEXITCODE of previous native commands; unassignable failure codes remain as Unknown.
/// Explicitly prohibit the sub-process from creating a console, as background verification should
/// not interrupt users who are currently using their computers.
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_powershell_hook_supports_legacy_key_handler_and_real_osc_markers() {
    use std::{os::windows::process::CommandExt, process::Command};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let fixture = tempfile::tempdir().expect("create private cwd fixture");
    let directory = fixture.path().join("cwd 中文 #%");
    std::fs::create_dir(&directory).expect("create special-character cwd");

    let plan = prepare_local_shell(&target("powershell.exe", &["-NoLogo", "-NoProfile"]))
        .expect("prepare Windows PowerShell hook");
    let bootstrap = plan
        .args
        .last()
        .expect("bootstrap command")
        .to_str()
        .expect("UTF-8 bootstrap command");

    for custom_enter in [false, true] {
        let setup = if custom_enter {
            "Set-PSReadLineKeyHandler -Chord Enter -Function AddLine"
        } else {
            ""
        };
        let assertions = if custom_enter {
            r#"
if ($global:__kerminal_shell_integration_active) { throw 'Custom Enter was wrapped' }
if ($enter.Count -ne 1 -or $enter[0].Function -ne 'AddLine') { throw 'Custom Enter changed' }
if ((prompt) -cne 'KerminalPrompt> ') { throw 'Custom prompt changed' }
"#
        } else {
            r#"
if (-not $global:__kerminal_shell_integration_active) { throw 'Integration was not installed' }
if ($enter.Count -ne 1 -or $enter[0].Function -ne 'KerminalAcceptLine') { throw 'Enter hook missing' }
$directoryUri = [Uri]::EscapeDataString('/' + $PWD.ProviderPath.Replace('\', '/')).Replace('%2F', '/')
if (-not $directoryUri.EndsWith('/cwd%20%E4%B8%AD%E6%96%87%20%23%25')) { throw 'Cwd fixture encoding differs' }
$expected = "$([char]27)]7;file://$directoryUri`a$([char]27)]133;A`aKerminalPrompt> $([char]27)]133;B`a"
if ((prompt) -cne $expected) { throw 'Prompt OSC bytes differ' }
$global:__kerminal_command_active = $true
if ((prompt) -cne ("$([char]27)]133;D;0`a" + $expected)) { throw 'Completion OSC bytes differ' }
# Reproduce a prior native status followed by a distinct failed cmdlet.
& $env:ComSpec /d /c 'exit 23'
if ($LASTEXITCODE -ne 23) { throw 'Native exit-code fixture did not return 23' }
$global:__kerminal_command_active = $true
$missingPath = Join-Path $PWD ('kerminal-r43-missing-' + [guid]::NewGuid().ToString('N'))
Get-Item -LiteralPath $missingPath -ErrorAction SilentlyContinue
$failedPrompt = [string] (prompt)
if ($failedPrompt -cne ("$([char]27)]133;D`a" + $expected)) { throw 'Failed cmdlet reused a stale native exit code' }
if ($LASTEXITCODE -ne 23) { throw 'Shell integration changed the user LASTEXITCODE value' }
"#
        };
        let probe = format!(
            r#"
$ErrorActionPreference = 'Stop'
function global:prompt {{ 'KerminalPrompt> ' }}
{setup}
{bootstrap}
$enter = @(Get-PSReadLineKeyHandler | Where-Object {{ $_.Key -eq 'Enter' }})
{assertions}
$installedPrompt = ${{function:prompt}}.ToString()
{bootstrap}
if (${{function:prompt}}.ToString() -cne $installedPrompt) {{ throw 'Repeated installation changed prompt' }}
'KerminalHookProbeReady'
"#
        );
        let output = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .current_dir(&directory)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .env_remove("PSModulePath")
            .arg(probe)
            .output()
            .expect("run isolated Windows PowerShell hook probe");

        assert!(
            output.status.success(),
            "hook probe failed (custom_enter={custom_enter}): {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "hook emitted startup errors: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("KerminalHookProbeReady"),
            "hook probe did not finish (custom_enter={custom_enter})"
        );
    }
}

/// The Bash encoder must handle special directories as UTF8 bytes. Additionally, the new prompt
/// should only be displayed once after the directory information is reported. The installation
/// process is handled by PTY for verification. Its output is isolated here, to prevent the ability
/// frames from being mistaken for part of the prompt text.
///
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn bash_hook_reports_uri_encoded_directory() {
    use std::{fmt::Write, process::Command};

    let fixture = tempfile::tempdir().expect("create private cwd fixture");
    let directory = fixture.path().join("cwd 中文 #%");
    std::fs::create_dir(&directory).expect("create special-character cwd");
    // In macOS, the /var directory refers to a symbolic link to /private/var. The $PWD environment
    // variable in bash is derived from the getcwd() function. The expected value must be a physical
    // path; otherwise, the logical path may not match the URI reported by the hook.
    let directory = directory
        .canonicalize()
        .expect("canonicalize special-character cwd");
    let mut expected = String::from("\x1b]7;file://");
    for byte in directory.to_str().expect("UTF-8 fixture path").bytes() {
        if byte.is_ascii_alphanumeric() || b"/._~-".contains(&byte) {
            expected.push(char::from(byte));
        } else {
            write!(&mut expected, "%{byte:02X}").expect("write to String");
        }
    }
    expected.push_str("\x07\x1b]133;A\x07");
    let hook = include_str!("../src/shell_integration/scripts/bash.sh");
    let output = Command::new("bash")
        .args(["--noprofile", "--norc", "-c"])
        .arg(format!(
            "{{\n{hook}\n}} >/dev/null\n__kerminal_finish_prompt\n"
        ))
        .current_dir(&directory)
        .output()
        .expect("run isolated Bash hook");

    assert!(output.status.success(), "Bash hook failed");
    assert!(output.stderr.is_empty(), "Bash hook emitted errors");
    assert_eq!(output.stdout, expected.as_bytes());
}

/// If the user already has a DEBUG trap set, it cannot be overwritten. However, it is still necessary to report the OSC7 directory through PROMPT_COMMAND, and the original exit code should be retained.
///
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn bash_hook_falls_back_to_osc7_directory_reporting_when_debug_trap_exists() {
    use std::{fmt::Write, process::Command};

    let fixture = tempfile::tempdir().expect("create private Bash fallback cwd fixture");
    let directory = fixture.path().join("fallback dir");
    std::fs::create_dir(&directory).expect("create fallback directory");
    let directory = directory
        .canonicalize()
        .expect("canonicalize fallback directory");
    let mut expected_osc7 = String::from("\x1b]7;file://");
    for byte in directory.to_str().expect("UTF-8 fixture path").bytes() {
        if byte.is_ascii_alphanumeric() || b"/._~-".contains(&byte) {
            expected_osc7.push(char::from(byte));
        } else {
            write!(&mut expected_osc7, "%{byte:02X}").expect("write to String");
        }
    }
    expected_osc7.push('\x07');

    let hook = include_str!("../src/shell_integration/scripts/bash.sh");
    let output = Command::new("bash")
        .args(["--noprofile", "--norc", "-c"])
        .arg(format!(
            "trap 'user_debug_marker=1' DEBUG\n\
             PROMPT_COMMAND='user_seen_status=$?'\n\
             {{\n{hook}\n}} >/dev/null\n\
             (exit 42)\n\
             eval \"$PROMPT_COMMAND\"\n\
             final_status=$?\n\
             printf '|TRAP=%s|USER_STATUS=%s|FINAL_STATUS=%s' \"$(trap -p DEBUG)\" \"$user_seen_status\" \"$final_status\"\n"
        ))
        .current_dir(&directory)
        .output()
        .expect("run isolated Bash fallback hook");

    assert!(output.status.success(), "Bash fallback hook failed");
    assert!(
        output.stderr.is_empty(),
        "Bash fallback hook emitted stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    assert!(
        stdout.starts_with(&expected_osc7),
        "fallback PROMPT_COMMAND must still emit OSC 7: {stdout:?}"
    );
    assert!(
        !stdout.contains("\x1b]133;"),
        "fallback mode must not emit partial OSC 133 markers: {stdout:?}"
    );
    assert!(
        stdout.contains("user_debug_marker=1"),
        "existing user DEBUG trap must be preserved: {stdout:?}"
    );
    assert!(
        stdout.contains("|USER_STATUS=42|FINAL_STATUS=42"),
        "fallback PROMPT_COMMAND must preserve last command exit status: {stdout:?}"
    );
}

/// Cross-platform validation: When the Bash script detects that there is already a DEBUG trap in place, it still retains the OSC 7 downgrade option and does not overwrite the user-defined traps.
///
/// @author kongweiguang
#[test]
fn bash_hook_script_contains_osc7_fallback_when_osc133_is_unavailable() {
    let hook = include_str!("../src/shell_integration/scripts/bash.sh");
    assert!(hook.contains("__kerminal_can_install_osc133"));
    assert!(hook.contains("__kerminal_report_directory"));
    assert!(hook.contains(r"\e]7;file://%s\a"));
}

/// The user “Fish” can use “cd” during the printing process; the original output order remains
/// intact, and only the final directory is reported after the process is completed. New prompt
/// events should be marked as “A”, while those that involve mere redrawing should be marked as “B”.
/// Both types of events require the preservation of the user’s text content and the ending section
/// marked as “B”.
///
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn fish_hook_reports_directory_after_user_prompt_changes_it() {
    use std::{fmt::Write, io::ErrorKind, process::Command};

    let fixture = tempfile::tempdir().expect("create private Fish cwd fixture");
    let directory = fixture.path().join("prompt 中文 #%");
    std::fs::create_dir(&directory).expect("create prompt target directory");
    // By default, the CD utility for “fish” interprets symbolic links correctly. In macOS, the /var
    // directory is actually located at /private/var. It’s important to ensure that both the fixture
    // path and the expected path use physical paths, to avoid any inconsistencies with the logical
    // paths defined by PWD.
    let directory = directory
        .canonicalize()
        .expect("canonicalize prompt target directory");
    let mut rendered = String::from("user-before\nuser-after\x1b]7;file://");
    for byte in directory.to_str().expect("UTF-8 fixture path").bytes() {
        if byte.is_ascii_alphanumeric() || b"/._~-".contains(&byte) {
            rendered.push(char::from(byte));
        } else {
            write!(&mut rendered, "%{byte:02X}").expect("write to String");
        }
    }
    rendered.push_str("\x07\x1b]133;B\x07");
    let expected = format!("\x1b]133;A\x07{rendered}{rendered}");
    let hook = include_str!("../src/shell_integration/scripts/fish.fish");
    let output = Command::new("fish")
        .args(["--no-config", "-c"])
        .arg(format!(
            "function fish_prompt\n    printf 'user-before\\n'\n    builtin cd \"$KERMINAL_PROMPT_CWD\"; or exit 97\n    printf 'user-after'\nend\nbegin\n{hook}\nend >/dev/null\nemit fish_prompt\nfish_prompt\nfish_prompt\n"
        ))
        .env("KERMINAL_PROMPT_CWD", &directory)
        .current_dir(fixture.path())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            println!("SKIPPED: fish executable is unavailable on PATH");
            return;
        }
        Err(error) => panic!("run isolated Fish hook: {error}"),
    };

    assert!(output.status.success(), "Fish hook failed");
    assert!(output.stderr.is_empty(), "Fish hook emitted errors");
    assert_eq!(output.stdout, expected.as_bytes());
}
