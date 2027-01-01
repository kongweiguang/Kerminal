//! Use the platform-native shell to verify the PTY byte link, resize, exit, reconnect, and complete the cleanup.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
use kerminal_application::sessions::ShellCommandUnknownReason;
use kerminal_application::sessions::{
    CreateSessionRequest, PlainTextSnapshotRequest, SessionFilter, SessionService,
    ShellCommandOutcome, ShellCommandRequest,
};
use kerminal_domain::connections::RemoteShellDialect;
use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::{
    LocalSessionTarget, SessionLifecycle, SessionOwner, SessionTarget, TerminalSize,
};
use kerminal_infrastructure::local_pty::LocalPtySessionTransportFactory;
use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
use tokio::runtime::Handle;

/// Select the platform interaction shell option. For Windows systems, disable AutoRun to prevent the execution of startup scripts from the user’s registry during testing.
///
/// @author kongweiguang
fn local_shell() -> LocalSessionTarget {
    #[cfg(windows)]
    let (program, args) = ("cmd.exe", vec!["/D", "/Q"]);
    #[cfg(unix)]
    let (program, args) = ("/bin/sh", vec!["-i"]);

    LocalSessionTarget {
        program: OsString::from(program),
        args: args.into_iter().map(OsString::from).collect(),
        working_directory: None,
        environment: BTreeMap::new(),
    }
}

/// Create a separate, isolated local-PTY service for each test, to avoid interference from sharing session tables.
///
/// @author kongweiguang
fn service() -> Arc<dyn SessionService> {
    Arc::new(SessionManager::new(
        Arc::new(LocalPtySessionTransportFactory::new()),
        Handle::current(),
        SessionRuntimeConfig::default(),
    ))
}

/// Poll the bounded engine snapshot until a real output is marked or a failure is reported within a
/// limited time. After the interactive command is confirmed to be completed, wait for the terminal
/// text to display; the real PowerShell/PSReadLine output may be delayed compared to when the
/// command is completed. Therefore, the waiting time limit is set to 45 seconds. The assertion
/// content remains unchanged to avoid misinterpreting jitter in slow machines as a failure. The
/// timeout message includes the last snapshot output, allowing users to see the real output
/// directly when the CI fails (for example, Chinese characters might be displayed as `?`).
/// Additionally, the length of the message is limited to prevent the entire log from being
/// displayed on one screen.
///
/// @author kongweiguang
async fn wait_for_text(
    service: &dyn SessionService,
    session_id: SessionId,
    marker: &str,
) -> String {
    // The snapshot should still be readable after the timeout occurs. Therefore, it is stored outside of the timeout future. Only the text is retained, and the engine snapshot structure is not copied.
    let mut last_snapshot = String::new();
    let outcome = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let snapshot = service
                .plaintext_snapshot(
                    session_id.clone(),
                    PlainTextSnapshotRequest {
                        include_scrollback: true,
                        max_lines: 128,
                        max_bytes: Some(16 * 1024),
                    },
                )
                .await
                .expect("session snapshot");
            if snapshot.text.contains(marker) {
                return snapshot.text;
            }
            last_snapshot = snapshot.text;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    match outcome {
        Ok(text) => text,
        Err(_) => {
            // Extract the tail portion based on character boundaries. This prevents panics that may occur when multiple bytes of Chinese characters are split apart, thereby obscuring the true cause of the problem.
            let tail_start = last_snapshot
                .char_indices()
                .rev()
                .nth(1999)
                .map_or(0, |(index, _)| index);
            panic!(
                "terminal marker {marker:?} did not appear before deadline; last snapshot tail: {}",
                &last_snapshot[tail_start..]
            );
        }
    }
}

