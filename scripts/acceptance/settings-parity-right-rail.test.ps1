# @author kongweiguang
# Pure in-memory regression for the right-rail outer entry and inner isolation assertions; starts no app, real window or out-of-repo process,
# and the pwsh child process verifies PSModulePath sequence behavior under a controlled temp HOME and then exits immediately.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-True {
    # Keep the location of the first failed assertion so later synthetic samples do not mask the cause.
    # @author kongweiguang
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Assert-Failure {
    # Check the target rejection reason; missing functions, syntax errors or other exceptions cannot pose as a passing regression.
    # @author kongweiguang
    param([scriptblock]$Action, [string]$Expected, [string]$Case)
    $failure = $null
    try { & $Action } catch { $failure = $_.Exception.Message }
    Assert-True ($null -ne $failure -and $failure.Contains($Expected)) "Case $Case expected '$Expected'; actual: $failure"
}

function Restore-ProcessEnvironment {
    # [Environment]::SetEnvironmentVariable's [string] parameter binds $null as an empty string, turning originally-unset
    # into set-but-empty; under GetEnvironmentVariable the two return $null and '' respectively. To truly restore
    # the pre-entry process environment, unset items must be deleted with Remove-Item; only set items get their original value written back.
    # @author kongweiguang
    param([hashtable]$Snapshot)

    foreach ($name in $Snapshot.Keys) {
        if ($null -eq $Snapshot[$name]) {
            Remove-Item -LiteralPath ("Env:" + $name) -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable([string]$name, [string]$Snapshot[$name], 'Process')
        }
    }
}

function Get-IsolationFunctions {
    # Extract the function under test from the repo script by AST, avoiding executing the script body; any anchor drift fails directly.
    # @author kongweiguang
    param([string]$Path, [string[]]$Names)
    $tokens = $null; $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile($Path, [ref]$tokens, [ref]$errors)
    Assert-True ($errors.Count -eq 0) "Isolation script does not parse: $Path"
    $parts = [Collections.Generic.List[string]]::new()
    foreach ($name in $Names) {
        $found = @($ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $name }, $true))
        Assert-True ($found.Count -eq 1) "Function missing or ambiguous in ${Path}: $name"
        $parts.Add($found[0].Extent.Text)
    }
    return ($parts -join "`n")
}

$wrapperPath = Join-Path $PSScriptRoot 'settings-parity-right-rail.ps1'
$innerPath = Join-Path $PSScriptRoot 'settings-parity.ps1'
Assert-True ([IO.File]::Exists($wrapperPath)) 'Right-rail wrapper is missing.'
Assert-True ([IO.File]::Exists($innerPath)) 'Shared settings-parity script is missing.'

# ── 1. Wrapper parameter binding main path: Assert-RightRailHost is no longer Mandatory string ──
# With -File an omitted optional [string] binds as an empty string; Mandatory string would reject the empty string and make the
# documented entry of omitting -RightRailPowerShell inevitably fail (P1-1).
$wrapperFunctions = Get-IsolationFunctions -Path $wrapperPath -Names @('Assert-RightRailHost', 'Assert-RightRailLaunchArguments')
. ([scriptblock]::Create($wrapperFunctions))
$hostAst = [System.Management.Automation.Language.Parser]::ParseInput(
    (Get-IsolationFunctions -Path $wrapperPath -Names @('Assert-RightRailHost')), [ref]$null, [ref]$null)
