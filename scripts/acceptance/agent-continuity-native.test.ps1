# @author kongweiguang
# Verifies the wrapper script using only PowerShell AST, temp files and in-process objects; starts no native programs, Cargo or private desktop.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-True {
    # Abort immediately on unit test failure so later cleanup results do not mask earlier assertions.
    # @author kongweiguang
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Assert-Throws {
    # Only accept the expected message, preventing unrelated syntax or runtime errors from being mistaken for a successful check.
    # @author kongweiguang
    param([scriptblock]$Action, [string]$ExpectedMessage)
    $failure = $null
    try { & $Action } catch { $failure = $_ }
    Assert-True ($null -ne $failure) "Expected failure: $ExpectedMessage"
    Assert-True ($failure.Exception.Message.Contains($ExpectedMessage)) "Unexpected failure: $failure"
}

class FakePwshProbeProcess {
    # Test-only process stand-in: records Kill/Wait counts to verify timeout cleanup neither disposes directly nor swallows kill failures.
    [int]$ExitCode = 0
    [int]$WaitCalls = 0
    [int]$KillCalls = 0
    [bool]$KillThrows = $false
    [bool]$ExitImmediately = $false
    [bool]$ExitAfterKill = $true
    [object]$StandardOutput
    [object]$StandardError
    FakePwshProbeProcess([string]$stdout) {
        $this.StandardOutput = [pscustomobject]@{ Text = $stdout }
        $this.StandardOutput | Add-Member -MemberType ScriptMethod -Name ReadToEnd -Value { $this.Text }
        $this.StandardError = [pscustomobject]@{ Text = '' }
        $this.StandardError | Add-Member -MemberType ScriptMethod -Name ReadToEnd -Value { $this.Text }
    }
    [bool] WaitForExit([int]$milliseconds) {
        $this.WaitCalls++
        if ($this.ExitImmediately) { return $true }
        if ($this.WaitCalls -eq 1) { return $false }
        return $this.ExitAfterKill
    }
    [void] Kill() {
        if ($this.KillThrows) { throw 'kill failed' }
        $this.KillCalls++
    }
    [void] Dispose() {}
}

$sourcePath = Join-Path $PSScriptRoot 'agent-continuity-native.ps1'
$tokens = $null
$errors = $null
$syntax = [System.Management.Automation.Language.Parser]::ParseFile($sourcePath, [ref]$tokens, [ref]$errors)
Assert-True ($errors.Count -eq 0) "Agent continuity wrapper has parse errors: $($errors -join '; ')"
$sourceText = [IO.File]::ReadAllText($sourcePath)