/// Read the offspring PID from the real terminal output within a limited time; the return value allows the caller to clean up the session before making an assertion.
///
/// @author kongweiguang
async fn wait_for_descendant_pid(
    service: &dyn SessionService,
    session_id: &SessionId,
) -> Option<u32> {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let snapshot = service
                .plaintext_snapshot(
                    session_id.clone(),
                    PlainTextSnapshotRequest {
                        include_scrollback: true,
                        max_lines: 128,
                        max_bytes: Some(16 * 1024),
                    },
                )
                .await
                .ok()?;
            let Some(marker) = snapshot.text.split("KERMINAL_DESCENDANT_PID=").nth(1) else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            let digits: String = marker
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            if let Ok(pid) = digits.parse() {
                return Some(pid);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .ok()
    .flatten()
}

/// It was checked that the specified sub-process is still enumerable by the system. The process passes the test only after it has completed exit.
///
/// @author kongweiguang
#[cfg(unix)]
fn process_is_running(pid: u32) -> bool {
    use std::process::Command;
    let pid = pid.to_string();
    let Ok(output) = Command::new("ps")
        .args(["-o", "stat=", "-p", pid.as_str()])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    !String::from_utf8_lossy(&output.stdout)
        .trim_start()
        .starts_with('Z')
}

/// After closing PTY, make sure that the derived processes of the shell also exit, rather than just reclaiming the direct child handles.
///
/// @author kongweiguang
#[cfg(unix)]
#[tokio::test]
async fn local_pty_close_terminates_descendant_process_group() {
    let service = service();
    let info = service.create(CreateSessionRequest {
        target: SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("sleep 60 & child=$!; printf 'KERMINAL_DESCENDANT_PID=%s\\n' \"$child\"; wait")],
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        owner: SessionOwner::Mcp,
        size: TerminalSize::new(80, 24, 0, 0).expect("valid grid"),
        initial_palette: None,
    }).await.expect("spawn shell with descendant");
    let child_pid = wait_for_descendant_pid(service.as_ref(), &info.session_id).await;
    service
        .close(info.session_id)
        .await
        .expect("close session process group");
    let Some(child_pid) = child_pid else {
        panic!("child PID was not emitted before close");
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        while process_is_running(child_pid) {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("PTY close terminated descendant process");
}

/// The ConPTY must terminate long-running child processes derived from the same Job Object using
/// PowerShell. The handle is held in order to prevent the PID from being reused. The detection
/// prevents the user profile from being disabled, and no window should be running during testing.
/// The test offspring should not interrupt the developer's desktop operations.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn conpty_close_terminates_descendant_process_job() {
    use std::process::Command;
    if Command::new("pwsh")
        .creation_flags(0x0800_0000)
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-Command")
        .arg("exit 0")
        .status()
        .is_err()
    {
        return;
    }
    let service = service();
    let script = "$child = Start-Process -WindowStyle Hidden -FilePath pwsh -ArgumentList @('-NoLogo','-NoProfile','-Command','Start-Sleep -Seconds 60') -PassThru; [Console]::WriteLine('KERMINAL_DESCENDANT_PID=' + $child.Id); Start-Sleep -Seconds 60";
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("pwsh"),
                args: vec![
                    OsString::from("-NoLogo"),
                    OsString::from("-NoProfile"),
                    OsString::from("-Command"),
                    OsString::from(script),
                ],
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(100, 30, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .expect("spawn PowerShell with descendant");
    let child_pid = wait_for_descendant_pid(service.as_ref(), &info.session_id).await;
    let child_handle = child_pid.map(open_native_child_handle);
    service
        .close(info.session_id)
        .await
        .expect("close ConPTY job");
    let Some(_child_pid) = child_pid else {
        panic!("child PID was not emitted before close");
    };
    let child_handle = child_handle
        .expect("child PID was emitted before close")
        .expect("open descendant process handle before closing ConPTY");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let exited = wait_for_native_exit_code(&child_handle, deadline)
        .await
        .expect("observe descendant process handle after ConPTY close");
    assert!(
        exited.is_some(),
        "ConPTY close terminated descendant process"
    );
}

/// Actually launching the shell, writing commands, reading PTY output, adjusting the size of the window, and waiting for the child process to clean up its resources.
///
/// @author kongweiguang
#[tokio::test]
async fn local_pty_create_write_read_resize_close() {
    let service = service();
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(local_shell()),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(80, 24, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .expect("spawn real local PTY");
    assert!(
        service
            .runtime_metadata(info.session_id.clone())
            .await
            .expect("runtime metadata")
            .process_id
            .is_some()
    );

    #[cfg(windows)]
    let command = b"echo KERMINAL_PTY_LIFECYCLE_PROBE\r".to_vec();
    #[cfg(unix)]
    let command = b"echo KERMINAL_PTY_LIFECYCLE_PROBE\r".to_vec();
    service
        .write(info.session_id.clone(), command)
        .await
        .expect("write shell input");
    let output = wait_for_text(
        service.as_ref(),
        info.session_id.clone(),
        "KERMINAL_PTY_LIFECYCLE_PROBE",
    )
    .await;
    assert!(output.contains("KERMINAL_PTY_LIFECYCLE_PROBE"));

    let resized = TerminalSize::new(100, 30, 1000, 600).expect("valid resized grid");
    service
        .resize(info.session_id.clone(), resized)
        .await
        .expect("resize native PTY");
    let sessions = service
        .list(SessionFilter::default())
        .await
        .expect("list sessions");
    assert_eq!(sessions[0].size, resized);

    tokio::time::timeout(
        Duration::from_secs(4),
        service.close(info.session_id.clone()),
    )
    .await
    .expect("close releases PTY master and joins its workers before the test deadline")
    .expect("kill and reap child and PTY workers");
    assert!(
        service
            .list(SessionFilter::default())
            .await
            .expect("list after close")
            .is_empty()
    );
    service
        .close_all()
        .await
        .expect("shutdown has no remaining session");
}

/// Wait for the actual OSC prompt to be ready before executing managed commands. Instead of directly injecting parser events through testing mechanisms.
///
/// @author kongweiguang
async fn wait_for_shell_prompt(service: &dyn SessionService, session_id: &SessionId) {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let metadata = service
                .runtime_metadata(session_id.clone())
                .await
                .expect("runtime metadata");
            if metadata.shell_integration_observed && metadata.prompt_ready {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("real shell integration prompt arrived");
}

/// By comparing the PATH values of the actual PTY comparison subprocesses, and recording the PowerShell startup credentials; only sensitive numerical values and boolean values are retained in the diagnostic results.
///
/// @author kongweiguang
#[cfg(windows)]
async fn assert_pwsh_path_matches_expected(environment: BTreeMap<OsString, OsString>) {
    let service = service();
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("pwsh"),
                args: vec![OsString::from("-NoLogo"), OsString::from("-NoProfile")],
                working_directory: None,
                environment,
            }),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(100, 30, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .unwrap_or_else(|error| {
            let mut source = std::error::Error::source(&error);
            let mut io_diagnostic = None;
            while let Some(cause) = source {
                if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
                    io_diagnostic = Some((io_error.kind(), io_error.raw_os_error()));
                    break;
                }
                source = cause.source();
            }
            let (kind, raw_os_error) = io_diagnostic
                .map(|(kind, raw_os_error)| (Some(kind), raw_os_error))
                .unwrap_or((None, None));
            panic!("start PowerShell PATH probe (io_kind={kind:?}, raw_os_error={raw_os_error:?})");
        });
    wait_for_shell_prompt(service.as_ref(), &info.session_id).await;

    let outcome = service
        .execute_shell_command(
            ShellCommandRequest {
                session_id: info.session_id.clone(),
                expected_ui_binding: None,
                command_id: "powershell-path-check".into(),
                command: powershell_path_probe_command(),
                timeout: Duration::from_secs(10),
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    let observation = wait_for_path_probe_result(service.as_ref(), info.session_id.clone()).await;
    service
        .close(info.session_id)
        .await
        .expect("close PowerShell PATH probe");

    assert!(matches!(
        outcome,
        Ok(ShellCommandOutcome::Finished {
            ref command_id,
            exit_code: 0,
        }) if command_id == "powershell-path-check"
    ));
    assert!(
        matches!(observation, PathProbeObservation::MatchTokenObserved { .. }),
        "PowerShell PATH probe result: {observation:?}"
    );
}

/// Calculate the complete expected PATH according to the PowerShell official startup rules, while
/// maintaining the original configuration’s prefix “PSHOME”. The Store/MSIX version places the
/// application execution directory at the beginning of the PATH. Here, only the elements specific
/// to PowerShell are removed for comparison purposes. Both sections retain their original case,
/// preventing misinterpretation of path normalization as an environmental difference. The version
/// fields include Major, Minor, Patch/Build, and Revision/Sentinels. No path contents are
/// displayed. Each section is separated into separate lines, avoiding issues with CSV files that
/// may be broken due to limited width constraints.
///
/// @author kongweiguang
#[cfg(windows)]
fn powershell_path_probe_command() -> String {
    r#"
$configuredPath = [string]$env:KERMINAL_TEST_EXPECTED_PATH
$r = [string][Environment]::GetEnvironmentVariable('PATH', 'Process')
$p = [string]$env:PATH
$processBasename = [IO.Path]::GetFileName([Environment]::ProcessPath)
$processIsPwsh = [string]::Equals($processBasename, 'pwsh.exe', [StringComparison]::OrdinalIgnoreCase)
$psHome = [string]$PSHOME
$psHomePrefix = $psHome + [IO.Path]::PathSeparator
$configuredPathHasPsHomePrefix = $configuredPath.StartsWith($psHomePrefix, [StringComparison]::Ordinal)
$trimChars = [char[]]@('\', '/')
$e = $configuredPath
$processPath = [string][Environment]::ProcessPath
$packagedRoot = [IO.Path]::Combine($env:ProgramFiles, 'WindowsApps') + [IO.Path]::DirectorySeparatorChar
$isPackagedPwsh = $processIsPwsh -and $processPath.StartsWith($packagedRoot, [StringComparison]::OrdinalIgnoreCase)
if ($isPackagedPwsh) {
    $aliasRoot = [IO.Path]::Combine($env:LOCALAPPDATA, 'Microsoft\WindowsApps') + [IO.Path]::DirectorySeparatorChar
    $aliasBasenamePrefix = 'Microsoft.PowerShell_'
    function Test-PowerShellOwnedSegment([string]$segment) {
        $trimmed = $segment.TrimEnd($trimChars)
        if ([string]::Equals($trimmed, $psHome.TrimEnd($trimChars), [StringComparison]::OrdinalIgnoreCase)) { return $true }
        return $trimmed.StartsWith($aliasRoot, [StringComparison]::OrdinalIgnoreCase) -and
            [IO.Path]::GetFileName($trimmed).StartsWith($aliasBasenamePrefix, [StringComparison]::OrdinalIgnoreCase)
    }
    function Get-InheritedPath([string]$value) {
        $segments = $value.Split([char[]]@(';'))
        $index = 0
        while (($index -lt $segments.Length) -and (Test-PowerShellOwnedSegment $segments[$index])) { $index++ }
        if ($index -ge $segments.Length) { return '' }
        return ($segments[$index..($segments.Length - 1)] -join ';')
    }
    $e = Get-InheritedPath $e
    $r = Get-InheritedPath $r
    $p = Get-InheritedPath $p
} elseif ($processIsPwsh -and -not $configuredPathHasPsHomePrefix) {
    $e = $psHomePrefix + $configuredPath
}
$ep = $e.Split([char[]]@(';'))
$rp = $r.Split([char[]]@(';'))
$pp = $p.Split([char[]]@(';'))
$n = [Math]::Min($ep.Length, $rp.Length)
$pre = 0
while (($pre -lt $n) -and ([string]::Equals($ep[$pre], $rp[$pre], [StringComparison]::OrdinalIgnoreCase))) { $pre++ }
$suf = 0
while (($suf -lt $n) -and ([string]::Equals($ep[$ep.Length - 1 - $suf], $rp[$rp.Length - 1 - $suf], [StringComparison]::OrdinalIgnoreCase))) { $suf++ }
$first = 0
for ($i = 0; $i -lt $n; $i++) { if (-not [string]::Equals($ep[$i], $rp[$i], [StringComparison]::OrdinalIgnoreCase)) { $first = $i + 1; break } }
$el = -1
$rl = -1
if ($first -gt 0) { $el = $ep[$first - 1].Length; $rl = $rp[$first - 1].Length }
$er = [string]::Equals($e, $r, [StringComparison]::Ordinal)
$rpEq = [string]::Equals($r, $p, [StringComparison]::Ordinal)
$erCi = [string]::Equals($e, $r, [StringComparison]::OrdinalIgnoreCase)
$firstSegment = if ($rp.Length -gt 0) { [string]$rp[0] } else { '' }
$firstMatchesPsHome = [string]::Equals($firstSegment.TrimEnd($trimChars), $psHome.TrimEnd($trimChars), [StringComparison]::OrdinalIgnoreCase)
$dotnetStoreSegment = [IO.Path]::DirectorySeparatorChar + '.store' + [IO.Path]::DirectorySeparatorChar + 'powershell' + [IO.Path]::DirectorySeparatorChar
$psHomeIsDotnetTool = $psHome.IndexOf($dotnetStoreSegment, [StringComparison]::Ordinal) -gt 0
$version = $PSVersionTable.PSVersion
$versionPatchProperty = $version.PSObject.Properties['Patch']
$versionBuildProperty = $version.PSObject.Properties['Build']
$versionRevisionProperty = $version.PSObject.Properties['Revision']
$versionPatchOrBuild = -1
if ($null -ne $versionPatchProperty) {
    $versionPatchOrBuild = [int]$versionPatchProperty.Value
} elseif ($null -ne $versionBuildProperty) {
    $versionPatchOrBuild = [int]$versionBuildProperty.Value
}
$versionRevisionOrSentinel = -1
if ($null -ne $versionRevisionProperty) {
    $versionRevisionOrSentinel = [int]$versionRevisionProperty.Value
}
$diagnosticA = @(
    $e.Length, $r.Length, $p.Length, $ep.Length, $rp.Length, $pp.Length
) -join ','
$diagnosticB = @(
    [int]$er, [int]$rpEq, [int]$erCi, $pre, $suf, $first, $el, $rl
) -join ','
$diagnosticC = @(
    [int]$processIsPwsh, [int]$firstMatchesPsHome, [int]$configuredPathHasPsHomePrefix, [int]$psHomeIsDotnetTool,
    $version.Major, $version.Minor, $versionPatchOrBuild, $versionRevisionOrSentinel
) -join ','
[Console]::WriteLine(('KERMINAL_' + 'PATH_DIAG_A:' + $diagnosticA))
[Console]::WriteLine(('KERMINAL_' + 'PATH_DIAG_B:' + $diagnosticB))
[Console]::WriteLine(('KERMINAL_' + 'PATH_DIAG_C:' + $diagnosticC))
$ok = 'KERMINAL_PATH_' + 'CHECK_OK'
$bad = 'KERMINAL_PATH_' + 'CHECK_MISMATCH'
if ($er -and $rpEq) { [Console]::WriteLine($ok) } else { [Console]::WriteLine($bad) }
"#
    .trim()
    .to_owned()
}

/// Only rows that exactly match the fixed token will be considered as valid results. This prevents any command output, prefixes, or other text from affecting the result classification.
///
/// The diagnostic output only retains information such as the length of the environment string, the number of segments, and the results of segment boundary comparisons. No content of the PATH environment variable is returned or printed. Short diagnostic lines are arranged horizontally to avoid creating excessive line breaks in the PTY format.
///
/// @author kongweiguang
#[cfg(windows)]
async fn wait_for_path_probe_result(
    service: &dyn SessionService,
    session_id: SessionId,
) -> PathProbeObservation {
    const MATCH_TOKEN: &str = "KERMINAL_PATH_CHECK_OK";
    const MISMATCH_TOKEN: &str = "KERMINAL_PATH_CHECK_MISMATCH";

    let mut observed_snapshot_bytes = 0;
    let mut observed_diagnostics = None;
    let mut observed_diagnostic_rows = PathDiagnosticParseReport::default();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let snapshot = service
                .plaintext_snapshot(
                    session_id.clone(),
                    PlainTextSnapshotRequest {
                        include_scrollback: true,
                        max_lines: 128,
                        max_bytes: Some(16 * 1024),
                    },
                )
                .await
                .expect("PATH probe session snapshot");
            observed_snapshot_bytes = snapshot.text.len();
            observed_diagnostics = path_environment_diagnostics(&snapshot.text);
            observed_diagnostic_rows = path_diagnostic_parse_report(&snapshot.text);
            let matched = snapshot.text.lines().any(|line| line.trim() == MATCH_TOKEN);
            let mismatched = snapshot
                .text
                .lines()
                .any(|line| line.trim() == MISMATCH_TOKEN);
            match (matched, mismatched) {
                (true, false) => {
                    return PathProbeObservation::MatchTokenObserved {
                        snapshot_bytes: observed_snapshot_bytes,
                        diagnostics: observed_diagnostics,
                        diagnostic_rows: observed_diagnostic_rows,
                    };
                }
                (false, true) => {
                    return PathProbeObservation::MismatchTokenObserved {
                        snapshot_bytes: observed_snapshot_bytes,
                        diagnostics: observed_diagnostics,
                        diagnostic_rows: observed_diagnostic_rows,
                    };
                }
                (true, true) => {
                    return PathProbeObservation::BothTokensObserved {
                        snapshot_bytes: observed_snapshot_bytes,
                        diagnostics: observed_diagnostics,
                        diagnostic_rows: observed_diagnostic_rows,
                    };
                }
                (false, false) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap_or(PathProbeObservation::TimedOut {
        snapshot_bytes: observed_snapshot_bytes,
        diagnostics: observed_diagnostics,
        diagnostic_rows: observed_diagnostic_rows,
    })
}

/// Only the length, number of segments, boolean comparisons, and standardized version numbers in the three independent diagnostic lines are parsed. Any path field values are not accepted or returned.
///
/// @author kongweiguang
#[cfg(windows)]
fn path_environment_diagnostics(text: &str) -> Option<PathEnvironmentDiagnostics> {
    let mut values = Vec::with_capacity(22);
    values.extend(parse_path_diagnostic_line(
        text,
        "KERMINAL_PATH_DIAG_A:",
        6,
    )?);
    values.extend(parse_path_diagnostic_line(
        text,
        "KERMINAL_PATH_DIAG_B:",
        8,
    )?);
    values.extend(parse_path_diagnostic_line(
        text,
        "KERMINAL_PATH_DIAG_C:",
        8,
    )?);
    if values.len() != 22
        || values[6..9].iter().any(|value| !matches!(value, 0 | 1))
        || values[14..18].iter().any(|value| !matches!(value, 0 | 1))
    {
        return None;
    }

    Some(PathEnvironmentDiagnostics {
        expected_chars: usize::try_from(values[0]).ok()?,
        process_chars: usize::try_from(values[1]).ok()?,
        provider_chars: usize::try_from(values[2]).ok()?,
        expected_segments: usize::try_from(values[3]).ok()?,
        process_segments: usize::try_from(values[4]).ok()?,
        provider_segments: usize::try_from(values[5]).ok()?,
        expected_process_exact: values[6] == 1,
        process_provider_exact: values[7] == 1,
        expected_process_ignore_case: values[8] == 1,
        common_prefix_segments: usize::try_from(values[9]).ok()?,
        common_suffix_segments: usize::try_from(values[10]).ok()?,
        first_differing_segment: usize::try_from(values[11])
            .ok()
            .and_then(|value| value.checked_sub(1)),
        expected_differing_segment_chars: usize::try_from(values[12]).ok(),
        process_differing_segment_chars: usize::try_from(values[13]).ok(),
        process_basename_is_pwsh: values[14] == 1,
        first_segment_matches_pshome: values[15] == 1,
        configured_path_has_pshome_prefix: values[16] == 1,
        pshome_uses_dotnet_tool_layout: values[17] == 1,
        powershell_version_components: [values[18], values[19], values[20], values[21]],
    })
}

/// Only one complete diagnostic record was found. Invalid records, duplicate entries, and any records without numerical suffixes were discarded.
///
/// @author kongweiguang
#[cfg(windows)]
fn parse_path_diagnostic_line(
    text: &str,
    marker: &str,
    expected_fields: usize,
) -> Option<Vec<i64>> {
    let mut matching_lines = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix(marker));
    let value = matching_lines.next()?;
    if matching_lines.next().is_some() {
        return None;
    }

    let values = value
        .split(',')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (values.len() == expected_fields).then_some(values)
}

/// Only counts the occurrence of the three fixed markers, the shape of each line, and the character categories. It fails to locate the exact location of the malicious code, but does not reveal any sensitive information about the actual content of the terminal.
///
/// @author kongweiguang
#[cfg(windows)]
fn path_diagnostic_parse_report(text: &str) -> PathDiagnosticParseReport {
    PathDiagnosticParseReport {
        a: path_diagnostic_marker_report(text, "KERMINAL_PATH_DIAG_A:", 6),
        b: path_diagnostic_marker_report(text, "KERMINAL_PATH_DIAG_B:", 8),
        c: path_diagnostic_marker_report(text, "KERMINAL_PATH_DIAG_C:", 8),
    }
}

/// Summarize the safety shape metrics for individual fixed markers. Characters can only be categorized as numbers, separators, blanks, or other categories.
///
/// @author kongweiguang
#[cfg(windows)]
fn path_diagnostic_marker_report(
    text: &str,
    marker: &str,
    expected_fields: usize,
) -> PathDiagnosticMarkerReport {
    let mut report = PathDiagnosticMarkerReport {
        marker_occurrences: text.matches(marker).count(),
        ..PathDiagnosticMarkerReport::default()
    };

    for line in text.lines() {
        let line = line.trim();
        let Some(payload) = line.strip_prefix(marker) else {
            continue;
        };
        let fields = payload.split(',');
        let mut field_count = 0;
        let mut numeric_payload = true;
        for (field_index, field) in fields.enumerate() {
            field_count += 1;
            if field.parse::<i64>().is_err() {
                numeric_payload = false;
                if field_index < u16::BITS as usize {
                    report.non_numeric_field_mask |= 1_u16 << field_index;
                    if field.is_empty() {
                        report.empty_field_mask |= 1_u16 << field_index;
                    }
                }
            }
        }

        report.marker_prefixed_lines += 1;
        report.line_lengths_chars = report.line_lengths_chars.max(line.chars().count());
        report.payload_lengths_bytes = report.payload_lengths_bytes.max(payload.len());
        report.first_field_count.get_or_insert(field_count);
        report.last_field_count = Some(field_count);
        report.numeric_payload_lines += if numeric_payload { 1 } else { 0 };
        report.expected_shape_lines += if numeric_payload && field_count == expected_fields {
            1
        } else {
            0
        };
        report.payload_character_classes |= payload.chars().fold(0, |classes, character| {
            classes
                | match character {
                    '0'..='9' => 1 << 0,
                    ',' => 1 << 1,
                    '+' | '-' => 1 << 2,
                    value if value.is_ascii_whitespace() => 1 << 3,
                    value if value.is_ascii_control() => 1 << 4,
                    value if value.is_ascii() => 1 << 5,
                    _ => 1 << 6,
                }
        });
    }

    report
}

/// Only save the summary of the PowerShell environment without path content, to help identify the differences for failed assertions.
///
/// @author kongweiguang
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PathEnvironmentDiagnostics {
    expected_chars: usize,
    process_chars: usize,
    provider_chars: usize,
    expected_segments: usize,
    process_segments: usize,
    provider_segments: usize,
    expected_process_exact: bool,
    process_provider_exact: bool,
    expected_process_ignore_case: bool,
    common_prefix_segments: usize,
    common_suffix_segments: usize,
    first_differing_segment: Option<usize>,
    expected_differing_segment_chars: Option<usize>,
    process_differing_segment_chars: Option<usize>,
    process_basename_is_pwsh: bool,
    first_segment_matches_pshome: bool,
    /// Records whether the PATH environment variable passed before PowerShell starts includes a precise PSHOME prefix.
    configured_path_has_pshome_prefix: bool,
    pshome_uses_dotnet_tool_layout: bool,
    /// The order is Major, Minor, Patch/Build, Revision. Properties that are missing are represented by -1.
    powershell_version_components: [i64; 4],
}

/// The security record fixes the count, length, field format, and character types of the diagnostic lines. It does not include any line text or environmental values.
///
/// @author kongweiguang
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PathDiagnosticMarkerReport {
    marker_occurrences: usize,
    marker_prefixed_lines: usize,
    numeric_payload_lines: usize,
    expected_shape_lines: usize,
    /// Position i indicates that the i-th comma-separated field cannot be parsed as an integer.
    non_numeric_field_mask: u16,
    /// If the i-th field is marked as empty, it means that there is no such field.
    empty_field_mask: u16,
    line_lengths_chars: usize,
    payload_lengths_bytes: usize,
    first_field_count: Option<usize>,
    last_field_count: Option<usize>,
    /// Bits 0–6 represent the following characters in order: digit, comma, positive or negative sign, space, control character, other ASCII characters, and non-ASCII characters.
    payload_character_classes: u8,
}

/// There are three reports regarding the security analysis of fixed diagnostic markers. These reports are only included in those cases where testing failed.
///
/// @author kongweiguang
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PathDiagnosticParseReport {
    a: PathDiagnosticMarkerReport,
    b: PathDiagnosticMarkerReport,
    c: PathDiagnosticMarkerReport,
}

/// Only the fixed receipt categories and snapshot length related to the PATH probe are exposed, to avoid including machine paths in the diagnosis.
///
/// @author kongweiguang
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathProbeObservation {
    MatchTokenObserved {
        snapshot_bytes: usize,
        diagnostics: Option<PathEnvironmentDiagnostics>,
        diagnostic_rows: PathDiagnosticParseReport,
    },
    MismatchTokenObserved {
        snapshot_bytes: usize,
        diagnostics: Option<PathEnvironmentDiagnostics>,
        diagnostic_rows: PathDiagnosticParseReport,
    },
    BothTokensObserved {
        snapshot_bytes: usize,
        diagnostics: Option<PathEnvironmentDiagnostics>,
        diagnostic_rows: PathDiagnosticParseReport,
    },
    TimedOut {
        snapshot_bytes: usize,
        diagnostics: Option<PathEnvironmentDiagnostics>,
        diagnostic_rows: PathDiagnosticParseReport,
    },
}

/// Verifies the default startup hook, multi-line scripts, variables, and the ability to maintain
/// the current working directory across steps using the real PowerShell PTY. If the startup fails,
/// only the type of system error and the error code will be displayed, ensuring that commands and
/// path-related information are not recorded in the test logs. The test also ensures that the
/// user’s profile is disabled, and no windows are opened during the test. Additionally, any
/// interruptions to the developer’s desktop operations are prevented.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn powershell_integration_runs_multiline_script_in_current_shell() {
    use std::process::Command;
    if Command::new("pwsh")
        .creation_flags(0x0800_0000)
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-Command")
        .arg("exit 0")
        .status()
        .is_err()
    {
        return;
    }

    let service = service();
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("pwsh"),
                args: vec![OsString::from("-NoLogo"), OsString::from("-NoProfile")],
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(100, 30, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .unwrap_or_else(|error| {
            let mut source = std::error::Error::source(&error);
            let mut io_diagnostic = None;
            while let Some(cause) = source {
                if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
                    io_diagnostic = Some((io_error.kind(), io_error.raw_os_error()));
                    break;
                }
                source = cause.source();
            }
            let (kind, raw_os_error) = io_diagnostic
                .map(|(kind, raw_os_error)| (Some(kind), raw_os_error))
                .unwrap_or((None, None));
            panic!(
                "start interactive PowerShell with hook (io_kind={kind:?}, raw_os_error={raw_os_error:?})"
            );
        });
    wait_for_shell_prompt(service.as_ref(), &info.session_id).await;
    let metadata = service
        .runtime_metadata(info.session_id.clone())
        .await
        .expect("PowerShell runtime metadata");
    assert!(metadata.shell_integration_enabled);
    assert_eq!(metadata.shell_dialect, RemoteShellDialect::PowerShell);

    // The console code page of the CI runner may not be UTF-8. [Console]::WriteLine will display
    // Chinese characters as `?`, resulting in the assertion never matching. In a real PowerShell
    // session, the console and pipeline output encoding are explicitly set, and the assertion still
    // verifies the actual output.
    let first = service.execute_shell_command(ShellCommandRequest {
        session_id: info.session_id.clone(),
        expected_ui_binding: None,
        command_id: "powershell-multiline-1".into(),
        command: "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new()\n$OutputEncoding = [System.Text.UTF8Encoding]::new()\n$global:KerminalWorkflowValue = 'first ''quoted'' 世界'\nSet-Location -LiteralPath $env:TEMP\n[Console]::WriteLine(\"MULTILINE_FIRST:$global:KerminalWorkflowValue\")".into(),
        timeout: Duration::from_secs(20),
    }, tokio_util::sync::CancellationToken::new()).await.expect("execute first workflow step");
    assert_eq!(
        first,
        ShellCommandOutcome::Finished {
            command_id: "powershell-multiline-1".into(),
            exit_code: 0
        }
    );
    wait_for_text(
        service.as_ref(),
        info.session_id.clone(),
        "MULTILINE_FIRST:first 'quoted' 世界",
    )
    .await;

    let second = service.execute_shell_command(ShellCommandRequest {
        session_id: info.session_id.clone(),
        expected_ui_binding: None,
        command_id: "powershell-multiline-2".into(),
        command: "[Console]::WriteLine(\"MULTILINE_SECOND:$global:KerminalWorkflowValue\")\n[Console]::WriteLine(\"PERSISTED_CWD:$((Get-Location).Path)\")".into(),
        timeout: Duration::from_secs(20),
    }, tokio_util::sync::CancellationToken::new()).await.expect("execute second workflow step");
    assert_eq!(
        second,
        ShellCommandOutcome::Finished {
            command_id: "powershell-multiline-2".into(),
            exit_code: 0
        }
    );
    let output = wait_for_text(service.as_ref(), info.session_id.clone(), "PERSISTED_CWD:").await;
    assert!(output.contains("MULTILINE_SECOND:first 'quoted' 世界"));
    assert!(output.contains("PERSISTED_CWD:"));
    service
        .close(info.session_id)
        .await
        .expect("close PowerShell process tree");
}

/// Explicitly use the Store application alias instead of using another pwsh in the test process
/// PATH, thereby overriding the actual default startup path of the Profile. If the Store is not
/// installed, it will be explicitly skipped; if it is installed but cannot be added to the managed
/// process tree, it must fail, and no other shell can be used instead. After interactive execution,
/// hold onto the handle of the actual child process, then close the session to confirm exit,
/// avoiding the situation where the system can be started but cannot be shut down properly.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn powershell_store_alias_opens_managed_interactive_session() {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
        eprintln!("SKIP: LOCALAPPDATA is unavailable");
        return;
    };
    let alias = std::path::PathBuf::from(local_app_data).join("Microsoft/WindowsApps/pwsh.exe");
    if !alias.exists() {
        eprintln!("SKIP: Store PowerShell alias is not installed");
        return;
    }
    let service = service();
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: alias.into_os_string(),
                args: vec![OsString::from("-NoLogo"), OsString::from("-NoProfile")],
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(80, 24, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .unwrap_or_else(|error| {
            let mut source = std::error::Error::source(&error);
            let mut code = None;
            let mut stages = Vec::new();
            while let Some(cause) = source {
                stages.push(cause.to_string());
                if let Some(error) = cause.downcast_ref::<std::io::Error>() {
                    code = error.raw_os_error();
                }
                source = cause.source();
            }
            panic!("Store PowerShell must start in managed ConPTY (os_error={code:?}, stages={stages:?})");
        });
    wait_for_shell_prompt(service.as_ref(), &info.session_id).await;
    let process_id = service
        .runtime_metadata(info.session_id.clone())
        .await
        .expect("Store PowerShell metadata")
        .process_id
        .expect("Store PowerShell exposes its actual process ID");
    let process_handle = open_native_child_handle(process_id)
        .expect("retain the real Store PowerShell handle before closing");
    let outcome = service
        .execute_shell_command(
            ShellCommandRequest {
                session_id: info.session_id.clone(),
                expected_ui_binding: None,
                command_id: "store-alias-smoke".into(),
                command: "[Console]::WriteLine('STORE_ALIAS_READY')".into(),
                timeout: Duration::from_secs(20),
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    service
        .close(info.session_id)
        .await
        .expect("close Store PowerShell");
    let exited = wait_for_native_exit_code(
        &process_handle,
        tokio::time::Instant::now() + Duration::from_secs(3),
    )
    .await
    .expect("observe Store PowerShell exit by its retained handle");
    assert!(
        exited.is_some(),
        "closing the session reaps Store PowerShell"
    );
    assert_eq!(
        outcome.expect("execute command in Store PowerShell"),
        ShellCommandOutcome::Finished {
            command_id: "store-alias-smoke".into(),
            exit_code: 0,
        }
    );
}

/// When verification is performed without using the target PATH, the provider's PATH value is
/// inherited as is. In PowerShell, only the PSHOME environment variable is prepended to the
/// command. The detection should not interfere with the developer’s desktop operations, and no
/// windows should be displayed during the testing process.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn powershell_bare_program_inherits_parent_path() {
    use std::process::Command;
    if Command::new("pwsh")
        .creation_flags(0x0800_0000)
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-Command")
        .arg("exit 0")
        .status()
        .is_err()
    {
        return;
    }
    let Some(parent_path) = std::env::var_os("PATH") else {
        return;
    };
    let mut environment = BTreeMap::new();
    environment.insert(OsString::from("KERMINAL_TEST_EXPECTED_PATH"), parent_path);
    assert_pwsh_path_matches_expected(environment).await;
}

/// It verifies that the path, in both uppercase and lowercase forms, actually overwrites the
/// inherited value. Only then will the PSHOME rule of PowerShell be applied. The availability test
/// must run without any interruptions, and no other processes should interfere with the developer’s
/// desktop operations during the test.
///
/// The sentinel directory is only added in the session environment. The profile of the disabled user is detected, but the global PATH of the test process is not modified.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn powershell_target_path_overlay_wins_case_insensitively() {
    use std::process::Command;
    if Command::new("pwsh")
        .creation_flags(0x0800_0000)
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-Command")
        .arg("exit 0")
        .status()
        .is_err()
    {
        return;
    }
    let Some(parent_path) = std::env::var_os("PATH") else {
        return;
    };
    let mut path_entries: Vec<_> = std::env::split_paths(&parent_path).collect();
    path_entries.push(std::env::temp_dir().join(format!(
        "kerminal-path-overlay-sentinel-{}",
        std::process::id()
    )));
    let target_path = std::env::join_paths(path_entries).expect("build isolated target PATH");

    let mut environment = BTreeMap::new();
    environment.insert(OsString::from("Path"), target_path.clone());
    environment.insert(OsString::from("KERMINAL_TEST_EXPECTED_PATH"), target_path);
    assert_pwsh_path_matches_expected(environment).await;
}

/// When the OSC hook is not installed or not observed, the explicit return capability is
/// insufficient, and a pseudo-completed state cannot be generated based on successful writes. The
/// detection and command targets disable the user profile; the detection process runs without a
/// window, so no user startup scripts are used to create side effects.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn powershell_startup_with_command_mode_does_not_claim_integration() {
    use std::process::Command;
    if Command::new("pwsh")
        .creation_flags(0x0800_0000)
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-Command")
        .arg("exit 0")
        .status()
        .is_err()
    {
        return;
    }
    let service = service();
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("pwsh"),
                args: vec![
                    OsString::from("-NoProfile"),
                    OsString::from("-Command"),
                    OsString::from("exit 0"),
                ],
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(80, 24, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .expect("start explicit one-shot command target");
    let result = service
        .execute_shell_command(
            ShellCommandRequest {
                session_id: info.session_id.clone(),
                expected_ui_binding: None,
                command_id: "unsupported-shell-integration".into(),
                command: "Write-Output should-not-run".into(),
                timeout: Duration::from_secs(1),
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(
        result.is_err()
            | matches!(
                result,
                Ok(ShellCommandOutcome::Unknown {
                    reason: ShellCommandUnknownReason::Disconnected,
                    ..
                })
            )
    );
    service
        .close(info.session_id)
        .await
        .expect("close one-shot process session");
}

/// It has been confirmed that the encoder used in Fish dialect can execute multiple lines of script in the current interactive shell, while maintaining the state of execution. This functionality is supported by the real Fish PTY environment.
///
/// @author kongweiguang
#[cfg(unix)]
#[tokio::test]
async fn fish_integration_runs_multiline_script_in_current_shell() {
    use std::process::Command;
    if Command::new("fish").arg("--version").status().is_err() {
        return;
    }

    let service = service();
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("fish"),
                args: vec![OsString::from("-i")],
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(100, 30, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .expect("start interactive Fish with hook");
    wait_for_shell_prompt(service.as_ref(), &info.session_id).await;
    let metadata = service
        .runtime_metadata(info.session_id.clone())
        .await
        .expect("Fish runtime metadata");
    assert!(metadata.shell_integration_enabled);
    assert_eq!(metadata.shell_dialect, RemoteShellDialect::Fish);

    let first = service.execute_shell_command(ShellCommandRequest {
        session_id: info.session_id.clone(),
        expected_ui_binding: None,
        command_id: "fish-multiline-1".into(),
        command: "set -g KerminalWorkflowValue 'first \\'quoted\\' 世界'\ncd \"$TMPDIR\"\nprintf 'FISH_FIRST:%s\\n' \"$KerminalWorkflowValue\"".into(),
        timeout: Duration::from_secs(20),
    }, tokio_util::sync::CancellationToken::new()).await.expect("execute first Fish workflow step");
    assert_eq!(
        first,
        ShellCommandOutcome::Finished {
            command_id: "fish-multiline-1".into(),
            exit_code: 0
        }
    );
    wait_for_text(
        service.as_ref(),
        info.session_id.clone(),
        "FISH_FIRST:first 'quoted' 世界",
    )
    .await;

    let second = service.execute_shell_command(ShellCommandRequest {
        session_id: info.session_id.clone(),
        expected_ui_binding: None,
        command_id: "fish-multiline-2".into(),
        command: "printf 'FISH_SECOND:%s\\n' \"$KerminalWorkflowValue\"\nprintf 'FISH_CWD:%s\\n' \"$PWD\"".into(),
        timeout: Duration::from_secs(20),
    }, tokio_util::sync::CancellationToken::new()).await.expect("execute second Fish workflow step");
    assert_eq!(
        second,
        ShellCommandOutcome::Finished {
            command_id: "fish-multiline-2".into(),
            exit_code: 0
        }
    );
    let output = wait_for_text(service.as_ref(), info.session_id.clone(), "FISH_CWD:").await;
    assert!(output.contains("FISH_SECOND:first 'quoted' 世界"));
    service
        .close(info.session_id)
        .await
        .expect("close Fish process tree");
}

/// Verify that the same watch receiver can be reconnected after exiting, and that events continue to occur, while the content of the old screen does not get transferred to the new VT generation.
///
/// @author kongweiguang
#[tokio::test]
async fn reconnect_preserves_session_watch_and_resets_terminal_generation() {
    let service = service();
    let info = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(local_shell()),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(80, 24, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .expect("spawn initial shell");
    let mut changes = service
        .subscribe(info.session_id.clone())
        .await
        .expect("subscribe once");

    service
        .write(
            info.session_id.clone(),
            b"echo KERMINAL_OLD_GENERATION\r".to_vec(),
        )
        .await
        .expect("write first marker");
    wait_for_text(
        service.as_ref(),
        info.session_id.clone(),
        "KERMINAL_OLD_GENERATION",
    )
    .await;
    let prior_revision = service
        .render_snapshot(info.session_id.clone(), Default::default())
        .await
        .expect("snapshot")
        .revision;
    service
        .write(info.session_id.clone(), b"exit\r".to_vec())
        .await
        .expect("exit first shell");
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let sessions = service
                .list(SessionFilter::default())
                .await
                .expect("list exited shell");
            if sessions
                .first()
                .is_some_and(|session| session.lifecycle == SessionLifecycle::Exited)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("child exit observed");

    let reconnected = service
        .reconnect(info.session_id.clone())
        .await
        .expect("reopen same target");
    assert_eq!(reconnected.session_id, info.session_id);
    let subscription_cancel = tokio_util::sync::CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let change = changes
                .recv(&subscription_cancel)
                .await
                .expect("original subscription remains connected")
                .expect("session change channel remains open");
            if change.revision > prior_revision {
                break;
            }
        }
    })
    .await
    .expect("existing watch observed reconnect revision");
    let new_snapshot = service
        .render_snapshot(info.session_id.clone(), Default::default())
        .await
        .expect("new generation snapshot");
    assert!(
        new_snapshot.revision > prior_revision,
        "revision must remain monotonic across reconnect"
    );
    assert!(
        !new_snapshot
            .rows
            .iter()
            .flat_map(|row| row.runs.iter())
            .any(|run| run.text.contains("KERMINAL_OLD_GENERATION"))
    );

    service
        .write(
            info.session_id.clone(),
            b"echo KERMINAL_NEW_GENERATION\r".to_vec(),
        )
        .await
        .expect("write second marker");
    let output = wait_for_text(
        service.as_ref(),
        info.session_id.clone(),
        "KERMINAL_NEW_GENERATION",
    )
    .await;
    assert!(!output.contains("KERMINAL_OLD_GENERATION"));
    service
        .close(info.session_id)
        .await
        .expect("close reconnected child");
}

#[cfg(windows)]
const MAX_NATURAL_EXIT_TEST_OUTPUT_BYTES: usize = 64 * 1024;
#[cfg(windows)]
const NATURAL_EXIT_GATE_ENV: &str = "KERMINAL_CONPTY_NATURAL_EXIT_GATE";
#[cfg(windows)]
const NATURAL_EXIT_DESCENDANT_GATE_ENV: &str = "KERMINAL_CONPTY_NATURAL_EXIT_DESCENDANT_GATE";
#[cfg(windows)]
const NATURAL_EXIT_DESCENDANT_READY_ENV: &str = "KERMINAL_CONPTY_NATURAL_EXIT_DESCENDANT_READY";
#[cfg(windows)]
const NATURAL_EXIT_DESCENDANT_PID_ENV: &str = "KERMINAL_CONPTY_NATURAL_EXIT_DESCENDANT_PID";
#[cfg(windows)]
const NATURAL_EXIT_DESCENDANT_EXIT_GATE_ENV: &str =
    "KERMINAL_CONPTY_NATURAL_EXIT_DESCENDANT_EXIT_GATE";

/// When the test fails, first take over the fixed descendant handle from the PID file, then release the three gates and wait for it to exit within a bounded time frame.
///
/// @author kongweiguang
#[cfg(windows)]
struct NaturalExitGateGuard {
    paths: [std::path::PathBuf; 3],
    descendant_pid_file: std::path::PathBuf,
    descendant_handle: Option<std::os::windows::io::OwnedHandle>,
}

#[cfg(windows)]
impl Drop for NaturalExitGateGuard {
    /// First, establish the “descendant” status. Then, open all gates and wait within a bounded period of time. This helps prevent premature failure during testing, thereby avoiding the creation of private processes.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if self.descendant_handle.is_none()
            && let Some(pid) = std::fs::read_to_string(&self.descendant_pid_file)
                .ok()
                .and_then(|value| value.parse::<u32>().ok())
        {
            // The root helper remains alive before being released at the root gate. Therefore, retrieving the handle by PID here does not cross the exit/PID reuse boundary.
            self.descendant_handle = open_native_child_handle(pid).ok();
        }
        for path in &self.paths {
            let _ = std::fs::write(path, b"cleanup");
        }
        if let Some(handle) = self.descendant_handle.as_ref()
            && !matches!(
                wait_for_native_process_exit(handle, Duration::from_secs(8)),
                Ok(true)
            )
        {
            eprintln!("自然退出回归的私有 descendant 未在失败清理期限内结束");
        }
    }
}

/// Allow the child process to exit directly by writing to the ConPTY; the subsequent PID is held by the outer test, ensuring that the child process can exit before the root process is interrupted.
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
#[ignore = "仅由 ConPTY 自然退出诊断用例作为子进程启动"]
fn conpty_natural_exit_native_stdout_helper() {
    use std::io::Write;
    use std::process::Command;
    use std::time::Duration;

    if let Some(gate) = std::env::var_os(NATURAL_EXIT_DESCENDANT_GATE_ENV) {
        let pid_file = std::path::PathBuf::from(
            std::env::var_os(NATURAL_EXIT_DESCENDANT_PID_ENV)
                .expect("parent provides isolated descendant PID path"),
        );
        let executable = std::env::current_exe().expect("current test executable");
        let mut descendant = Command::new(executable)
            .args([
                "--exact",
                "conpty_natural_exit_descendant_helper",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(NATURAL_EXIT_DESCENDANT_GATE_ENV, gate)
            .env(
                NATURAL_EXIT_DESCENDANT_READY_ENV,
                std::env::var_os(NATURAL_EXIT_DESCENDANT_READY_ENV)
                    .expect("parent provides isolated descendant ready path"),
            )
            .env(NATURAL_EXIT_DESCENDANT_PID_ENV, pid_file.as_os_str())
            .env(
                NATURAL_EXIT_DESCENDANT_EXIT_GATE_ENV,
                std::env::var_os(NATURAL_EXIT_DESCENDANT_EXIT_GATE_ENV)
                    .expect("parent provides isolated descendant exit gate"),
            )
            .spawn()
            .expect("spawn controlled descendant in the same console");
        if let Err(error) = std::fs::write(&pid_file, descendant.id().to_string()) {
            let _ = descendant.kill();
            let _ = descendant.wait();
            panic!("publish descendant PID for the external process owner: {error}");
        }
        match descendant.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) => {
                let _ = std::fs::remove_file(&pid_file);
                panic!("descendant exited before its gate was released");
            }
            Err(error) => {
                let _ = descendant.kill();
                let _ = descendant.wait();
                let _ = std::fs::remove_file(&pid_file);
                panic!("observe the gated descendant process: {error}");
            }
        }
    }

    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(b"KERMINAL_CONPTY_NATURAL_EXIT_MARKER\n")
        .expect("write native stdout marker");
    stdout.flush().expect("flush native stdout marker");

    // Let the test open the native handle of the process first, and then release it to exit naturally. This avoids the impact of PID reuse on the exit observation.
    let gate = std::env::var_os(NATURAL_EXIT_GATE_ENV)
        .expect("parent provides an isolated natural-exit gate");
    let gate = std::path::PathBuf::from(gate);
    while !gate.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// After the “ready” state is released, wait for the test gate. The root helper has already handed
/// over the PID to the main tester, who will hold the final wait handle. Only when the test gate
/// allows it, will the tail marker be output to verify that the ConPTY retains the bytes of the
/// still active client.
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
#[ignore = "仅由 ConPTY 自然退出后代输出回归用例作为子进程启动"]
fn conpty_natural_exit_descendant_helper() {
    use std::io::Write;
    use std::time::Duration;

    let gate = std::env::var_os(NATURAL_EXIT_DESCENDANT_GATE_ENV)
        .expect("parent provides isolated descendant gate");
    let gate = std::path::PathBuf::from(gate);
    let ready = std::env::var_os(NATURAL_EXIT_DESCENDANT_READY_ENV)
        .expect("parent provides isolated descendant ready path");
    std::fs::write(ready, b"ready").expect("publish descendant readiness");
    while !gate.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(b"KERMINAL_CONPTY_DESCENDANT_AFTER_ROOT_EXIT\n")
        .expect("write output after direct child exit");
    stdout.flush().expect("flush descendant output marker");
    let exit_gate = std::env::var_os(NATURAL_EXIT_DESCENDANT_EXIT_GATE_ENV)
        .expect("parent provides isolated descendant exit gate");
    let exit_gate = std::path::PathBuf::from(exit_gate);
    while !exit_gate.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// When the ConPTY child still waits for the testing phase to complete, the same process object can be opened. In this case, there is no need to re-query by PID anymore.
///
/// @author kongweiguang
#[cfg(windows)]
fn open_native_child_handle(pid: u32) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };

    // Also requests permission to wait for responses and receive exit codes. The test subprocess is created by the current user, so the scope of access remains limited.
    let raw = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: OpenProcess returns a newly acquired handle. In this case, the handle is taken over and closed exactly once by OwnedHandle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// The process object is checked for timeout using zero timeout. The exit code is only read after the kernel confirms that the object has been completed.
///
/// @author kongweiguang
#[cfg(windows)]
fn observed_native_exit_code(
    handle: &std::os::windows::io::OwnedHandle,
) -> std::io::Result<Option<u32>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => {
            let mut exit_code = 0;
            if unsafe { GetExitCodeProcess(handle.as_raw_handle(), &mut exit_code) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Some(exit_code))
        }
        WAIT_TIMEOUT => Ok(None),
        WAIT_FAILED => Err(std::io::Error::last_os_error()),
        status => Err(std::io::Error::other(format!(
            "unexpected process wait status {status}"
        ))),
    }
}

/// Poll for handles within the same absolute deadline to avoid timeout of process enumeration tools or ambiguity in PID reuse.
///
/// @author kongweiguang
#[cfg(windows)]
async fn wait_for_native_exit_code(
    handle: &std::os::windows::io::OwnedHandle,
    deadline: tokio::time::Instant,
) -> std::io::Result<Option<u32>> {
    loop {
        if let Some(exit_code) = observed_native_exit_code(handle)? {
            return Ok(Some(exit_code));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        tokio::time::sleep_until((now + Duration::from_millis(20)).min(deadline)).await;
    }
}

/// Use Windows fixed process handles in the Drop cleanup path for limited waiting periods, to avoid leaving any private helpers behind after releasing the gate.
///
/// @author kongweiguang
#[cfg(windows)]
fn wait_for_native_process_exit(
    handle: &std::os::windows::io::OwnedHandle,
    timeout: Duration,
) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), timeout_ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(std::io::Error::last_os_error()),
        status => Err(std::io::Error::other(format!(
            "unexpected process cleanup wait status {status}"
        ))),
    }
}