$hasMandatoryString = @($hostAst.FindAll({
    param($node) $node -is [System.Management.Automation.Language.ParameterAst] -and
    $node.Name.VariablePath.UserPath -ceq 'RequestedPowerShell' -and
    @($node.Attributes | Where-Object { $_.TypeName.FullName -match 'Mandatory' }).Count -gt 0
}, $true)).Count
Assert-True ($hasMandatoryString -eq 0) 'Assert-RightRailHost must not declare Mandatory on RequestedPowerShell; -File omits bind as empty string.'
$trusted = Assert-RightRailHost -RequestedPowerShell ''
Assert-True ($trusted.Equals([IO.Path]::GetFullPath([Environment]::ProcessPath), [StringComparison]::OrdinalIgnoreCase)) 'Omitted -RightRailPowerShell must fall back to the current pwsh executable.'
Assert-Failure { Assert-RightRailHost -RequestedPowerShell 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' } 'cannot prove the requested PowerShell version' 'different explicit pwsh is rejected'

# ── 2. Startup argument guard: classify by the host-measured switch table, only before the first -File ──
# The host (measured on 7.6.9) parses with an explicit switch table: -c/-co/-com/-comm/-comma are accepted as Command,
# -fi/-f, -nop, -noni are likewise recognized, while -n/-no/-commandw/-set/-m are rejected by the host as usage errors;
# so the guard must enumerate host-measured acceptable abbreviations, not derive with startsWith (derivation would judge -c
# as ambiguous and allow it, while the host really executed Command). Colon forms are rejected wholesale by the host (exit code 64) and need no guard;
# after -File are script arguments that do not take part in switch classification, otherwise valid launches would be wrongly rejected.
$launchGuardSource = Get-IsolationFunctions -Path $wrapperPath -Names @('Assert-RightRailLaunchArguments')
Assert-True ($launchGuardSource.Contains('ToLowerInvariant()')) 'Launch-argument guard must compare case-insensitively; uppercase variants would bypass the reject list.'
Assert-True ($launchGuardSource.Contains("'-comm' = 'command'") -and $launchGuardSource.Contains("'-c' = 'command'")) 'Launch-argument guard must map the host-accepted -comm/-c abbreviations to Command.'
Assert-True ($launchGuardSource.Contains("'-enc' = 'encodedcommand'") -and $launchGuardSource.Contains("'-ec' = 'encodedcommand'")) 'Launch-argument guard must map the host-accepted -enc/-ec abbreviations to EncodedCommand.'
Assert-True ($launchGuardSource.Contains("'-i' = 'interactive'") -and $launchGuardSource.Contains("'-int' = 'interactive'")) 'Launch-argument guard must map the host-accepted -i/-int abbreviations to Interactive.'
Assert-True ($launchGuardSource.Contains("'-ep' = 'executionpolicy'")) 'Launch-argument guard must map the host-accepted -ep abbreviation to ExecutionPolicy.'
Assert-True ($launchGuardSource.Contains("'-fi' = 'file'")) 'Launch-argument guard must map the host-accepted -fi abbreviation to File.'
Assert-True ($launchGuardSource.Contains("'-nop' = 'noprofile'")) 'Launch-argument guard must map the host-accepted -nop abbreviation to NoProfile.'
Assert-True ($launchGuardSource.Contains("'-noe' = 'noexit'")) 'Launch-argument guard must map the host-accepted -noe abbreviation to NoExit.'
Assert-True ($launchGuardSource.Contains("'-commandw' = 'commandwithargs'")) 'Launch-argument guard must map the host-accepted -commandw abbreviation to CommandWithArgs.'
# -ExecutionPolicy/-WorkingDirectory etc. eat the next token; the guard must skip values before classifying,
# otherwise a value named -Interactive would be misjudged (though the host rejects that value, the guard should not rely on host errors).
Assert-True ($launchGuardSource.Contains('$skipValueIndex') -and $launchGuardSource.Contains('$valueParameters')) 'Launch-argument guard must skip value tokens of value-taking parameters before classifying switches.'

# ── 2b. Guard real launch behavior: a real pwsh starts a sandbox copy containing only the guard function ──
# Sandbox script = guard function extracted from the wrapper by AST + calling the guard with its own $PSCommandPath,
# without environment rebuild or inner launch, so no app or real window starts. The -File target in the sandbox is
# the sandbox itself, requiring no guard logic changes and preserving real command-line semantics fully.
$guardSandbox = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-right-rail-guard-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($guardSandbox)
try {
    $sandboxWrapper = Join-Path $guardSandbox 'settings-parity-right-rail.ps1'
    $sandboxSource = @"
`$ErrorActionPreference = 'Stop'
$launchGuardSource
Assert-RightRailLaunchArguments -ScriptPath `$PSCommandPath
Write-Output 'GUARD-PASSED'
"@
    [IO.File]::WriteAllText($sandboxWrapper, $sandboxSource, [Text.UTF8Encoding]::new($false))
    function Invoke-GuardCase {
        # Launch the sandbox wrapper for real with a full argument line, returning (exitCode, output, timedOut). Stdin is redirected
        # with a timeout to avoid any interactive wait hanging the test process; output is read asynchronously rather than with event handlers,
        # because event handler scriptblocks have no runspace on thread pool threads. On timeout kill the process tree first, the pipe closes accordingly,
        # and guard messages already written can still be read -- exactly the evidence the -NoExit form should keep.
        # @author kongweiguang
        param([string]$Label, [string]$Arguments, [int]$TimeoutMs = 60000)
        $psi = [Diagnostics.ProcessStartInfo]::new()
        $psi.FileName = (Join-Path $PSHOME 'pwsh.exe')
        $psi.Arguments = $Arguments
        $psi.UseShellExecute = $false
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.RedirectStandardInput = $true
        $psi.WorkingDirectory = $guardSandbox
        $p = [Diagnostics.Process]::new()
        $p.StartInfo = $psi
        [void]$p.Start()
        $stdoutTask = $p.StandardOutput.ReadToEndAsync()
        $stderrTask = $p.StandardError.ReadToEndAsync()
        $timedOut = -not $p.WaitForExit($TimeoutMs)
        if ($timedOut) {
            $p.Kill($true)
            [void]$p.WaitForExit(10000)
        }
        # After the process exits or is killed the pipe closes and the read task must complete; a bounded wait prevents abnormal leftovers.
        [void][Threading.Tasks.Task]::WaitAll(@($stdoutTask, $stderrTask), 10000)
        $exitCode = if ($timedOut) { $null } else { $p.ExitCode }
        $output = ($stdoutTask.Result + $stderrTask.Result)
        $p.Dispose()
        return [pscustomobject]@{ Label = $Label; ExitCode = $exitCode; TimedOut = $timedOut; Output = $output }
    }
    $sandboxTarget = '-File "' + $sandboxWrapper + '"'
    # Safe valid entries: full names, abbreviations and case variants must all pass.
    $pass = Invoke-GuardCase 'full-form' ('-NoProfile -NonInteractive ' + $sandboxTarget)
    Assert-True ($pass.ExitCode -eq 0 -and $pass.Output.Contains('GUARD-PASSED')) "Safe full-form launch must pass the guard: $($pass.Output)"
    $passAbbrev = Invoke-GuardCase 'abbrev-form' ('-NoPro -NonI -fi "' + $sandboxWrapper + '"')
    Assert-True ($passAbbrev.ExitCode -eq 0 -and $passAbbrev.Output.Contains('GUARD-PASSED')) "Abbreviated -NoPro -NonI -fi launch must pass the guard: $($passAbbrev.Output)"
    $passCase = Invoke-GuardCase 'case-form' ('-NOPROFILE -NONINTERACTIVE -FILE "' + $sandboxWrapper + '"')
    Assert-True ($passCase.ExitCode -eq 0 -and $passCase.Output.Contains('GUARD-PASSED')) "Uppercase launch must pass the guard: $($passCase.Output)"
    $passArgs = Invoke-GuardCase 'script-args' ('-NoProfile -NonInteractive ' + $sandboxTarget + ' -Interactive -ec x -WorkbenchOnly')
    Assert-True ($passArgs.ExitCode -eq 0 -and $passArgs.Output.Contains('GUARD-PASSED')) "Arguments after -File are script parameters and must not be classified as switches: $($passArgs.Output)"
    # When -EncodedCommand and -File are both present, -File overrides the former (measured: the host runs the script normally),
    # so the guard must allow it rather than rejecting it as inline execution, otherwise valid launches would be wrongly rejected.
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes('Write-Output INLINE'))
    $passEncoded = Invoke-GuardCase 'encoded-then-file' ('-NoProfile -NonInteractive -EncodedCommand ' + $encoded + ' ' + $sandboxTarget)
    Assert-True ($passEncoded.ExitCode -eq 0 -and $passEncoded.Output.Contains('GUARD-PASSED') -and -not $passEncoded.Output.Contains('INLINE')) "-EncodedCommand followed by -File must reach the script (host gives -File precedence): $($passEncoded.Output)"
    # Real guard rejection: in these forms the script really runs, so the guard message must appear and the exit code must be non-zero.
    $rejectInteractiveBeforeFile = Invoke-GuardCase 'interactive-before-file' ('-NoProfile -NonInteractive -i ' + $sandboxTarget)
    Assert-True ($rejectInteractiveBeforeFile.ExitCode -ne 0 -and $rejectInteractiveBeforeFile.Output.Contains('must not be launched interactively')) "-i before -File must be rejected: $($rejectInteractiveBeforeFile.Output)"
    $rejectInteractiveCase = Invoke-GuardCase 'interactive-uppercase' ('-NoProfile -NonInteractive -INTERACTIVE ' + $sandboxTarget)
    Assert-True ($rejectInteractiveCase.ExitCode -ne 0 -and $rejectInteractiveCase.Output.Contains('must not be launched interactively')) "Uppercase -INTERACTIVE must be rejected: $($rejectInteractiveCase.Output)"
    $rejectEp = Invoke-GuardCase 'abbrev-executionpolicy' ('-NoProfile -NonInteractive -ep Bypass ' + $sandboxTarget)
    Assert-True ($rejectEp.ExitCode -ne 0 -and $rejectEp.Output.Contains('execution policy')) "Abbreviated -ep must be rejected: $($rejectEp.Output)"
    # -NoExit keeps the host alive after the script (and guard) ends, so the criterion is the guard message was written and the process did not
    # exit on its own, not an ordinary non-zero exit; this is exactly the form that hangs the outer StartProbe and must be rejected.
    $rejectNoExit = Invoke-GuardCase 'noexit' ('-NoProfile -NonInteractive -NoExit ' + $sandboxTarget) 20000
    Assert-True ($rejectNoExit.TimedOut -and $rejectNoExit.Output.Contains('must exit after -File')) "-NoExit must be rejected before the host stays alive: timedOut=$($rejectNoExit.TimedOut) out=$($rejectNoExit.Output)"
    $rejectNoExitAbbrev = Invoke-GuardCase 'noexit-abbrev' ('-NoProfile -NonInteractive -noe ' + $sandboxTarget) 20000
    Assert-True ($rejectNoExitAbbrev.TimedOut -and $rejectNoExitAbbrev.Output.Contains('must exit after -File')) "-noe must be rejected before the host stays alive: timedOut=$($rejectNoExitAbbrev.TimedOut) out=$($rejectNoExitAbbrev.Output)"
    # The documented main entry is pwsh -NoProfile -File ... (see business docs), while the inner script is started explicitly
    # with -NonInteractive by the wrapper, so outer interactivity does not affect isolation; the guard therefore only forces -NoProfile,
    # missing -NonInteractive must be allowed, and explicit -Interactive is still rejected.
    $passNoNonInteractive = Invoke-GuardCase 'documented-entry' ('-NoProfile ' + $sandboxTarget)
    Assert-True ($passNoNonInteractive.ExitCode -eq 0 -and $passNoNonInteractive.Output.Contains('GUARD-PASSED')) "Documented entry `pwsh -NoProfile -File` must pass the guard: $($passNoNonInteractive.Output)"
    $rejectNoProfile = Invoke-GuardCase 'missing-noprofile' ('-NonInteractive ' + $sandboxTarget)
    Assert-True ($rejectNoProfile.ExitCode -ne 0 -and $rejectNoProfile.Output.Contains('-NoProfile before -File')) "Missing -NoProfile must be rejected: $($rejectNoProfile.Output)"
    # Colon forms are rejected wholesale by the host (usage error, exit code 64) and the script never starts; so the guard need not
    # classify them; this pins the host fact, avoiding reading guard-allows as colon forms are safe.
    $colonForm = Invoke-GuardCase 'colon-form-host-rejected' ('-NoProfile -NonInteractive -command:x ' + $sandboxTarget)
    Assert-True ($colonForm.ExitCode -eq 64 -and -not $colonForm.Output.Contains('GUARD-PASSED')) "Colon forms must be rejected by the host before the script runs (exit 64): $($colonForm.Output)"
    # The host executes -Command before entering the script, so the in-script guard is unreachable; this only pins the host fact inline code ran,
    # script did not run, not claiming the guard prevented it.
    $inlineCommand = Invoke-GuardCase 'inline-command-limitation' ('-NoProfile -NonInteractive -comm "Write-Output INLINE" ' + $sandboxTarget)
    Assert-True ($inlineCommand.Output.Contains('INLINE') -and -not $inlineCommand.Output.Contains('GUARD-PASSED')) "-Command runs inline code before the script; the in-script guard cannot observe it: $($inlineCommand.Output)"
} finally {
    Remove-Item -LiteralPath $guardSandbox -Recurse -Force
}