foreach ($forbidden in @('GetProcessById(', 'Kill($true)', 'Stop-Process', 'taskkill', 'Set-ExecutionPolicy')) {
    Assert-True (-not $sourceText.Contains($forbidden)) "Wrapper must not use PID-based kill or policy bypass: $forbidden"
}
Assert-True ($sourceText.Contains('Terminate(1)')) 'Wrapper must retain exact-handle termination fallback.'
Assert-True ($sourceText.Contains('TerminateJobAndWait(1, 30000)')) 'Wrapper must terminate and verify the owned job object.'
Assert-True ($sourceText.Contains('JobAssigned')) 'Wrapper does not record whether the launcher assigned a job object.'
Assert-True ($sourceText.Contains('JobCleanupVerified')) 'Wrapper does not require verified job-object cleanup.'
Assert-True ($sourceText.Contains('JobCleanupForced')) 'Wrapper does not record forced job termination.'
Assert-True ($sourceText -match '(?s)elseif \(\$jobCleanupForced\).*natural descendant reclamation was not proven') 'Wrapper must reject forced job termination as natural reclamation.'
Assert-True ($sourceText.Contains('-and -not $jobCleanupForced')) 'Descendant proof must exclude forced termination.'
Assert-True ($sourceText.Contains('knownFolderApiCovered = $false')) 'Wrapper must not claim KnownFolder API isolation.'
Assert-True ($sourceText.Contains('userTokenIsolated = $false')) 'Wrapper must not claim same-user token isolation.'
Assert-True ($sourceText.Contains('otherKerminalEnvironmentCleared = $otherKerminalEnvironmentCleared')) 'Wrapper must report the observed inherited KERMINAL clearing state, not a fixed true.'
# The receipt must not claim clearing before the cleanup loop has run; the flag must start false and be set true after the loop.
Assert-True ($sourceText.Contains('$otherKerminalEnvironmentCleared = $false')) 'Wrapper must initialize the environment-clearing receipt as false.'
Assert-True ($sourceText -match '(?s)foreach \(\$name in \$inheritedKerminalNames\).*?\$otherKerminalEnvironmentCleared = \$true') 'Wrapper must only report clearing after the inherited-switch loop completes.'
Assert-True ($sourceText.Contains('Get-InheritedKerminalEnvironmentNames')) 'Wrapper must enumerate inherited KERMINAL switches.'
# Outer host arguments are the isolation precondition: static checks must first verify this script's path and -NoProfile/-NonInteractive,
# otherwise an interactive or profile-loading pwsh writes user history before the isolated directory is created.
Assert-True ($sourceText.Contains('Assert-OuterShellArguments -SourceRoot $PSScriptRoot')) 'Wrapper must validate its own pwsh host arguments.'
Assert-True ($sourceText.Contains('Invoke-Pwsh7VersionProbe')) 'Wrapper must probe pwsh 7 in a real subprocess.'
Assert-True ($sourceText.Contains('$PSVersionTable.PSVersion.Major')) 'Wrapper must read the actual pwsh major version.'
Assert-True ($sourceText.Contains('-NoLogo -NoProfile -NonInteractive')) 'Wrapper must use the restricted probe command line.'
Assert-True ($sourceText.Contains('Select-Pwsh7Candidate')) 'Wrapper must keep candidate selection testable.'
Assert-True ($sourceText.Contains('$pwsh.EntryDirectory')) 'Wrapper must prepend the selected entry directory to PATH.'
$hostCheckIndex = $sourceText.IndexOf('Assert-OuterShellArguments -SourceRoot $PSScriptRoot')
$firstCreateIndex = $sourceText.IndexOf('[void][IO.Directory]::CreateDirectory($runRoot)')
Assert-True ($hostCheckIndex -ge 0 -and $firstCreateIndex -gt $hostCheckIndex) 'Host-argument validation must run before creating the run directory.'
Assert-True ($sourceText -match '(?s)foreach \(\$name in \$inheritedKerminalNames\).*Set-ProcessEnvironmentValue -Name \$name -Value \$null') 'Wrapper must clear inherited KERMINAL switches before launch.'
Assert-True ($sourceText.Contains('public\s+static\s+NativeDesktopProcess\s+Start\s*\(')) 'Wrapper must verify the shared Start signatures instead of substring presence.'
Assert-True ($sourceText.Contains('Assert-AgentContinuityStartContract')) 'Wrapper must validate the 8- and 9-parameter Start overload contract.'
Assert-True ($sourceText.Contains('exactly the 8-parameter compatibility overload and the 9-parameter job overload')) 'Wrapper must pin both Start overloads.'
Assert-True ($sourceText.Contains('bool\s+useJobObject')) 'Wrapper must pin the bool job-object parameter.'
Assert-True ($sourceText.Contains('useJobObject=false')) 'Wrapper must require the compatibility overload to keep the no-job behavior.'
Assert-True ($sourceText.Contains('StartCore')) 'Wrapper must verify the shared StartCore contract.'
Assert-True ($sourceText -match '(?s)NativeDesktopLauncher\]::Start\(.*?\$true\s*\)') 'Wrapper must opt into the launcher job-object containment.'
Assert-True ($sourceText.Contains('--right-rail-acceptance --agent-continuity-only')) 'Wrapper does not pin the agent-only entry command.'
Assert-True ($sourceText.Contains('WaitForExit(30000)')) 'Wrapper lacks a bounded exact-handle termination wait.'
$outsideIndex = $sourceText.IndexOf('Assert-PathOutsideUserConfiguration -Path $runRoot')
$createIndex = $sourceText.IndexOf('[void][IO.Directory]::CreateDirectory($runRoot)')
Assert-True ($outsideIndex -ge 0 -and $createIndex -gt $outsideIndex) 'User-directory rejection must run before creating the run directory.'

foreach ($functionName in @(
    'Assert-True',
    'Get-ProcessEnvironmentSnapshot',
    'Set-ProcessEnvironmentValue',
    'Write-Utf8',
    'Test-PathWithinRoot',
    'Assert-RunDirectoryText',
    'Assert-OuterShellArguments',
    'Get-InheritedKerminalEnvironmentNames',
    'Get-AcceptanceExecutableHash',
    'Get-AgentContinuityPtyProbeLine',
    'Get-AgentContinuityPtyMatrix',
    'Test-Pwsh7VersionText',
    'Invoke-Pwsh7VersionProbe',
    'Select-Pwsh7Candidate',
    'Get-StartOverloadSignatures',
    'Get-CSharpMethodBody',
    'Assert-AgentContinuityStartContract',
    'Get-AgentContinuityDesktopLauncherSource',
    'Assert-AgentContinuityCapture',
    'Assert-AgentContinuityReport',
    'Assert-AgentContinuityDirectories'
)) {
    $definitions = @($syntax.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $functionName
    }, $true))
    Assert-True ($definitions.Count -eq 1) "Expected exactly one function: $functionName"
    . ([scriptblock]::Create($definitions[0].Extent.Text))
}