/// Continue reading until reaching PTY EOF. At the same time, keep the diagnostic output within a fixed limit, to avoid unbounded memory usage during testing errors.
///
/// @author kongweiguang
#[cfg(windows)]
async fn read_pty_output_until_eof(
    reader: &mut std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send + 'static>>,
    output: &mut Vec<u8>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;

    let mut buffer = [0_u8; 4096];
    let mut exceeded_limit = false;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return if exceeded_limit {
                Err(std::io::Error::other(
                    "native PTY output exceeded the test capture bound",
                ))
            } else {
                Ok(())
            };
        }
        let available = MAX_NATURAL_EXIT_TEST_OUTPUT_BYTES.saturating_sub(output.len());
        let retained = count.min(available);
        output.extend_from_slice(&buffer[..retained]);
        exceeded_limit |= retained < count;
    }
}

/// Read the native marker before naturally exiting the gate. Respond to any ConPTY cursor location queries to prevent helpers from getting stuck during the initialization process.
///
/// @author kongweiguang
#[cfg(windows)]
async fn read_pty_until_marker(
    reader: &mut std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send + 'static>>,
    writer: &mut std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send + 'static>>,
    output: &mut Vec<u8>,
    marker: &[u8],
) -> std::io::Result<bool> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const CURSOR_QUERY: &[u8] = b"\x1b[6n";
    const CURSOR_RESPONSE: &[u8] = b"\x1b[1;1R";
    let mut buffer = [0_u8; 4096];
    let mut scanned_until = 0_usize;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(false);
        }

        let available = MAX_NATURAL_EXIT_TEST_OUTPUT_BYTES.saturating_sub(output.len());
        let retained = count.min(available);
        output.extend_from_slice(&buffer[..retained]);
        if retained < count {
            return Err(std::io::Error::other(
                "native PTY output exceeded the test capture bound",
            ));
        }

        // When INHERIT_CURSOR is enabled in ConPTY, a DSR will be sent to the child process. In
        // pure PTY tests, there is no TerminalEngine involved, so the system simply scans the
        // output and returns the valid cursor position accordingly. This approach preserves the
        // original startup configuration of ConPTY.
        let scan_start = scanned_until.saturating_sub(CURSOR_QUERY.len().saturating_sub(1));
        let mut scan_position = scan_start;
        while let Some(offset) = output[scan_position..]
            .windows(CURSOR_QUERY.len())
            .position(|window| window == CURSOR_QUERY)
        {
            let query_end = scan_position + offset + CURSOR_QUERY.len();
            writer.write_all(CURSOR_RESPONSE).await?;
            writer.flush().await?;
            scan_position = query_end;
        }
        scanned_until = output.len();

        if output.windows(marker.len()).any(|window| window == marker) {
            return Ok(true);
        }
    }
}