# ── 2c. Guard static boundary: colon forms do not take part in classification (host already rejected), -File target validation still exists ──
Assert-True ($launchGuardSource.Contains("Contains(':')")) 'Colon forms are rejected by the host itself; the guard must not classify them as normal switches.'
Assert-True ($launchGuardSource.Contains('unexpected -File target')) 'The -File target identity check must remain.'

# ── 2d. Success-path log retention: move only paths owned by this run, failure does not flip the verdict to success ──
# The wrapper deletes the outer root on success; without also moving outer stdout/stderr into the run root evidence directory,
# the inner console raw output disappears with the directory. That function only handles paths already checked for ownership and reparse,
# and move failure returns the reason without throwing -- failing to append evidence cannot flip acceptance to success or failure.
$logMoveSource = Get-IsolationFunctions -Path $wrapperPath -Names @('Assert-OwnedRunRootPath', 'Move-RightRailOuterLogs')
. ([scriptblock]::Create($logMoveSource))
$wrapperText = [IO.File]::ReadAllText($wrapperPath)
Assert-True ($wrapperText.Contains('Move-RightRailOuterLogs -RunRoot $runRoot')) 'The wrapper finally block must preserve outer logs into the owned run root on the success path.'
# The failure/forced-abort evidence policy is unchanged: the inner .runner- directory and stderr printing are diagnostic basis, and the outer layer
# only deletes its own outer root. The move must be explicitly constrained by -not $forcedAbort, otherwise future changes would move logs on
# failure paths and break the existing policy.
Assert-True ($wrapperText.Contains('if (-not $forcedAbort -and [IO.Directory]::Exists($runRoot)) {')) 'Outer log preservation must stay gated on the success path (-not $forcedAbort).'
$logProbeRoot = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-right-rail-logs-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($logProbeRoot)
try {
    $diagRoot = Join-Path $logProbeRoot 'target\diagnostics\settings-parity'
    $runRoot = Join-Path $diagRoot 'run-log-test'
    $outerRoot = Join-Path $diagRoot 'outer-log-test'
    foreach ($dir in @($runRoot, $outerRoot)) { [void][IO.Directory]::CreateDirectory($dir) }
    $stdoutPath = Join-Path $outerRoot 'outer-stdout.log'
    $stderrPath = Join-Path $outerRoot 'outer-stderr.log'
    [IO.File]::WriteAllText($stdoutPath, "stdout-payload`n", [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText($stderrPath, "stderr-payload`n", [Text.UTF8Encoding]::new($false))
    $moved = Move-RightRailOuterLogs -RunRoot $runRoot -DiagnosticsRoot $diagRoot -StdoutPath $stdoutPath -StderrPath $stderrPath
    Assert-True ($null -eq $moved.failure) "Success path must move both outer logs: $($moved.failure)"
    Assert-True ($moved.moved.Count -eq 2) 'Success path must report both moved logs.'
    $movedStdout = Join-Path $runRoot 'outer-stdout.log'
    $movedStderr = Join-Path $runRoot 'outer-stderr.log'
    Assert-True ([IO.File]::Exists($movedStdout) -and [IO.File]::Exists($movedStderr)) 'Moved logs must exist under the run root with the outer- prefix.'
    Assert-True ([IO.File]::ReadAllText($movedStdout).Contains('stdout-payload')) 'Moved stdout must keep its original content.'
    Assert-True ([IO.File]::ReadAllText($movedStderr).Contains('stderr-payload')) 'Moved stderr must keep its original content.'
    Assert-True (-not [IO.File]::Exists($stdoutPath) -and -not [IO.File]::Exists($stderrPath)) 'Originals must be gone after a successful move.'

    # Cleanup/move failure: refuse to overwrite when the target exists, keep the source file, and return the failure honestly instead of throwing.
    [IO.File]::WriteAllText($stdoutPath, "second-stdout`n", [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText($stderrPath, "second-stderr`n", [Text.UTF8Encoding]::new($false))
    $collision = Move-RightRailOuterLogs -RunRoot $runRoot -DiagnosticsRoot $diagRoot -StdoutPath $stdoutPath -StderrPath $stderrPath
    Assert-True ($null -ne $collision.failure -and $collision.failure.Contains('Refusing to replace existing evidence log')) "Existing evidence must not be overwritten: $($collision.failure)"
    Assert-True ([IO.File]::Exists($stdoutPath) -and [IO.File]::Exists($stderrPath)) 'Failed move must keep the source logs for diagnosis.'
    Assert-True ([IO.File]::ReadAllText($movedStdout).Contains('stdout-payload')) 'Failed move must not modify the existing evidence file.'

    # Ownership check failure: no file may be moved when the target run root is outside the diagnostics root.
    $escapedRunRoot = Join-Path $logProbeRoot 'escaped-run'
    [void][IO.Directory]::CreateDirectory($escapedRunRoot)
    $escaped = Move-RightRailOuterLogs -RunRoot $escapedRunRoot -DiagnosticsRoot $diagRoot -StdoutPath $stdoutPath -StderrPath $stderrPath
    Assert-True ($null -ne $escaped.failure -and $escaped.failure.Contains('escaped the owned diagnostics root')) "Run root outside the diagnostics root must be refused: $($escaped.failure)"
    Assert-True ([IO.File]::Exists($stdoutPath) -and [IO.File]::Exists($stderrPath)) 'Refused move must leave the source logs untouched.'

    # Missing source file: not a failure, and no empty file should be created.
    $emptyRoot = Join-Path $diagRoot 'run-empty'
    [void][IO.Directory]::CreateDirectory($emptyRoot)
    $empty = Move-RightRailOuterLogs -RunRoot $emptyRoot -DiagnosticsRoot $diagRoot -StdoutPath (Join-Path $outerRoot 'absent-stdout.log') -StderrPath (Join-Path $outerRoot 'absent-stderr.log')
    Assert-True ($null -eq $empty.failure -and $empty.moved.Count -eq 0) 'Missing outer logs must be a no-op, not a failure.'
    Assert-True (@([IO.Directory]::GetFileSystemEntries($emptyRoot)).Count -eq 0) 'Missing outer logs must not create empty evidence files.'
} finally {
    if (Test-Path -LiteralPath $logProbeRoot) { Remove-Item -LiteralPath $logProbeRoot -Recurse -Force }
}

# ── 3. Three-segment PSModulePath whitelist for inner isolation assertions (P1-2) ──
# The pwsh child process pads missing default paths into three segments (controlled user; system; PSHOME) and keeps the preset full sequence verbatim;
# a single-entry assertion always fails. The inner assertion is changed to an exact three-segment whitelist, with real user paths outside it.
$innerFunctions = Get-IsolationFunctions -Path $innerPath -Names @('Assert-NoReparseComponent', 'Assert-RightRailOuterIsolation')
Assert-True ($innerFunctions.Contains('actualModuleEntries.Count -ne 3')) 'Outer isolation must assert exactly the controlled user/system/PSHOME module sequence.'
Assert-True (-not $innerFunctions.Contains('$psHome =')) 'Do not assign $psHome; it collides with the constant automatic variable $PSHOME.'
Assert-True (-not $innerFunctions.Contains('$home =')) 'Do not assign $home; it collides with the read-only automatic variable $HOME.'
Assert-True ($innerFunctions.Contains('$runningPsHome =')) 'Running PSHOME must be captured under a non-colliding name.'

# ── 4. Run inner assertions for real under a controlled HOME: three-segment sequence passes, real user paths and extra segments are rejected ──
$probeRoot = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-right-rail-parity-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($probeRoot)
try {
    $diagRoot = Join-Path $probeRoot 'target\diagnostics\settings-parity'
    $outerRoot = Join-Path $diagRoot 'outer-test'
    $homeDir = Join-Path $outerRoot 'home'
    foreach ($dir in @(
            (Join-Path $homeDir 'Documents\PowerShell\Modules'),
            (Join-Path $homeDir 'AppData\Roaming'),
            (Join-Path $homeDir 'AppData\Local'),
            (Join-Path $outerRoot 'temp'),
            (Join-Path $outerRoot 'program-data'),
            (Join-Path $outerRoot 'public'),
            (Join-Path $probeRoot 'scripts\acceptance'))) {
        [void][IO.Directory]::CreateDirectory($dir)
    }
    $trustedModules = [IO.Path]::GetFullPath([IO.Path]::Combine($PSHOME, 'Modules'))
    foreach ($module in @('PSReadLine', 'Microsoft.PowerShell.Utility', 'Microsoft.PowerShell.Management')) {
        Assert-True ([IO.Directory]::Exists([IO.Path]::Combine($trustedModules, $module))) "Running pwsh trusted modules are incomplete: $module"
    }
    $systemModulesRoot = [IO.Path]::GetFullPath(
        [IO.Path]::Combine([Environment]::GetFolderPath([Environment+SpecialFolder]::ProgramFiles), 'PowerShell', 'Modules'))
    $sequence = (Join-Path $homeDir 'Documents\PowerShell\Modules') + ';' + $systemModulesRoot + ';' + $trustedModules
    $previous = @{}
    foreach ($name in @('KERMINAL_RIGHT_RAIL_OUTER_ROOT', 'KERMINAL_RIGHT_RAIL_TRUSTED_MODULES', 'PSModulePath',
            'USERPROFILE', 'HOME', 'HOMEDRIVE', 'HOMEPATH', 'APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP', 'TMPDIR', 'ProgramData', 'PUBLIC')) {
        $previous[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }
    # Dot-source the functions, set the controlled environment, then run assertions; finally restores all process environment variables.
    . ([scriptblock]::Create($innerFunctions))
    try {
        [Environment]::SetEnvironmentVariable('KERMINAL_RIGHT_RAIL_OUTER_ROOT', $outerRoot, 'Process')
        [Environment]::SetEnvironmentVariable('KERMINAL_RIGHT_RAIL_TRUSTED_MODULES', $trustedModules, 'Process')
        [Environment]::SetEnvironmentVariable('PSModulePath', $sequence, 'Process')
        [Environment]::SetEnvironmentVariable('USERPROFILE', $homeDir, 'Process')
        [Environment]::SetEnvironmentVariable('HOME', $homeDir, 'Process')
        [Environment]::SetEnvironmentVariable('HOMEDRIVE', [IO.Path]::GetPathRoot($homeDir).TrimEnd('\'), 'Process')
        [Environment]::SetEnvironmentVariable('HOMEPATH', $homeDir.Substring([IO.Path]::GetPathRoot($homeDir).Length - 1), 'Process')
        [Environment]::SetEnvironmentVariable('APPDATA', (Join-Path $homeDir 'AppData\Roaming'), 'Process')
        [Environment]::SetEnvironmentVariable('LOCALAPPDATA', (Join-Path $homeDir 'AppData\Local'), 'Process')
        [Environment]::SetEnvironmentVariable('TEMP', (Join-Path $outerRoot 'temp'), 'Process')
        [Environment]::SetEnvironmentVariable('TMP', (Join-Path $outerRoot 'temp'), 'Process')
        [Environment]::SetEnvironmentVariable('TMPDIR', (Join-Path $outerRoot 'temp'), 'Process')
        [Environment]::SetEnvironmentVariable('ProgramData', (Join-Path $outerRoot 'program-data'), 'Process')
        [Environment]::SetEnvironmentVariable('PUBLIC', (Join-Path $outerRoot 'public'), 'Process')
        Assert-RightRailOuterIsolation -ScriptRoot (Join-Path $probeRoot 'scripts\acceptance')
        # Negative: real user module paths, extra entries and reversed order must all fail closed.
        $realUserModules = [IO.Path]::GetFullPath(
            [IO.Path]::Combine([Environment]::GetFolderPath([Environment+SpecialFolder]::MyDocuments), 'PowerShell', 'Modules'))
        [Environment]::SetEnvironmentVariable('PSModulePath', "$realUserModules;$trustedModules", 'Process')
        Assert-Failure { Assert-RightRailOuterIsolation -ScriptRoot (Join-Path $probeRoot 'scripts\acceptance') } 'must contain exactly the controlled user, system, and PSHOME module entries' 'real user module path is rejected'
        [Environment]::SetEnvironmentVariable('PSModulePath', "$sequence;C:\temp\extra", 'Process')
        Assert-Failure { Assert-RightRailOuterIsolation -ScriptRoot (Join-Path $probeRoot 'scripts\acceptance') } 'must contain exactly the controlled user, system, and PSHOME module entries' 'extra entry is rejected'
        [Environment]::SetEnvironmentVariable('PSModulePath', "$trustedModules;$systemModulesRoot;$(Join-Path $homeDir 'Documents\PowerShell\Modules')", 'Process')
        Assert-Failure { Assert-RightRailOuterIsolation -ScriptRoot (Join-Path $probeRoot 'scripts\acceptance') } 'module entry is not the expected path' 'reordered sequence is rejected'
        [Environment]::SetEnvironmentVariable('KERMINAL_RIGHT_RAIL_OUTER_ROOT', $null, 'Process')
        [Environment]::SetEnvironmentVariable('PSModulePath', $sequence, 'Process')
        Assert-Failure { Assert-RightRailOuterIsolation -ScriptRoot (Join-Path $probeRoot 'scripts\acceptance') } 'must be started through scripts/acceptance/settings-parity-right-rail.ps1' 'missing outer marker is rejected'
    } finally {
        Restore-ProcessEnvironment -Snapshot $previous
    }

    # ── 5. pwsh child process retention of the three-segment sequence: one real launch under a controlled HOME ──
    # This behavior is the measured premise of the whitelist design; the system segment directory may not exist (MSIX install), assertions only check the path.
    # The environment rewrite happens inside a separate try/finally: whether assertions succeed, fail or throw, process-level
    # USERPROFILE/HOME/PSModulePath must be restored to the values before this test entered, so the current user shell
    # is not polluted by leftover controlled paths.
    $childEnvironment = $null
    # For the child process to really run the inner isolation assertions it must also receive the outer markers; section 4's finally already
    # restored them, so they are set again here and restored together in finally, avoiding leaking the controlled environment into the current user shell.
    $childPrevious = @{}
    foreach ($name in @('KERMINAL_RIGHT_RAIL_OUTER_ROOT', 'KERMINAL_RIGHT_RAIL_TRUSTED_MODULES',
            'USERPROFILE', 'HOME', 'HOMEDRIVE', 'HOMEPATH', 'APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP',
            'TMPDIR', 'ProgramData', 'PUBLIC', 'PSModulePath')) {
        $childPrevious[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }
    try {
        $env:USERPROFILE = $homeDir
        $env:HOME = $homeDir
        $env:HOMEDRIVE = [IO.Path]::GetPathRoot($homeDir).TrimEnd('\')
        $env:HOMEPATH = $homeDir.Substring([IO.Path]::GetPathRoot($homeDir).Length - 1)
        $env:APPDATA = Join-Path $homeDir 'AppData\Roaming'
        $env:LOCALAPPDATA = Join-Path $homeDir 'AppData\Local'
        $env:TEMP = Join-Path $outerRoot 'temp'
        $env:TMP = $env:TEMP
        $env:TMPDIR = $env:TEMP
        $env:ProgramData = Join-Path $outerRoot 'program-data'
        $env:PUBLIC = Join-Path $outerRoot 'public'
        $env:PSModulePath = $sequence
        $env:KERMINAL_RIGHT_RAIL_OUTER_ROOT = $outerRoot
        $env:KERMINAL_RIGHT_RAIL_TRUSTED_MODULES = $trustedModules
        # The dot-source scenario runs in a controlled child process: this process has already loaded the functions under test and assertion infrastructure,
        # and rewriting HOME then dot-sourcing session-level code is running controlled foreign code in the current user shell;
        # doing the same loading and assertions in a profile-less child pwsh gives identical results with full isolation.
        $dotSourceScript = Join-Path $probeRoot 'dot-source-probe.ps1'
        $dotSourceBody = @'
$ErrorActionPreference = 'Stop'
$functions = [IO.File]::ReadAllText($args[0])
$parts = [Collections.Generic.List[string]]::new()
foreach ($name in @('Assert-NoReparseComponent', 'Assert-RightRailOuterIsolation')) {
    $tokens = $null; $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseInput($functions, [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw 'probe source does not parse' }
    $found = @($ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $name }, $true))
    if ($found.Count -ne 1) { throw "function missing: $name" }
    $parts.Add($found[0].Extent.Text)
}
. ([scriptblock]::Create(($parts -join "`n")))
Assert-RightRailOuterIsolation -ScriptRoot $args[1]
'dot-source-probe-ok'
'@
        [IO.File]::WriteAllText($dotSourceScript, $dotSourceBody, [Text.UTF8Encoding]::new($false))
        $childValue = & pwsh -NoLogo -NoProfile -NonInteractive -File $dotSourceScript $innerPath (Join-Path $probeRoot 'scripts\acceptance') 2>&1
        $childExit = $LASTEXITCODE
        $childText = (($childValue | ForEach-Object { [string]$_ }) -join "`n")
        Assert-True ($childExit -eq 0) "Controlled child dot-source probe failed (exit=$childExit): $childText"
        Assert-True ($childText.Contains('dot-source-probe-ok')) 'Controlled child dot-source probe did not report success.'
        $childEnvironment = & pwsh -NoLogo -NoProfile -NonInteractive -Command { $env:PSModulePath }
    } finally {
        # Restore order does not matter: all are written back to pre-entry process-level values; originally unset items must be deleted rather than written as empty strings.
        Restore-ProcessEnvironment -Snapshot $childPrevious
    }
    $childEntries = @([string]$childEnvironment -split ';' | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne '' })
    Assert-True ($childEntries.Count -eq 3) "pwsh child must preserve the three controlled module entries; found $($childEntries.Count)."
    $realUserModules = [IO.Path]::GetFullPath(
        [IO.Path]::Combine([Environment]::GetFolderPath([Environment+SpecialFolder]::MyDocuments), 'PowerShell', 'Modules'))
    Assert-True (-not ([string]$childEnvironment).Contains($realUserModules)) 'pwsh child must not surface the real user module path under a controlled HOME.'
    Assert-True ($childEntries[2].Equals($trustedModules, [StringComparison]::OrdinalIgnoreCase)) 'pwsh child sequence must keep PSHOME\Modules last.'
    # Isolation semantics boundary of the three-segment sequence (measured machine-level second segment): modules in the second segment are also hit by auto-loading,
    # it is a machine-admin location rather than a user-writable directory; this test only asserts the sequence shape and absence of real user paths,
    # not claiming only PSHOME can be hit.
    Assert-True ($childEntries[1].Equals($systemModulesRoot, [StringComparison]::OrdinalIgnoreCase)) 'pwsh child sequence must keep the machine-level module segment second.'
} finally {
    if (Test-Path -LiteralPath $probeRoot) { Remove-Item -LiteralPath $probeRoot -Recurse -Force }
}

'Right-rail entry and PSModulePath isolation regression passed; no app, window, or real user data was touched.'