# pwsh 7 parsing/selection regression: the version text must be strictly 7; probe execution is injectable, selection order alias→real→path.
Assert-True (Test-Pwsh7VersionText -Text '7') 'Version parser must accept 7.'
Assert-True (Test-Pwsh7VersionText -Text "7`r`n") 'Version parser must accept CRLF 7.'
Assert-True (-not (Test-Pwsh7VersionText -Text '6')) 'Version parser must reject 6.'
Assert-True (-not (Test-Pwsh7VersionText -Text '7.0')) 'Version parser must reject non-integer output.'
Assert-True (-not (Test-Pwsh7VersionText -Text '')) 'Version parser must reject empty output.'
$injected = Invoke-Pwsh7VersionProbe -Path 'C:\fake\pwsh.exe' -Runner { param($p) [pscustomobject]@{ Ok = $true; Text = '7'; Reason = 'completed' } }
Assert-True ([bool]$injected.Ok) 'Injected probe result was not preserved.'
$injectedFailure = Invoke-Pwsh7VersionProbe -Path 'C:\fake\pwsh.exe' -Runner { param($p) [pscustomobject]@{ Ok = $false; Text = ''; Reason = 'timeout' } }
Assert-True (-not [bool]$injectedFailure.Ok -and [string]$injectedFailure.Reason -ceq 'timeout') 'Injected probe failure was not preserved.'
$injectedThrow = Invoke-Pwsh7VersionProbe -Path 'C:\fake\pwsh.exe' -Runner { param($p) throw 'boom' }
Assert-True (-not [bool]$injectedThrow.Ok -and [string]$injectedThrow.Reason -ceq 'runner-error') 'Injected probe exception was not converted to a fixed reason.'

# Timeout cleanup: after Kill, exit must be confirmed within a bound; kill failure or non-exit must not be swallowed as an ordinary timeout.
$fakeTimeout = [FakePwshProbeProcess]::new('7')
$timeoutResult = Invoke-Pwsh7VersionProbe -Path 'C:\fake\pwsh.exe' -ProcessFactory { param($p) $fakeTimeout }
Assert-True (-not [bool]$timeoutResult.Ok -and [string]$timeoutResult.Reason -ceq 'timeout') 'Timed-out probe must report timeout after confirmed kill.'
Assert-True ($fakeTimeout.KillCalls -eq 1) 'Timed-out probe must kill exactly the process it created.'
$fakeKillTimeout = [FakePwshProbeProcess]::new('7')
$fakeKillTimeout.ExitAfterKill = $false
$killTimeoutResult = Invoke-Pwsh7VersionProbe -Path 'C:\fake\pwsh.exe' -ProcessFactory { param($p) $fakeKillTimeout }
Assert-True (-not [bool]$killTimeoutResult.Ok -and [string]$killTimeoutResult.Reason -ceq 'kill-timeout') 'Unconfirmed kill must not be reported as a normal timeout.'
$fakeKillError = [FakePwshProbeProcess]::new('7')
$fakeKillError.KillThrows = $true
$killErrorResult = Invoke-Pwsh7VersionProbe -Path 'C:\fake\pwsh.exe' -ProcessFactory { param($p) $fakeKillError }
Assert-True (-not [bool]$killErrorResult.Ok -and [string]$killErrorResult.Reason -ceq 'kill-error') 'Kill failure must be surfaced as a fixed reason.'
$fakeSuccess = [FakePwshProbeProcess]::new('7')
$fakeSuccess.ExitImmediately = $true
$successResult = Invoke-Pwsh7VersionProbe -Path 'C:\fake\pwsh.exe' -ProcessFactory { param($p) $fakeSuccess }
Assert-True ([bool]$successResult.Ok -and [string]$successResult.Reason -ceq 'completed') 'Injected successful probe must still parse major 7.'
$selectedAlias = Select-Pwsh7Candidate -Candidates @('alias','real','path') -Probe { param($c) [pscustomobject]@{ Ok = ($c -ceq 'alias'); Reason = 'completed' } }
Assert-True ($null -ne $selectedAlias -and [string]$selectedAlias.Path -ceq 'alias') 'Alias candidate must win when it passes.'
$selectedReal = Select-Pwsh7Candidate -Candidates @('alias','real','path') -Probe { param($c) [pscustomobject]@{ Ok = ($c -ceq 'real'); Reason = 'completed' } }
Assert-True ($null -ne $selectedReal -and [string]$selectedReal.Path -ceq 'real') 'Real candidate must be selected when alias fails.'
$selectedNone = Select-Pwsh7Candidate -Candidates @('alias','real','path') -Probe { param($c) [pscustomobject]@{ Ok = $false; Reason = 'timeout' } }
Assert-True ($null -eq $selectedNone) 'No candidate must select null.'