/// Hold the native child handle and PTY writer, observe child wait, marker, and reader EOF respectively, and then reclaim the owner within a bounded range.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn conpty_natural_child_exit_and_reader_eof_are_separately_observed() {
    use std::ffi::OsString;
    use std::io;

    use kerminal_application::sessions::SessionTransportFactory;
    use kerminal_domain::sessions::{LocalSessionTarget, SessionTarget, TerminalSize};
    use tokio::time::{Instant, timeout_at};
    use tokio_util::sync::CancellationToken;

    let gate_directory = tempfile::tempdir().expect("isolated ConPTY gate directory");
    let gate_path = gate_directory.path().join("release-natural-exit");
    let helper_exe = std::env::current_exe().expect("current integration test executable");
    let target = SessionTarget::Local(LocalSessionTarget {
        program: helper_exe.into_os_string(),
        args: [
            "--exact",
            "conpty_natural_exit_native_stdout_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]
        .into_iter()
        .map(OsString::from)
        .collect(),
        working_directory: None,
        environment: BTreeMap::from([(
            OsString::from(NATURAL_EXIT_GATE_ENV),
            gate_path.as_os_str().to_owned(),
        )]),
    });
    let factory = LocalPtySessionTransportFactory::new();
    let transport = match factory
        .open(
            &target,
            TerminalSize::new(100, 30, 0, 0).expect("valid grid"),
            CancellationToken::new(),
        )
        .await
    {
        Ok(transport) => transport,
        Err(open_error) => {
            let (error, cleanup_owner) = open_error.into_parts();
            if let Some(cleanup_owner) = cleanup_owner {
                let deadline = Instant::now() + Duration::from_secs(8);
                let cleanup = timeout_at(deadline, cleanup_owner.close_until(deadline)).await;
                assert!(
                    matches!(cleanup, Ok(Ok(()))),
                    "failed PTY open retained a cleanup owner that did not close before its deadline"
                );
            }
            panic!("open native stdout PTY child: {error}");
        }
    };

    let process_id = transport.process_id;
    let control = Arc::clone(&transport.control);
    let mut reader = transport.reader;
    let mut output = Vec::new();
    // SessionManager keeps track of both the input writer and the reader/child monitor. This ensures that natural exit scenarios are also recognized, preventing false conclusions about EOF based on premature termination.
    let mut writer = Some(transport.writer);

    let observation_deadline = Instant::now() + Duration::from_secs(10);
    // The helper waits for the parent process on its own gate; it first opens the returned native PID. Whether the marker can reach or not does not determine whether the handle exists or not.
    let process_handle = process_id
        .ok_or_else(|| io::Error::other("PTY transport did not return a process id"))
        .and_then(open_native_child_handle);
    let marker_deadline = (Instant::now() + Duration::from_secs(2)).min(observation_deadline);
    let native_marker_observed = timeout_at(
        marker_deadline,
        read_pty_until_marker(
            &mut reader,
            writer
                .as_mut()
                .expect("test retains the PTY writer during observation"),
            &mut output,
            b"KERMINAL_CONPTY_NATURAL_EXIT_MARKER",
        ),
    )
    .await;
    let marker_seen = match &native_marker_observed {
        Ok(Ok(seen)) => *seen,
        _ => false,
    };
    let gate_release = std::fs::write(&gate_path, b"exit");
    let child_wait = timeout_at(observation_deadline, control.observe_child_exit());
    let native_child_exit = async {
        match process_handle.as_ref() {
            Ok(handle) => wait_for_native_exit_code(handle, observation_deadline).await,
            Err(error) => Err(io::Error::other(error.to_string())),
        }
    };
    let (child_wait_observed, native_exit_observed) = tokio::join!(child_wait, native_child_exit);
    let child_status = match &child_wait_observed {
        Ok(Ok(Some(status))) => Some(status.clone()),
        _ => None,
    };
    let process_exit_code_before_cleanup = match &native_exit_observed {
        Ok(exit_code) => *exit_code,
        _ => None,
    };
    let writer_held_open_during_observation = writer.is_some();
    let marker_before_cleanup = output
        .windows(b"KERMINAL_CONPTY_NATURAL_EXIT_MARKER".len())
        .any(|window| window == b"KERMINAL_CONPTY_NATURAL_EXIT_MARKER");

    // Once the state of a “native child” is observed, a unified drainage budget is initiated. Neither reader EOF nor worker join affects this process.
    let natural_deadline = child_status
        .as_ref()
        .map(|_| Instant::now() + Duration::from_secs(10));
    let full_wait_before_release = if let Some(deadline) = natural_deadline {
        let short_observation = (Instant::now() + Duration::from_millis(150)).min(deadline);
        Some(timeout_at(short_observation, control.wait_exit()).await)
    } else {
        None
    };
    let full_wait_pending_with_writer =
        matches!(full_wait_before_release.as_ref(), Some(Err(_))) && writer.is_some();

    let release_result = if let Some(deadline) = natural_deadline {
        Some(timeout_at(deadline, control.release_after_child_exit_until(deadline)).await)
    } else {
        None
    };
    let release_supported = matches!(&release_result, Some(Ok(Ok(()))));
    let release_unsupported = matches!(
        &release_result,
        Some(Ok(Err(error))) if error.public_code() == kerminal_application::PublicErrorCode::Unsupported
    );

    // Only successful, non-destructive releases are allowed to wait for a natural EOF. Old versions of Windows that do not support this feature should be reclaimed through explicit close operations.
    let reader_eof_before_close = if release_supported {
        if let Some(deadline) = natural_deadline {
            matches!(
                timeout_at(
                    deadline,
                    read_pty_output_until_eof(&mut reader, &mut output),
                )
                .await,
                Ok(Ok(()))
            )
        } else {
            false
        }
    } else {
        false
    };
    let output_before_cleanup = output.clone();

    let mut joined_exit = None;
    if reader_eof_before_close {
        // The EOF marker was marked as valid by the reader before the application’s input half was closed. The native writer remains active until EOF is reached.
        drop(writer.take());
        if let Some(deadline) = natural_deadline {
            joined_exit = Some(timeout_at(deadline, control.wait_exit()).await);
        }
    }
    let natural_wait_completed = joined_exit
        .as_ref()
        .is_some_and(|result| matches!(result, Ok(Ok(_))));

    let mut close_result = None;
    let mut drained_reader = None;
    if !natural_wait_completed {
        // A “fallback” is a deliberate, destructive shutdown mechanism. It utilizes the caller’s new budget, without attempting to disguise it as a successful “natural drain”.
        drop(writer.take());
        let cleanup_deadline = Instant::now() + Duration::from_secs(8);
        let (close, wait, drain) = tokio::join!(
            timeout_at(cleanup_deadline, control.close_until(cleanup_deadline)),
            timeout_at(cleanup_deadline, control.wait_exit()),
            timeout_at(
                cleanup_deadline,
                read_pty_output_until_eof(&mut reader, &mut output),
            ),
        );
        close_result = Some(close);
        joined_exit = Some(wait);
        drained_reader = Some(drain);
    }

    // After cleaning is completed, the state is still read from the original process object. Do not reopen it based on the PID to avoid handle loss or false positives due to PID reuse.
    let process_exit_code_after_cleanup = process_handle
        .as_ref()
        .ok()
        .and_then(|handle| observed_native_exit_code(handle).ok().flatten());
    let cleanup_completed = natural_wait_completed
        || (close_result
            .as_ref()
            .is_some_and(|result| matches!(result, Ok(Ok(()))))
            && joined_exit
                .as_ref()
                .is_some_and(|result| matches!(result, Ok(Ok(_))))
            && drained_reader
                .as_ref()
                .is_some_and(|result| matches!(result, Ok(Ok(())))));
    let marker_after_cleanup = output
        .windows(b"KERMINAL_CONPTY_NATURAL_EXIT_MARKER".len())
        .any(|window| window == b"KERMINAL_CONPTY_NATURAL_EXIT_MARKER");
    let child_wait_before_cleanup = match &child_wait_observed {
        Ok(Ok(Some(status))) => {
            format!("status(success={}, code={:?})", status.success, status.code)
        }
        Ok(Ok(None)) => "no-native-child".to_owned(),
        Ok(Err(_)) => "error".to_owned(),
        Err(_) => "deadline".to_owned(),
    };
    let native_exit_before_cleanup = match &native_exit_observed {
        Ok(Some(exit_code)) => format!("signaled({exit_code})"),
        Ok(None) => "running-at-deadline".to_owned(),
        Err(_) => "deadline".to_owned(),
    };
    let release_state = if release_supported {
        "released"
    } else if release_unsupported {
        "unsupported"
    } else if natural_deadline.is_none() {
        "not-observed"
    } else {
        "failed-or-timeout"
    };
    let observations = format!(
        "gate_released={}, writer_held_open={}, marker_seen={}, child_wait={child_wait_before_cleanup}, \
         native_exit={native_exit_before_cleanup}, full_wait_pending={}, release={release_state}, \
         reader_eof_before_close={}, bytes_before_cleanup={}, bytes_after_cleanup={}, cleanup_completed={}, \
         native_exit_after_cleanup={process_exit_code_after_cleanup:?}",
        gate_release.is_ok(),
        writer_held_open_during_observation,
        marker_seen && marker_before_cleanup && marker_after_cleanup,
        full_wait_pending_with_writer,
        reader_eof_before_close,
        output_before_cleanup.len(),
        output.len(),
        cleanup_completed,
    );
    eprintln!("ConPTY natural-exit observations after cleanup: {observations}");

    assert!(
        gate_release.is_ok(),
        "could not release isolated child: {observations}"
    );
    assert!(
        writer_held_open_during_observation,
        "native exit observation must retain the PTY input writer: {observations}"
    );
    assert!(
        cleanup_completed,
        "natural drain or explicit cleanup must complete within its absolute deadline: {observations}"
    );
    assert!(
        process_exit_code_before_cleanup == Some(0) && process_exit_code_after_cleanup == Some(0),
        "the retained native process handle must confirm the same child exited successfully: {observations}; handle_error={:?}",
        process_handle.as_ref().err()
    );
    assert!(
        child_status.is_some_and(|status| status.success && status.code == Some(0)),
        "the independent child observer did not report natural exit: {observations}"
    );
    assert!(
        full_wait_pending_with_writer,
        "full wait_exit must not complete while its writer is retained: {observations}"
    );
    assert!(
        release_supported || release_unsupported,
        "a supported backend must release or report capability unavailable: {observations}"
    );
    if release_supported {
        assert!(
            reader_eof_before_close && natural_wait_completed,
            "successful Release must preserve natural reader EOF and complete worker drain: {observations}"
        );
    }
    assert!(
        marker_seen && marker_before_cleanup && marker_after_cleanup,
        "native output marker must remain available across exit/drain: {observations}"
    );
}