$environmentAssignments = @($syntax.EndBlock.Statements | Where-Object {
    $_ -is [System.Management.Automation.Language.AssignmentStatementAst] -and $_.Left.Extent.Text -ceq '$environmentNames'
})
Assert-True ($environmentAssignments.Count -eq 1) 'Tracked environment variable list is missing or ambiguous.'
. ([scriptblock]::Create($environmentAssignments[0].Extent.Text))
foreach ($required in @(
    'USERPROFILE', 'HOME', 'HOMEDRIVE', 'HOMEPATH', 'APPDATA', 'LOCALAPPDATA',
    'TEMP', 'TMP', 'TMPDIR', 'PATH', 'PSModulePath',
    'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'XDG_STATE_HOME',
    'KERMINAL_CONFIG_ROOT', 'KERMINAL_RIGHT_RAIL_FIXTURE_MANIFEST',
    'KERMINAL_SFTP_FOLLOW_MANIFEST', 'KERMINAL_SETTINGS_ACCEPTANCE_SCOPE',
    'KERMINAL_ACCEPTANCE_PWSH', 'KERMINAL_ACCEPTANCE_PTY_PROBE',
    'KERMINAL_ACCEPTANCE_PWSH_REAL', 'KERMINAL_ACCEPTANCE_PWSH_ALIAS',
    'KERMINAL_ACCEPTANCE_UI_SCALE'
)) {
    Assert-True (@($environmentNames | Where-Object { $_ -ceq $required }).Count -eq 1) "Environment variable is not tracked exactly once: $required"
}

$launcher = Get-AgentContinuityDesktopLauncherSource -SourceRoot $PSScriptRoot
Assert-True ($launcher.Contains('--right-rail-acceptance --agent-continuity-only --output-dir')) 'Launcher replacement lost the agent-only command.'
Assert-True (-not $launcher.Contains('--settings-acceptance')) 'Launcher replacement retained the settings entry command.'
Assert-True ($launcher.Contains('namespace Kerminal.AgentContinuityAcceptance')) 'Launcher namespace was not isolated.'
foreach ($required in @(
    'CreateDesktopW', 'QuoteArgument', 'KerminalRail-settings-',
    'CreateJobObject', 'AssignProcessToJobObject', 'TerminateJobObject', 'QueryActiveProcessCount'
)) {
    Assert-True ($launcher.Contains($required)) "Launcher replacement lost: $required"
}

# Shared launcher compatibility overload regression: confirm the eight/nine parameter signatures and the false delegation from eight to nine,
# then construct malformed shapes (triple overload, eight-parameter passing true, eight-parameter calling StartCore directly, nine-parameter last
# parameter not bool) and confirm the check fails closed. All are in-memory string checks: no C# compilation, no process launch, no desktop access.
$startSignatures = @(Get-StartOverloadSignatures -Source $launcher)
Assert-True ($startSignatures.Count -eq 2) 'Shared launcher must expose the 8- and 9-parameter Start overloads.'
Assert-True (@($startSignatures | Where-Object { $_.Parameters.Count -eq 8 }).Count -eq 1) 'Shared launcher must keep one 8-parameter compatibility overload.'
Assert-True (@($startSignatures | Where-Object { $_.Parameters.Count -eq 9 }).Count -eq 1) 'Shared launcher must keep one 9-parameter job overload.'
Assert-AgentContinuityStartContract -Source $launcher
$eightOverload = @($startSignatures | Where-Object { $_.Parameters.Count -eq 8 })[0]
$eightBody = Get-CSharpMethodBody -Source $launcher -CloseParenIndex $eightOverload.Close
Assert-True ($eightBody -match '(?s)\bStart\s*\([^)]*,\s*false\s*\)\s*;') 'The 8-parameter overload must delegate with useJobObject=false.'
Assert-True (-not $eightBody.Contains('StartCore')) 'The 8-parameter overload must not bypass the 9-parameter entry.'
Assert-True ($eightBody -notmatch '\btrue\b') 'The 8-parameter overload must not enable the job object.'

$wrongOverloads = @(
    @{ Name = 'three overloads'; Source = $launcher.Replace(
            'public static NativeDesktopProcess Start(string executable, string workingDirectory, string outputDirectory, string stdoutPath, string stderrPath, string desktopName, uint width, uint height)',
            'public static NativeDesktopProcess Start(string executable, string workingDirectory, string outputDirectory, string stdoutPath, string stderrPath, string desktopName, uint width, uint height, string extra)' + [Environment]::NewLine + '        public static NativeDesktopProcess Start(string executable, string workingDirectory, string outputDirectory, string stdoutPath, string stderrPath, string desktopName, uint width, uint height)')
        Expected = 'exactly the 8-parameter compatibility overload and the 9-parameter job overload' },
    @{ Name = 'compatibility overload enables job'; Source = $launcher.Replace(
            'return Start(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, width, height, false);',
            'return Start(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, width, height, true);')
        Expected = 'must delegate to the 9-parameter overload with useJobObject=false' },
    @{ Name = 'compatibility overload bypasses entry'; Source = $launcher.Replace(
            'return Start(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, width, height, false);',
            'return StartCore(executable, workingDirectory, outputDirectory, stdoutPath, stderrPath, desktopName, false, command, false);')
        Expected = 'must delegate to the 9-parameter overload with useJobObject=false' },
    @{ Name = 'ninth parameter is not the bool switch'; Source = $launcher.Replace(
            'uint width, uint height, bool useJobObject)',
            'uint width, uint height, int useJobObject)')
        Expected = 'ninth Start parameter must remain the bool job-object switch' }
)
foreach ($case in $wrongOverloads) {
    Assert-Throws { Assert-AgentContinuityStartContract -Source $case.Source } $case.Expected
}

Assert-RunDirectoryText -Text 'C:\kerminal-agent-continuity\run'
Assert-Throws { Assert-RunDirectoryText -Text ('C:\run' + [char]0x2018 + 'x') } 'Unicode single-quote'
Assert-Throws { Assert-RunDirectoryText -Text ('C:\run' + [char]0x2019 + 'x') } 'Unicode single-quote'
Assert-Throws { Assert-RunDirectoryText -Text ('C:\run' + [char]1 + 'x') } 'control'

# The outer host only accepts -File pointing at this script plus -NoProfile/-NonInteractive; any missing item must fail before creating directories,
# because profile/interactive mode rewrites user state and cannot be compensated by a later isolated directory or Job cleanup.
$ownScript = Join-Path $PSScriptRoot 'agent-continuity-native.ps1'
Assert-OuterShellArguments -SourceRoot $PSScriptRoot -Arguments @(
    '-NoProfile', '-NonInteractive', '-File', $ownScript, '-Width', '1440'
)
Assert-Throws {
    Assert-OuterShellArguments -SourceRoot $PSScriptRoot -Arguments @('-NoProfile', '-File', $ownScript)
} 'requires -NonInteractive'
Assert-Throws {
    Assert-OuterShellArguments -SourceRoot $PSScriptRoot -Arguments @('-NonInteractive', '-File', $ownScript)
} 'requires -NoProfile'
Assert-Throws {
    Assert-OuterShellArguments -SourceRoot $PSScriptRoot -Arguments @('-NoProfile', '-NonInteractive')
} 'must be launched with pwsh.exe'
Assert-Throws {
    Assert-OuterShellArguments -SourceRoot $PSScriptRoot -Arguments @(
        '-NoProfile', '-NonInteractive', '-File', (Join-Path $PSScriptRoot 'settings-parity.ps1')
    )
} 'must be launched with pwsh.exe'
Assert-Throws {
    Assert-OuterShellArguments -SourceRoot $PSScriptRoot -Arguments @(
        '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $ownScript
    )
} 'unsupported pwsh host arguments'

Assert-True (Test-PathWithinRoot -Path 'C:\runs\a\out' -Root 'C:\runs\a') 'Nested path was not recognized.'
Assert-True (-not (Test-PathWithinRoot -Path 'C:\runs\ab\out' -Root 'C:\runs\a')) 'Sibling prefix was treated as nested.'