/// After confirming that the native root child has exited, SessionManager still forwards the same
/// ConPTY descendant's last byte. After service.close, it waits for the descendant using the fixed
/// process handle held by the test, ensuring that the failed branch's gate is cleared.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn session_manager_preserves_descendant_output_after_native_child_exit() {
    use std::ffi::OsString;

    let gates = tempfile::tempdir().expect("isolated native-exit helper gates");
    let root_gate = gates.path().join("release-root");
    let descendant_gate = gates.path().join("release-descendant");
    let descendant_exit_gate = gates.path().join("release-descendant-exit");
    let descendant_ready = gates.path().join("descendant-ready");
    let descendant_pid_file = gates.path().join("descendant-pid");
    let mut gate_guard = NaturalExitGateGuard {
        paths: [
            root_gate.clone(),
            descendant_gate.clone(),
            descendant_exit_gate.clone(),
        ],
        descendant_pid_file: descendant_pid_file.clone(),
        descendant_handle: None,
    };
    let executable = std::env::current_exe().expect("current integration test executable");
    let target = LocalSessionTarget {
        program: executable.into_os_string(),
        args: [
            "--exact",
            "conpty_natural_exit_native_stdout_helper",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]
        .into_iter()
        .map(OsString::from)
        .collect(),
        working_directory: None,
        environment: BTreeMap::from([
            (
                OsString::from(NATURAL_EXIT_GATE_ENV),
                root_gate.as_os_str().to_owned(),
            ),
            (
                OsString::from(NATURAL_EXIT_DESCENDANT_GATE_ENV),
                descendant_gate.as_os_str().to_owned(),
            ),
            (
                OsString::from(NATURAL_EXIT_DESCENDANT_READY_ENV),
                descendant_ready.as_os_str().to_owned(),
            ),
            (
                OsString::from(NATURAL_EXIT_DESCENDANT_PID_ENV),
                descendant_pid_file.as_os_str().to_owned(),
            ),
            (
                OsString::from(NATURAL_EXIT_DESCENDANT_EXIT_GATE_ENV),
                descendant_exit_gate.as_os_str().to_owned(),
            ),
        ]),
    };
    let service = service();
    let session = service
        .create(CreateSessionRequest {
            target: SessionTarget::Local(target),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(100, 30, 0, 0).expect("valid grid"),
            initial_palette: None,
        })
        .await
        .expect("start controlled ConPTY root child");

    let before_exit = wait_for_text(
        service.as_ref(),
        session.session_id.clone(),
        "KERMINAL_CONPTY_NATURAL_EXIT_MARKER",
    )
    .await;
    assert!(before_exit.contains("KERMINAL_CONPTY_NATURAL_EXIT_MARKER"));
    tokio::time::timeout(Duration::from_secs(8), async {
        while !descendant_ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("descendant attached before the root child is released");
    let descendant_pid = std::fs::read_to_string(&descendant_pid_file)
        .expect("read isolated descendant PID")
        .parse::<u32>()
        .expect("descendant publishes a numeric process ID");
    gate_guard.descendant_handle = Some(
        open_native_child_handle(descendant_pid)
            .expect("open the descendant process object before releasing gates"),
    );
    assert_eq!(
        observed_native_exit_code(gate_guard.descendant_handle.as_ref().unwrap())
            .expect("query descendant before root exit"),
        None,
        "gated descendant must still be running before the root exits"
    );

    std::fs::write(&root_gate, b"exit").expect("release direct child exit");
    let exited = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let sessions = service
                .list(SessionFilter {
                    owner: Some(SessionOwner::Mcp),
                    target: None,
                })
                .await
                .expect("list isolated session");
            if let Some(info) = sessions
                .into_iter()
                .find(|info| info.session_id == session.session_id)
                && info.lifecycle == SessionLifecycle::Exited
            {
                break info;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SessionManager observed native root child exit");
    assert_eq!(
        exited.exit_status.as_ref().and_then(|status| status.code),
        Some(0)
    );

    std::fs::write(&descendant_gate, b"write-tail").expect("release descendant tail output");
    let after_exit = wait_for_text(
        service.as_ref(),
        session.session_id.clone(),
        "KERMINAL_CONPTY_DESCENDANT_AFTER_ROOT_EXIT",
    )
    .await;
    assert!(
        after_exit.contains("KERMINAL_CONPTY_DESCENDANT_AFTER_ROOT_EXIT"),
        "SessionManager dropped output after publishing the direct child's Exited state"
    );

    // When “descendant” still holds a ConPTY, an explicit close must be performed before attempting to join. It may be necessary to wait for the Release to be detached first.
    service
        .close(session.session_id)
        .await
        .expect("close the descendant while natural Release may be waiting for detach");
    let descendant_exit_code = wait_for_native_exit_code(
        gate_guard.descendant_handle.as_ref().unwrap(),
        tokio::time::Instant::now() + Duration::from_secs(8),
    )
    .await
    .expect("wait on the same descendant process object after close");
    assert!(
        descendant_exit_code.is_some(),
        "close must terminate the gated descendant within the bounded wait"
    );
}