$testRoot = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-agent-continuity-test-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($testRoot)
try {
    $fakeExecutable = Join-Path $testRoot 'kerminal.exe'
    [IO.File]::WriteAllText($fakeExecutable, 'prebuilt acceptance executable for hash validation')
    $hash = Get-AcceptanceExecutableHash -Path $fakeExecutable
    Assert-True ($hash -cmatch '^[0-9a-f]{64}$') 'Executable identity helper did not return a SHA256 digest.'
    [IO.File]::Delete($fakeExecutable)
    Assert-Throws { Get-AcceptanceExecutableHash -Path $fakeExecutable } 'executable is missing'

    $environmentProbe = @('KERMINAL_AGENT_CONTINUITY_TEST_A', 'KERMINAL_AGENT_CONTINUITY_TEST_B', 'KERMINAL_ACCEPTANCE_PTY_PROBE', 'KERMINAL_ACCEPTANCE_PWSH_REAL', 'KERMINAL_ACCEPTANCE_PWSH_ALIAS', 'KERMINAL_ACCEPTANCE_UI_SCALE')
    $originalProbe = Get-ProcessEnvironmentSnapshot -Names $environmentProbe
    try {
        foreach ($name in $environmentProbe) {
            Set-ProcessEnvironmentValue -Name $name -Value "probe-$name"
        }
        $inherited = @(Get-InheritedKerminalEnvironmentNames)
        foreach ($name in $environmentProbe) {
            Assert-True (@($inherited | Where-Object { $_ -ceq $name }).Count -eq 1) "Inherited probe switch was not enumerated: $name"
        }
        Assert-True (@($inherited | Where-Object { $_ -ceq 'KERMINAL_CONFIG_ROOT' }).Count -eq 0) 'The pinned config root must not be treated as an inherited switch.'
    }
    finally {
        foreach ($name in $environmentProbe) {
            $previous = $originalProbe[$name]
            Set-ProcessEnvironmentValue -Name $name -Value $(if ($previous.Present) { $previous.Value } else { $null })
        }
    }

    $environmentProbe = @('KERMINAL_AGENT_CONTINUITY_TEST_A', 'KERMINAL_AGENT_CONTINUITY_TEST_B', 'KERMINAL_ACCEPTANCE_PTY_PROBE', 'KERMINAL_ACCEPTANCE_PWSH_REAL', 'KERMINAL_ACCEPTANCE_PWSH_ALIAS', 'KERMINAL_ACCEPTANCE_UI_SCALE')
    $originalProbe = Get-ProcessEnvironmentSnapshot -Names $environmentProbe
    try {
        foreach ($mode in @('absent', 'empty', 'value')) {
            foreach ($name in $environmentProbe) {
                $value = switch ($mode) { 'absent' { $null } 'empty' { '' } 'value' { "original-$name" } }
                Set-ProcessEnvironmentValue -Name $name -Value $value
            }
            $snapshot = Get-ProcessEnvironmentSnapshot -Names $environmentProbe
            foreach ($name in $environmentProbe) {
                Assert-True ($snapshot[$name].Present -eq ($mode -ne 'absent')) "Cannot establish $mode state for $name"
                Set-ProcessEnvironmentValue -Name $name -Value 'child-value'
            }
            foreach ($name in $environmentProbe) {
                $previous = $snapshot[$name]
                Set-ProcessEnvironmentValue -Name $name -Value $(if ($previous.Present) { $previous.Value } else { $null })
            }
            $restored = Get-ProcessEnvironmentSnapshot -Names $environmentProbe
            foreach ($name in $environmentProbe) {
                Assert-True ($restored[$name].Present -eq $snapshot[$name].Present -and
                    $restored[$name].Value -ceq $snapshot[$name].Value) "Environment restoration failed: $mode $name"
            }
        }
    }
    finally {
        foreach ($name in $environmentProbe) {
            $previous = $originalProbe[$name]
            Set-ProcessEnvironmentValue -Name $name -Value $(if ($previous.Present) { $previous.Value } else { $null })
        }
    }

    $probeStderr = Join-Path $testRoot 'probe-stderr.log'
    Write-Utf8 -Path $probeStderr -Content (@(
        'unrelated sensitive line C:\secret\cmd.exe --token abc',
        'KERMINAL_ACCEPTANCE_PTY_PROBE stage=create_process raw_os_error=5 secret=C:\secret\cmd.exe',
        'KERMINAL_ACCEPTANCE_PTY_PROBE stage=create_process raw_os_error=5',
        'another line'
    ) -join "`n")
    $probeLine = Get-AgentContinuityPtyProbeLine -StderrPath $probeStderr
    Assert-True ($probeLine -ceq 'KERMINAL_ACCEPTANCE_PTY_PROBE stage=create_process raw_os_error=5') 'PTY probe line was not extracted or an extra-field line was accepted.'
    Assert-True (-not $probeLine.Contains('secret') -and -not $probeLine.Contains('token')) 'PTY probe line leaked unrelated stderr.'
    $badProbeStderr = Join-Path $testRoot 'probe-bad.log'
    Write-Utf8 -Path $badProbeStderr -Content 'KERMINAL_ACCEPTANCE_PTY_PROBE stage=create_process raw_os_error=5 secret=C:\secret\cmd.exe'
    Assert-True ($null -eq (Get-AgentContinuityPtyProbeLine -StderrPath $badProbeStderr)) 'PTY probe must reject a same-prefix line with extra fields.'
    [IO.File]::Delete($probeStderr)
    [IO.File]::Delete($badProbeStderr)

    # The matrix log only accepts fixed shell/result/UUID/close enums; probe lines are associated in order with the nearest start label.
    # Extra fields after the same prefix, unknown shells or non-UUID sessions must all be dropped, preventing sensitive tails from entering the report.
    $matrixStderr = Join-Path $testRoot 'matrix-stderr.log'
    Write-Utf8 -Path $matrixStderr -Content (@(
        'unrelated sensitive line C:\secret\cmd.exe --token abc',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=cmd result=start',
        'KERMINAL_ACCEPTANCE_PTY_PROBE stage=create_process raw_os_error=5',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=cmd result=failed',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=powershell result=start',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=powershell result=ok session=00000000-0000-0000-0000-000000000000',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=powershell close=ok',
        'KERMINAL_ACCEPTANCE_PTY_PROBE stage=create_process raw_os_error=-1073283067',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=pwsh_real result=start',
        'KERMINAL_ACCEPTANCE_PTY_PROBE stage=job raw_os_error=unknown',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=pwsh_real result=timeout',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=pwsh_alias result=skipped',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=pwsh_alias result=cancelled',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=powershell close=failed',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=cmd result=ok session=00000000-0000-0000-0000-000000000000 secret=C:\secret\cmd.exe',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=cmd result=ok session=not-a-uuid',
        'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=unknown result=ok',
        'KERMINAL_ACCEPTANCE_PTY_PROBE stage=create_process raw_os_error=5 secret=C:\secret\cmd.exe'
    ) -join "`n")
    $matrix = Get-AgentContinuityPtyMatrix -StderrPath $matrixStderr
    Assert-True (@($matrix.lines).Count -eq 10) 'PTY matrix lines were not strictly filtered.'
    Assert-True (@($matrix.probes).Count -eq 3) 'PTY matrix probe association count is unexpected.'
    Assert-True ([string]$matrix.probes[0].shell -ceq 'cmd') 'First probe must associate with cmd.'
    Assert-True ($null -eq $matrix.probes[1].shell) 'A probe after close must not inherit the previous shell label.'
    Assert-True ([string]$matrix.probes[2].shell -ceq 'pwsh_real') 'Third probe must associate with pwsh_real.'
    Assert-True (-not ((@($matrix.lines) -join "`n").Contains('secret'))) 'PTY matrix leaked unrelated stderr.'
    Assert-True (@($matrix.lines | Where-Object { $_ -ceq 'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=pwsh_alias result=skipped' }).Count -eq 1) 'PTY matrix skipped line is missing.'
    Assert-True (@($matrix.lines | Where-Object { $_ -ceq 'KERMINAL_ACCEPTANCE_PTY_MATRIX shell=powershell close=failed' }).Count -eq 1) 'PTY matrix close failure line is missing.'
    [IO.File]::Delete($matrixStderr)

    $runRoot = Join-Path $testRoot 'run'
    $outputDirectory = Join-Path $runRoot 'output'
    $configDirectory = Join-Path $outputDirectory 'config'
    $profilesDirectory = Join-Path $configDirectory 'profiles'
    [void][IO.Directory]::CreateDirectory($profilesDirectory)
    $testShell = 'C:\Program Files\PowerShell\7\pwsh.exe'
    Write-Utf8 -Path (Join-Path $profilesDirectory 'agent-continuity-local.toml') -Content (@(
        'schema_version = 1',
        'id = "agent-continuity-local"',
        'name = "Agent Continuity Local"',
        ('shell = "' + $testShell.Replace('\', '\\') + '"'),
        'args = ["-NoLogo", "-NoProfile"]',
        'env = {}',
        ('cwd = "' + $outputDirectory.Replace('\', '\\') + '"'),
        'is_default = true',
        'sort_order = 0',
        'created_at = "0"',
        'updated_at = "0"'
    ) -join "`n")
    $operations = @(
        'agent-continuity-launcher-ready',
        'agent-continuity-started',
        'agent-continuity-inactive-output',
        'agent-continuity-native-window-activity-output',
        'agent-continuity-landing-light',
        'agent-continuity-landing-system',
        'agent-continuity-landing-dark',
        'agent-continuity-native-window-activity-landing',
        'agent-continuity-history-continued',
        'agent-continuity-draft-before-switch',
        'agent-continuity-native-window-activity-draft',
        'agent-continuity-other-tab-active',
        'agent-continuity-hidden-output-observed',
        'agent-continuity-returned',
        'agent-continuity-resumed-input',
        'agent-continuity-entry-new-chat',
        'agent-continuity-exited',
        'agent-continuity-entry-after-exit-direct-create',
        'agent-continuity-same-tab-second-pane-ready',
        'agent-continuity-same-tab-focus-switched',
        'agent-continuity-same-tab-continuity-preserved',
        'agent-continuity-same-tab-second-pane-reclaimed',
        'agent-continuity-history-fixed-viewport'
    )
    $writePng = {
        param([string]$Path)
        # Build only the minimal PNG header the validator needs; pixels are not decoded, nor is this claimed to be a real rendered image.
        $bytes = [byte[]]::new(33)
        foreach ($pair in @(@(0, 137), @(1, 80), @(2, 78), @(3, 71), @(4, 13), @(5, 10), @(6, 26), @(7, 10))) {
            $bytes[$pair[0]] = [byte]$pair[1]
        }
        $bytes[11] = 13
        $bytes[12] = 73
        $bytes[13] = 72
        $bytes[14] = 68
        $bytes[15] = 82
        $bytes[19] = 1
        $bytes[23] = 1
        [IO.File]::WriteAllBytes($Path, $bytes)
    }
    $functional = @()
    foreach ($operation in $operations) {
        & $writePng (Join-Path $outputDirectory "functional-$operation.png")
        $functional += [pscustomobject]@{
            operation = $operation
            outcome = 'fixture-outcome'
            evidence = [pscustomobject]@{
                file = "functional-$operation.png"
                width = 1
                height = 1
                pixelSha256 = ('0' * 64)
            }
        }
    }
    $newReport = {
        [pscustomobject]@{
            schemaVersion = 6
            captureMode = 'native_local_agent_continuity_same_tab_split_without_fixture'
            captureBackend = 'native_window_render_to_image'
            fixtureHostId = 'agent-continuity-local'
            fixtureHostKeyPolicy = 'not_applicable_local_profile_without_remote_fixture'
            windowVisible = $false
            requestedWindowWidth = 1440
            requestedWindowHeight = 900
            windowWidth = 1440.0
            windowHeight = 900.0
            configDirectory = $configDirectory
            fixtureConfigSource = $configDirectory
            nativeIsolation = [pscustomobject]@{
                platformSupported = $true
                uiThreadId = 77
                uiThreadDesktopName = 'KerminalRail-settings-agent-test'
                inputDesktopName = 'Default'
                processId = 1234
                isolationProven = $true
            }
            themes = @()
            functional = $functional
        }
    }
    $report = & $newReport
    Assert-AgentContinuityReport -Report $report -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory `
        -DesktopName 'KerminalRail-settings-agent-test' -ProcessId 1234 -Width 1440 -Height 900
    Assert-AgentContinuityDirectories -RunDirectory $runRoot -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory -ShellPath $testShell

    $bad = & $newReport
    $bad.captureMode = 'hidden-native-window'
    Assert-Throws { Assert-AgentContinuityReport -Report $bad -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory `
        -DesktopName 'KerminalRail-settings-agent-test' -ProcessId 1234 -Width 1440 -Height 900 } 'captureMode'
    $bad = & $newReport
    $bad.functional = @($functional + $functional[0])
    Assert-Throws { Assert-AgentContinuityReport -Report $bad -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory `
        -DesktopName 'KerminalRail-settings-agent-test' -ProcessId 1234 -Width 1440 -Height 900 } 'checkpoint count'
    $removedEvidence = Join-Path $outputDirectory 'functional-agent-continuity-started.png'
    [IO.File]::Delete($removedEvidence)
    Assert-Throws { Assert-AgentContinuityReport -Report $report -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory `
        -DesktopName 'KerminalRail-settings-agent-test' -ProcessId 1234 -Width 1440 -Height 900 } 'evidence is missing'
    & $writePng $removedEvidence

    [void][IO.Directory]::CreateDirectory((Join-Path $configDirectory 'hosts'))
    Assert-Throws { Assert-AgentContinuityDirectories -RunDirectory $runRoot -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory -ShellPath $testShell } 'contains hosts'
    [IO.Directory]::Delete((Join-Path $configDirectory 'hosts'))
    [void][IO.Directory]::CreateDirectory((Join-Path $outputDirectory 'agent-continuity-leftover'))
    Assert-Throws { Assert-AgentContinuityDirectories -RunDirectory $runRoot -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory -ShellPath $testShell } 'was not cleaned'
    [IO.Directory]::Delete((Join-Path $outputDirectory 'agent-continuity-leftover'))
}
finally {
    if (Test-Path -LiteralPath $testRoot) {
        Remove-Item -LiteralPath $testRoot -Recurse -Force
    }
}

Write-Host 'agent-continuity-native.ps1 static tests passed.'
