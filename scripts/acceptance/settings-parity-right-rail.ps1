# @author kongweiguang
param(
    [string]$RightRailPowerShell,

    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$PassThrough
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Add-Type and cmdlet auto-loading for right-rail acceptance happen in this process. Here we must first rebuild this process's own environment with a controlled HOME/APPDATA/TEMP
# and this pwsh's own Modules, then let the shared launcher start the inner script;
# running settings-parity.ps1 directly or using Windows PowerShell 5.1 both fail closed at the entry.
# @author kongweiguang
function Assert-RightRailHost {
    param(
        # Not using Mandatory: with -File launch, an omitted optional [string] parameter binds as an empty string rather than $null,
        # and Mandatory string rejects the empty string, making the documented main path of omitting -RightRailPowerShell inevitably fail;
        # the empty string here takes the same trust-the-current-process-executable branch as $null, while explicit values still get full-path and same-process validation.
        [string]$RequestedPowerShell
    )

    if ($PSVersionTable.PSVersion.Major -ne 7 -or $PSVersionTable.PSEdition -cne 'Core') {
        throw 'Right-rail acceptance must be started with PowerShell 7 Core; Windows PowerShell 5.1 is rejected.'
    }
    $current = [Environment]::ProcessPath
    if ([string]::IsNullOrWhiteSpace($current)) {
        throw 'Could not determine the current PowerShell 7 executable.'
    }
    $current = [IO.Path]::GetFullPath($current)
    $requested = if ([string]::IsNullOrWhiteSpace($RequestedPowerShell)) {
        $current
    } else {
        if (-not [IO.Path]::IsPathRooted($RequestedPowerShell)) {
            throw 'RightRailPowerShell must be a full path to the PowerShell 7 executable that launched this wrapper.'
        }
        [IO.Path]::GetFullPath($RequestedPowerShell)
    }
    if (-not $requested.Equals($current, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Right-rail acceptance cannot prove the requested PowerShell version ($requested); start the wrapper with the same pwsh 7 executable or omit -RightRailPowerShell."
    }
    if (-not [IO.File]::Exists($current)) {
        throw "The PowerShell 7 executable was not found: $current"
    }
    return $current
}

function Assert-NoReparseAncestors {
    # Check existing parent directories level by level before creating controlled directories, preventing junctions/symlinks from leading new directories into user locations.
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Label
    )

    $full = [IO.Path]::GetFullPath($Path).TrimEnd('\', '/')
    $cursor = $full
    while ($true) {
        if ([IO.Directory]::Exists($cursor)) {
            $attributes = [IO.File]::GetAttributes($cursor)
            if (($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "$Label contains a reparse point: $cursor"
            }
        }
        $parent = [IO.Directory]::GetParent($cursor)
        if ($null -eq $parent -or $parent.FullName.Equals($cursor, [StringComparison]::OrdinalIgnoreCase)) {
            return
        }
        $cursor = $parent.FullName
    }
}

function Assert-NoReparseTree {
    # Traverse all children before deleting this run's outer root; .NET recursive deletion must not cross reparse points out of bounds.
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Label
    )

    if (-not [IO.Directory]::Exists($Path)) {
        return
    }
    $pending = [Collections.Generic.Stack[string]]::new()
    $pending.Push([IO.Path]::GetFullPath($Path))
    while ($pending.Count -gt 0) {
        $current = $pending.Pop()
        $attributes = [IO.File]::GetAttributes($current)
        if (($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "$Label contains a reparse point: $current"
        }
        foreach ($entry in [IO.Directory]::GetFileSystemEntries($current)) {
            $entryAttributes = [IO.File]::GetAttributes($entry)
            if (($entryAttributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "$Label contains a reparse point: $entry"
            }
            if (($entryAttributes -band [IO.FileAttributes]::Directory) -ne 0) {
                $pending.Push($entry)
            }
        }
    }
}

function Assert-RightRailLaunchArguments {
    # Once a profile executes it cannot be undone inside the script; here we can only verify the startup arguments really ask pwsh to skip profiles,
    # and fail closed with must-be-launched-directly-from-a-clean-environment as a precondition. Whether the outer layer is -NonInteractive does not affect
    # isolation (the inner script is started explicitly with -NonInteractive by this wrapper), so that switch is not forced,
    # to avoid rejecting the main entry pwsh -NoProfile -File ... documented in the business docs.
    # The pwsh host (measured on local 7.6.9) parses with an explicit switch table rather than generic prefix matching: -c/-co/-com/-comm/
    # -comma are accepted as Command, -fi/-f, -nop, -noni are likewise recognized; but -n/-no/-commandw/-set/
    # -m are rejected by the host as usage errors. So this function builds a table of host-measured acceptable abbreviation -> parse result,
    # not derived with startsWith: derivation would judge -c as ambiguous and allow it, while the host actually executed Command.
    # Colon forms (-command:xxx, -NoProfile:$false) are always rejected by the host as usage errors (measured exit code 64),
    # so they are unreachable and need no guard; all arguments after -File become script parameters without switch semantics (measured argv),
    # so rejection classification only applies before the first -File.
    # Guard coverage boundary (measured): -Command/-CommandWithArgs take precedence over -File, and after running inline code the host
    # does not run this script at all; -EncodedCommand is overridden by -File when both are given, and the script runs normally.
    # So this guard can only catch forms where the script still runs (-Interactive/-NoExit/-ExecutionPolicy),
    # and for inline execution that already happened it is only a defensive statement, not a claim that the in-script guard prevented it.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$ScriptPath,
        # By default reads this process's real command line; explicit passing is only for regression tests constructing argv shapes the host already rejected or that are unreachable,
        # production call sites keep not passing it, avoiding test and real entries taking different code paths.
        [string[]]$Arguments = @([Environment]::GetCommandLineArgs())
    )

    # Map of abbreviations the pwsh 7.6 host accepts -> parse result (measured one by one on local 7.6.9: -c/-co/-com/-comm/
    # -comma all executed Command; -e/-ec/-enc/-encodedcommand all parse as EncodedCommand; -i/-in/
    # -int/-interactive are all Interactive; -ep/-ex/-executionpolicy are all ExecutionPolicy;
    # -f/-fi/-fil are all File; -nop/-nopro/-noprofile are all NoProfile; -noni/-nonin/
    # -noninteractive are all NonInteractive). The host uses an explicit switch table, not generic prefix matching (-commandw,
    # -no, -n, -set, -m are all rejected by the host as usage errors), so startsWith derivation cannot be used: derivation would treat -c
    # as ambiguous and allow it, while the host really executed Command. The table also keeps longer prefixes the host rejected, so that
    # if a future version relaxes prefixes they are still treated as dangerous parameters; currently unreachable and not affecting valid launches.
    $acceptedAbbreviations = @{
        '-command' = 'command'; '-comman' = 'command'; '-comma' = 'command'
        '-comm' = 'command'; '-com' = 'command'; '-co' = 'command'; '-c' = 'command'
        '-encodedcommand' = 'encodedcommand'; '-encodedcomman' = 'encodedcommand'
        '-encodedcomma' = 'encodedcommand'; '-encodedcomm' = 'encodedcommand'
        '-encodedcom' = 'encodedcommand'; '-encodedco' = 'encodedcommand'
        '-encodedc' = 'encodedcommand'; '-encoded' = 'encodedcommand'
        '-encode' = 'encodedcommand'; '-encod' = 'encodedcommand'
        '-enco' = 'encodedcommand'; '-enc' = 'encodedcommand'
        '-ec' = 'encodedcommand'; '-e' = 'encodedcommand'
        '-interactive' = 'interactive'; '-interactiv' = 'interactive'
        '-interacti' = 'interactive'; '-interact' = 'interactive'
        '-interac' = 'interactive'; '-intera' = 'interactive'
        '-inter' = 'interactive'; '-inte' = 'interactive'; '-int' = 'interactive'
        '-in' = 'interactive'; '-i' = 'interactive'
        '-executionpolicy' = 'executionpolicy'; '-executionpolic' = 'executionpolicy'
        '-executionpoli' = 'executionpolicy'; '-executionpol' = 'executionpolicy'
        '-executionpo' = 'executionpolicy'; '-executionp' = 'executionpolicy'
        '-execution' = 'executionpolicy'; '-executio' = 'executionpolicy'
        '-executi' = 'executionpolicy'; '-execut' = 'executionpolicy'
        '-execu' = 'executionpolicy'; '-exec' = 'executionpolicy'
        '-exe' = 'executionpolicy'; '-ex' = 'executionpolicy'; '-ep' = 'executionpolicy'
        '-file' = 'file'; '-fil' = 'file'; '-fi' = 'file'; '-f' = 'file'
        '-noprofile' = 'noprofile'; '-noprofil' = 'noprofile'; '-noprofi' = 'noprofile'
        '-noprof' = 'noprofile'; '-nopro' = 'noprofile'; '-nop' = 'noprofile'
        '-noninteractive' = 'noninteractive'; '-noninteractiv' = 'noninteractive'
        '-noninteracti' = 'noninteractive'; '-noninteract' = 'noninteractive'
        '-nonintera' = 'noninteractive'; '-noninter' = 'noninteractive'
        '-noninte' = 'noninteractive'; '-nonint' = 'noninteractive'
        '-nonin' = 'noninteractive'; '-noni' = 'noninteractive'
        '-noexit' = 'noexit'; '-noexi' = 'noexit'; '-noex' = 'noexit'; '-noe' = 'noexit'
        '-commandwithargs' = 'commandwithargs'; '-commandwitharg' = 'commandwithargs'
        '-commandwithar' = 'commandwithargs'; '-commandwitha' = 'commandwithargs'
        '-commandwith' = 'commandwithargs'; '-commandwit' = 'commandwithargs'
        '-commandwi' = 'commandwithargs'; '-commandw' = 'commandwithargs'
    }
    $arguments = @($Arguments)
    $fileIndex = -1
    # The host parses as parameter name + separate value token: -ExecutionPolicy Bypass, -WorkingDirectory .,
    # -WindowStyle Hidden eat the next token. Classifying token by token would misjudge a value named
    # -Interactive as a switch; here we record value positions to skip and only classify real switch names.
    $valueParameters = @(
        'command', 'commandwithargs', 'encodedcommand', 'executionpolicy', 'inputformat',
        'outputformat', 'settingsfile', 'configurationname', 'configurationfile',
        'custompipename', 'windowstyle', 'workingdirectory'
    )
    $skipValueIndex = -1
    for ($index = 1; $index -lt $arguments.Count; $index++) {
        # PowerShell parameter-name matching is case-insensitive; lowercase first then parse.
        $rawArgument = ([string]$arguments[$index]).ToLowerInvariant()
        if ($index -eq $skipValueIndex) {
            # Value of the previous parameter, not a switch name.
            continue
        }
        if (-not $rawArgument.StartsWith('-') -or $rawArgument.Length -lt 2 -or $rawArgument.Contains(':')) {
            # Bare tokens are not parameter names; colon forms are rejected wholesale by the host as usage errors (measured exit code 64),
            # a call shape that never launched successfully, so neither takes part in guard classification.
            continue
        }
        $name = $rawArgument
        # Look up the host-measured acceptable abbreviation map; forms not in the table either are rejected by the host or
        # are not monitored parameters per measured behavior, so allow them to avoid wrongly rejecting valid launches.
        if (-not $acceptedAbbreviations.Contains($name)) {
            continue
        }
        $resolved = [string]$acceptedAbbreviations[$name]
        if ($resolved -eq 'file') {
            $fileIndex = $index
            # After the first -File the host hands all tokens to the script verbatim (measured: the script argv receives
            # -Interactive/-ec verbatim), they no longer have switch semantics; further classification would misjudge legitimate script
            # arguments as dangerous switches and reject valid entries directly.
            break
        }
        if ($valueParameters -contains $resolved) {
            $skipValueIndex = $index + 1
        }
        if ($resolved -eq 'interactive') {
            # Policy rejection, not an assertion that the host overrides: an explicit -Interactive puts the outer host into interactive mode,
            # and the acceptance run may wait for input; isolation itself is enforced by the inner script's -NonInteractive, but the outer layer also should not
            # be required to be interactive.
            throw 'Right-rail acceptance must not be launched interactively; -Interactive (including abbreviations like -i/-int) can make the acceptance wait on input.'
        }
        if ($resolved -eq 'executionpolicy') {
            throw 'Right-rail acceptance must not override the execution policy; run it from a clean pwsh 7 session instead.'
        }
        if ($resolved -eq 'noexit') {
            # Measured: -NoExit -File leaves an interactive host after the script ends, and the outer StartProbe's
            # WaitForExit never sees an exit, hanging acceptance; it must be rejected as a startup argument error.
            throw 'Right-rail acceptance must exit after -File completes; -NoExit (including -noe) leaves an interactive host running and hangs the acceptance launcher.'
        }
        if ($resolved -in @('command', 'commandwithargs')) {
            # Measured: -Command/-CommandWithArgs take precedence over -File, the host runs inline code and never runs
            # this script, so this branch is unreachable under real launches; keeping it is only a defensive statement and cannot
            # claim the in-script guard prevented inline execution that already happened.
            throw 'Right-rail acceptance must be launched with -File directly; -Command/-CommandWithArgs execute inline code and never run this script, so this branch is defense-in-depth only.'
        }
    }
    if ($fileIndex -lt 0 -or $fileIndex + 1 -ge $arguments.Count) {
        throw 'Right-rail acceptance must be launched as pwsh -NoProfile -File settings-parity-right-rail.ps1.'
    }
    $expected = [IO.Path]::GetFullPath($ScriptPath)
    $actual = [IO.Path]::GetFullPath([string]$arguments[$fileIndex + 1])
    if (-not $actual.Equals($expected, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Right-rail acceptance was launched with an unexpected -File target: $actual"
    }
    # Only arguments before -File affect host state (whether the profile runs, interactivity, policy rewriting);
    # tokens after -File are script arguments the host does not parse as switches, and cannot be used to reject valid launches.
    # Only -NoProfile is forced: once a profile has run it cannot be undone inside the script, the only irremediable state.
    # The outer -NonInteractive is not forced: the documented entry is pwsh -NoProfile -File ..., while the inner script
    # is started explicitly with -NoInteractive by this wrapper, so interactivity does not affect isolation; forcing it would make the documented
    # main path inevitably fail (same class as P1-1). Explicit -Interactive is still rejected in the classification above.
    $hasNoProfile = $false
    $skipValueIndex = -1
    for ($index = 1; $index -lt $fileIndex; $index++) {
        $token = ([string]$arguments[$index]).ToLowerInvariant()
        if ($index -eq $skipValueIndex) {
            continue
        }
        if (-not $token.StartsWith('-') -or $token.Contains(':')) {
            continue
        }
        $tokenName = $token
        if (-not $acceptedAbbreviations.Contains($tokenName)) {
            continue
        }
        $tokenResolved = [string]$acceptedAbbreviations[$tokenName]
        if ($valueParameters -contains $tokenResolved) {
            $skipValueIndex = $index + 1
        }
        if ($tokenResolved -eq 'noprofile') { $hasNoProfile = $true }
    }
    if (-not $hasNoProfile) {
        throw 'Right-rail acceptance must be launched with -NoProfile before -File; a profile already executed in this process cannot be undone by the script.'
    }
}


function Assert-OwnedRunRootPath {
    # Cleanup after forced abort can only act on the run name generated by this run's wrapper; first verify the full path is still under the diagnostics root,
    # then reject reparse points level by level from target to root, avoiding cleanup following junctions and deleting into user directories.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Root,
        [Parameter(Mandatory = $true)][string]$Label
    )

    $separators = [char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
    $resolvedPath = [IO.Path]::GetFullPath($Path).TrimEnd($separators)
    $resolvedRoot = [IO.Path]::GetFullPath($Root).TrimEnd($separators)
    $prefix = $resolvedRoot + [IO.Path]::DirectorySeparatorChar
    if (-not $resolvedPath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "$Label escaped the owned diagnostics root."
    }
    $cursor = $resolvedPath
    while ($true) {
        if ([IO.Directory]::Exists($cursor)) {
            $attributes = [IO.File]::GetAttributes($cursor)
            if (($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "$Label contains a reparse point: $cursor"
            }
        }
        if ($cursor.Equals($resolvedRoot, [StringComparison]::OrdinalIgnoreCase)) {
            return
        }
        $parent = [IO.Directory]::GetParent($cursor)
        if ($null -eq $parent -or $parent.FullName.Equals($cursor, [StringComparison]::OrdinalIgnoreCase)) {
            throw "$Label escaped the owned diagnostics root."
        }
        $cursor = $parent.FullName
    }
}

function Remove-OwnedRightRailRunEnvironment {
    # On forced abort the inner layer may not have time to write its cleanup receipt; the outer layer only deletes the run root temp directory it has confirmed it owns,
    # keeping screenshots, reports and logs. When ownership cannot be proven or a reparse point is found, keep the materials and fail closed,
    # not writing attempted deletion as reclaimed.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$RunRoot,
        [Parameter(Mandatory = $true)][string]$DiagnosticsRoot
    )

    $result = [ordered]@{
        environmentRemoved = $false
        configRemoved = $false
        cleanupFailure = $null
        checkedAtUtc = [DateTime]::UtcNow.ToString('o')
    }
    if (-not [IO.Directory]::Exists($RunRoot)) {
        $result.environmentRemoved = $true
        $result.configRemoved = $true
        return $result
    }
    try {
        Assert-OwnedRunRootPath -Path $RunRoot -Root $DiagnosticsRoot -Label 'Right-rail abort run root'
        foreach ($name in @('home', 'temp', 'program-data', 'public')) {
            $path = [IO.Path]::Combine($RunRoot, $name)
            if (-not [IO.Directory]::Exists($path)) {
                continue
            }
            Assert-OwnedRunRootPath -Path $path -Root $RunRoot -Label "Right-rail abort environment $name"
            # A reparse-free path chain is not enough: the AppData subdirectory inside home may also be replaced with a junction,
            # so before recursive deletion confirm item by item that the whole subtree consists of this run's regular directories.
            Assert-NoReparseTree -Path $path -Label "Right-rail abort environment $name"
            [IO.Directory]::Delete($path, $true)
        }
        $remainingEnvironment = @('home', 'temp', 'program-data', 'public' |
            Where-Object { [IO.Directory]::Exists([IO.Path]::Combine($RunRoot, $_)) })
        $result.environmentRemoved = $remainingEnvironment.Count -eq 0
        $config = [IO.Path]::Combine($RunRoot, 'config')
        if ([IO.Directory]::Exists($config)) {
            Assert-OwnedRunRootPath -Path $config -Root $RunRoot -Label 'Right-rail abort config'
            Assert-NoReparseTree -Path $config -Label 'Right-rail abort config'
            [IO.Directory]::Delete($config, $true)
        }
        $result.configRemoved = -not [IO.Directory]::Exists($config)
    } catch {
        $result.cleanupFailure = $_.Exception.Message
    }
    return $result
}

function Move-RightRailOuterLogs {
    # On the success path outer stdout/stderr is the only direct copy of the inner console output (the inner layer already moved .runner-
    # stream logs into the run root evidence directory); silently deleting it would leave the successful run's raw output nowhere to be found. Here the two
    # stream files are moved into this run's run root evidence directory, named with an outer- prefix to avoid conflicting with the inner stdout.log/stderr.log.
    # Only paths of this run already checked for ownership and reparse are touched; move failure returns the reason without throwing,
    # leaving the caller to decide whether it affects the exit code -- failing to add evidence cannot change the acceptance verdict, but must be recorded honestly.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$RunRoot,
        [Parameter(Mandatory = $true)][string]$DiagnosticsRoot,
        [Parameter(Mandatory = $true)][string]$StdoutPath,
        [Parameter(Mandatory = $true)][string]$StderrPath
    )

    $result = [ordered]@{
        moved = @()
        failure = $null
    }
    try {
        Assert-OwnedRunRootPath -Path $RunRoot -Root $DiagnosticsRoot -Label 'Right-rail outer log destination'
        foreach ($pair in @(@('outer-stdout.log', $StdoutPath), @('outer-stderr.log', $StderrPath))) {
            if (-not [IO.File]::Exists($pair[1])) {
                continue
            }
            $destination = [IO.Path]::Combine($RunRoot, $pair[0])
            if ([IO.File]::Exists($destination)) {
                # Do not overwrite existing evidence: a name clash can only come from a repeated append for the same run, keep the original file and record it.
                throw "Refusing to replace existing evidence log: $destination"
            }
            [IO.File]::Move($pair[1], $destination)
            $result.moved += $pair[0]
        }
    } catch {
        $result.failure = $_.Exception.Message
    }
    return $result
}

$trustedPowerShell = Assert-RightRailHost -RequestedPowerShell $RightRailPowerShell
Assert-RightRailLaunchArguments -ScriptPath $PSCommandPath

$scriptRoot = $PSScriptRoot
$repositoryRoot = [IO.Path]::GetFullPath([IO.Path]::Combine($scriptRoot, '..', '..'))
$diagnosticsRoot = [IO.Path]::GetFullPath([IO.Path]::Combine($repositoryRoot, 'target', 'diagnostics', 'settings-parity'))
$outerRoot = [IO.Path]::Combine(
    $diagnosticsRoot,
    # Commas inside a method call argument list split into separate arguments, so -f gets only one operand and throws index out of argument table;
    # the format expression must be wrapped as a whole so both values reach -f.
    ('outer-{0}-{1}' -f [DateTime]::Now.ToString('yyyyMMdd-HHmmssfff'), [Guid]::NewGuid().ToString('N')))
if ([IO.Directory]::Exists($outerRoot) -or [IO.File]::Exists($outerRoot)) {
    throw "Refusing to reuse an existing right-rail outer root: $outerRoot"
}

Assert-NoReparseAncestors -Path $diagnosticsRoot -Label 'Right-rail diagnostics root'
# Pin the real user module path before the controlled HOME exists: after rebuilding the environment USERPROFILE points at the controlled directory,
# so capturing the real path must happen before the rewrite, otherwise it cannot be proven that no real user module was imported before launch.
$userDocuments = [Environment]::GetFolderPath([Environment+SpecialFolder]::MyDocuments)
$realUserModules = if ([string]::IsNullOrWhiteSpace($userDocuments)) {
    $null
} else {
    [IO.Path]::GetFullPath([IO.Path]::Combine($userDocuments, 'PowerShell', 'Modules'))
}
$systemModulesRoot = [IO.Path]::GetFullPath(
    [IO.Path]::Combine([Environment]::GetFolderPath([Environment+SpecialFolder]::ProgramFiles), 'PowerShell', 'Modules'))
[void][IO.Directory]::CreateDirectory($outerRoot)
$outerHome = [IO.Path]::Combine($outerRoot, 'home')
$appData = [IO.Path]::Combine($outerHome, 'AppData', 'Roaming')
$localAppData = [IO.Path]::Combine($outerHome, 'AppData', 'Local')
$historyRoot = [IO.Path]::Combine($appData, 'Microsoft', 'Windows', 'PowerShell', 'PSReadLine')
$tempRoot = [IO.Path]::Combine($outerRoot, 'temp')
$programData = [IO.Path]::Combine($outerRoot, 'program-data')
$publicRoot = [IO.Path]::Combine($outerRoot, 'public')
foreach ($directory in @($outerHome, $appData, $localAppData, $historyRoot, $tempRoot, $programData, $publicRoot)) {
    [void][IO.Directory]::CreateDirectory($directory)
}
Assert-NoReparseTree -Path $outerRoot -Label 'Right-rail outer root'
$systemRoot = [Environment]::GetEnvironmentVariable('SystemRoot')
$systemDrive = [Environment]::GetEnvironmentVariable('SystemDrive')
$windowsDir = [Environment]::GetEnvironmentVariable('WINDIR')
if ([string]::IsNullOrWhiteSpace($systemRoot) -or
    [string]::IsNullOrWhiteSpace($systemDrive) -or
    [string]::IsNullOrWhiteSpace($windowsDir)) {
    throw 'The Windows system environment is incomplete for the right-rail outer launch.'
}
$homeRoot = [IO.Path]::GetPathRoot($outerHome)
if ([string]::IsNullOrWhiteSpace($homeRoot)) {
    throw 'The right-rail outer HOME has no drive root.'
}
# When the pwsh child process starts it pads missing default module paths to
# “<USERPROFILE>\Documents\PowerShell\Modules;<ProgramFiles>\PowerShell\Modules;<PSHOME>\Modules”
# (measured on local 7.6.9: under a controlled USERPROFILE the derived path follows the controlled directory, and the system path is unaffected by the ProgramFiles
# environment variable and comes from known folders). Writing only a single PSHOME entry is inevitably appended into three segments by the child process,
# so a single-entry assertion always fails; here the exact three-segment sequence is written in advance so the child keeps it verbatim;
# the user segment points at a controlled HOME-derived directory, so the real user module path never appears in the child process.
# Note the isolation semantics of the three-segment sequence: the second segment is a machine-level location (modules installed by the machine admin, not user-writable),
# measured locally that modules there are also hit by auto-loading, so the isolation guarantee is no real user path, no user-writable path outside the controlled root,
# not only PSHOME\Modules can be hit.
$controlledUserModules = [IO.Path]::GetFullPath([IO.Path]::Combine($outerHome, 'Documents', 'PowerShell', 'Modules'))
$trustedModules = [IO.Path]::GetFullPath([IO.Path]::Combine($PSHOME, 'Modules'))
$expectedModuleSequence = "$controlledUserModules;$systemModulesRoot;$trustedModules"
foreach ($trustedModule in @('PSReadLine', 'Microsoft.PowerShell.Utility', 'Microsoft.PowerShell.Management')) {
    if (-not [IO.Directory]::Exists([IO.Path]::Combine($trustedModules, $trustedModule))) {
        throw "The trusted PowerShell module directory is missing ${trustedModule}: $trustedModules"
    }
}
# Before launch it must be proven that this process imported nothing from real user module paths; if the path cannot be located it is treated as
# satisfied (no path means no import), otherwise each loaded module's ModuleBase is checked to reject the real user directory.
if ($null -ne $realUserModules) {
    foreach ($loadedModule in @(Get-Module)) {
        $moduleBase = [string]$loadedModule.ModuleBase
        if (-not [string]::IsNullOrWhiteSpace($moduleBase) -and
            $moduleBase.StartsWith($realUserModules + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
            throw "The outer pwsh already imported a module from the real user module path before isolation: $moduleBase"
        }
    }
}
# The controlled user module directory must first exist and be empty: once it enters PSModulePath, the real user module path is not in the
# sequence and the controlled user segment has no content, so auto-loading hits no user-writable location; the pre-created empty
# directory also stops pwsh from re-deriving it as a missing path. The second segment (Program Files\PowerShell\Modules)
# is a machine-level location, not a user-writable directory; measured locally that modules there are also hit by auto-loading -- its
# semantics are trusted modules installed by the machine admin, not only PSHOME can be hit; if that directory exists on the machine
# its content participates in resolution, and the isolation guarantee is limited to no real user path, no writable path outside the controlled root.
[void][IO.Directory]::CreateDirectory($controlledUserModules)

# These values are written before Add-Type and any cmdlet auto-loading; the inner script reads the actual environment values again,
# rather than trusting only the KERMINAL_RIGHT_RAIL_* markers.
[Environment]::SetEnvironmentVariable('USERPROFILE', $outerHome, 'Process')
[Environment]::SetEnvironmentVariable('HOME', $outerHome, 'Process')
[Environment]::SetEnvironmentVariable('HOMEDRIVE', $homeRoot.TrimEnd('\'), 'Process')
[Environment]::SetEnvironmentVariable('HOMEPATH', $outerHome.Substring($homeRoot.Length - 1), 'Process')
[Environment]::SetEnvironmentVariable('APPDATA', $appData, 'Process')
[Environment]::SetEnvironmentVariable('LOCALAPPDATA', $localAppData, 'Process')
[Environment]::SetEnvironmentVariable('TEMP', $tempRoot, 'Process')
[Environment]::SetEnvironmentVariable('TMP', $tempRoot, 'Process')
[Environment]::SetEnvironmentVariable('TMPDIR', $tempRoot, 'Process')
[Environment]::SetEnvironmentVariable('ProgramData', $programData, 'Process')
[Environment]::SetEnvironmentVariable('PUBLIC', $publicRoot, 'Process')
[Environment]::SetEnvironmentVariable('PSModulePath', $expectedModuleSequence, 'Process')
[Environment]::SetEnvironmentVariable('KERMINAL_RIGHT_RAIL_OUTER_ROOT', $outerRoot, 'Process')
[Environment]::SetEnvironmentVariable('KERMINAL_RIGHT_RAIL_TRUSTED_MODULES', $trustedModules, 'Process')
foreach ($name in @(
        'KERMINAL_CONFIG_ROOT',
        'KERMINAL_SETTINGS_ACCEPTANCE_SCOPE',
        'KERMINAL_WORKBENCH_ACCEPTANCE',
        'KERMINAL_WORKBENCH_MOTION_ACCEPTANCE',
        'KERMINAL_RIGHT_RAIL_SPLIT_SWITCH_ACCEPTANCE',
        'KERMINAL_WORKBENCH_ACCEPTANCE_POWERSHELL',
        'KERMINAL_RIGHT_RAIL_PSREADLINE_HISTORY',
        'KERMINAL_RIGHT_RAIL_MODULE_PROBE_VERIFIED')) {
    [Environment]::SetEnvironmentVariable($name, '', 'Process')
}

$settingsScript = [IO.Path]::Combine($scriptRoot, 'settings-parity.ps1')
# The run name is generated by the outer layer and passed to the inner layer, so on forced abort the outer layer can clean only the run root temp directory it really owns this run;
# The timestamp and random suffix together prevent accidentally hitting another session's run.
$runName = 'run-{0}-{1}' -f [DateTime]::Now.ToString('yyyyMMdd-HHmmssfff'), [Guid]::NewGuid().ToString('N')
$runRoot = [IO.Path]::Combine($diagnosticsRoot, $runName)
[Environment]::SetEnvironmentVariable('KERMINAL_RIGHT_RAIL_RUN_NAME', $runName, 'Process')
$settingsSource = [IO.File]::ReadAllText($settingsScript)
$sourceMarker = '$script:NativeDesktopLauncherSource = @'''
$sourceStart = $settingsSource.IndexOf($sourceMarker, [StringComparison]::Ordinal)
if ($sourceStart -lt 0) {
    throw 'The shared native launcher source was not found in settings-parity.ps1.'
}
$contentStart = $settingsSource.IndexOf("`n", $sourceStart, [StringComparison]::Ordinal)
if ($contentStart -lt 0) {
    throw 'The shared native launcher source has no opening line.'
}
$contentStart += 1
$sourceEnd = $settingsSource.IndexOf("`n'@", $contentStart, [StringComparison]::Ordinal)
if ($sourceEnd -lt 0) {
    throw 'The shared native launcher source has no closing marker.'
}
$launcherSource = $settingsSource.Substring($contentStart, $sourceEnd - $contentStart)
if (-not ('Kerminal.SettingsParity.NativeDesktopLauncher' -as [type])) {
    # Module-qualified names avoid a same-named function in a profile overriding Add-Type; PSModulePath was already rewritten above to
    # the controlled three-segment sequence (controlled user segment empty, last segment this pwsh's trusted Modules), so auto-
    # loading here will not hit real user module paths.
    Microsoft.PowerShell.Utility\Add-Type -TypeDefinition $launcherSource -Language CSharp
}

foreach ($argument in $PassThrough) {
    if ($argument -match '^-(RightRailSplitSwitch|WorkbenchOnly|RightRailPowerShell)(:|$)') {
        throw "The right-rail wrapper owns the $argument argument; remove it from the pass-through arguments."
    }
}
$innerArguments = [Collections.Generic.List[string]]::new()
foreach ($argument in @('-NoLogo', '-NoProfile', '-NonInteractive', '-File', $settingsScript)) {
    $innerArguments.Add($argument)
}
foreach ($argument in $PassThrough) {
    $innerArguments.Add([string]$argument)
}
foreach ($argument in @('-WorkbenchOnly', '-RightRailSplitSwitch', '-RightRailPowerShell', $trustedPowerShell)) {
    $innerArguments.Add($argument)
}

$stdoutPath = [IO.Path]::Combine($outerRoot, 'outer-stdout.log')
$stderrPath = [IO.Path]::Combine($outerRoot, 'outer-stderr.log')
$desktopName = 'KerminalRail-settings-{0}' -f [Guid]::NewGuid().ToString('N')
$nativeProcess = $null
$exitCode = 1
$timedOut = $false
$jobCleanupVerified = $false
$jobForced = $false
$forcedAbort = $false
$abortReason = $null
$abortCleanup = $null
try {
    $nativeProcess = [Kerminal.SettingsParity.NativeDesktopLauncher]::StartProbe(
        $trustedPowerShell,
        [string[]]$innerArguments.ToArray(),
        $repositoryRoot,
        $outerRoot,
        $stdoutPath,
        $stderrPath,
        $desktopName,
        $true
    )
    $timedOut = -not $nativeProcess.WaitForExit(3600000)
    if ($timedOut) {
        $forcedAbort = $true
        $abortReason = 'outer-timeout'
        $jobForced = $true
        $nativeProcess.TerminateJobAndWait(1, 10000)
    }
    $exitCode = [int]$nativeProcess.GetExitCode()
    if ($exitCode -ne 0) {
        # When the inner layer exits abnormally it cannot be assumed to have completed its own finally cleanup; the outer layer cleans
        # only this run's temp environment after the Job has reached zero, keeping screenshots, reports and logs for diagnostics.
        $forcedAbort = $true
        $abortReason = "inner-exit-$exitCode"
    }
    $jobCleanupVerified = $nativeProcess.WaitForJobEmpty(5000)
    if (-not $jobCleanupVerified) {
        $forcedAbort = $true
        $abortReason = 'outer-job-not-empty'
        $jobForced = $true
        $nativeProcess.TerminateJobAndWait(1, 10000)
        throw 'The right-rail outer process left descendant processes in its owned job.'
    }
    if ($timedOut) {
        throw 'The right-rail outer process timed out and its owned process tree was terminated.'
    }
} catch {
    # Any exception means the inner layer may not have finished its own cleanup receipt; record the cause first, then in finally run
    # bounded cleanup only for this run's run root, avoiding treating unreclaimed as reclaimed.
    $forcedAbort = $true
    if ($null -eq $abortReason) {
        $abortReason = $_.Exception.Message
    }
    [Console]::Error.WriteLine('Right-rail outer launch failed: ' + $_.Exception.Message)
    $exitCode = 1
} finally {
    if ($null -ne $nativeProcess) {
        try {
            if (-not $nativeProcess.WaitForExit(0)) {
                $nativeProcess.TerminateJobAndWait(1, 10000)
            }
            if (-not $nativeProcess.WaitForJobEmpty(0)) {
                $jobForced = $true
                $nativeProcess.TerminateJobAndWait(1, 10000)
            }
            # The Job may just have been force-ended above; re-confirm the active process count is zero before allowing run root cleanup.
            $jobCleanupVerified = $nativeProcess.WaitForJobEmpty(5000)
            $nativeProcess.Dispose()
        } catch {
            $exitCode = 1
            [Console]::Error.WriteLine('Right-rail outer process cleanup failed: ' + $_.Exception.Message)
        }
    }
    if ($forcedAbort) {
        # Record whether the run root really existed before cleanup; when it does not, nothing to delete cannot be written as
        # cleaned and kept screenshots/reports.
        $runRootExisted = [IO.Directory]::Exists($runRoot)
        # When the Job is not zero, processes may still hold files under the run root; deleting now is neither reliable nor provable for
        # ownership, so keep materials and write cleanup failure into the receipt, without faking reclamation.
        if ($jobCleanupVerified -or -not $runRootExisted) {
            $abortCleanup = Remove-OwnedRightRailRunEnvironment -RunRoot $runRoot -DiagnosticsRoot $diagnosticsRoot
        } else {
            $abortCleanup = [ordered]@{
                environmentRemoved = $false
                configRemoved = $false
                cleanupFailure = 'owned job was not proven empty; run-root environment and config were preserved'
                checkedAtUtc = [DateTime]::UtcNow.ToString('o')
            }
        }
        # The receipt only records what the outer layer can actually prove: whether the inner layer wrote a cleanup file cannot be confirmed here,
        # so it is explicitly marked unavailable, nor is PTY reclamation claimed.
        $receipt = [ordered]@{
            schemaVersion = 1
            runName = $runName
            forcedAbort = [bool]$forcedAbort
            abortReason = $abortReason
            innerExitCode = $exitCode
            forcedJobTermination = [bool]$jobForced
            jobCleanupVerified = [bool]$jobCleanupVerified
            environmentRemoved = [bool]$abortCleanup.environmentRemoved
            configRemoved = [bool]$abortCleanup.configRemoved
            cleanupFailure = $abortCleanup.cleanupFailure
            innerProcessCleanupReceiptAvailable = $false
            runRootExistedBeforeCleanup = [bool]$runRootExisted
            runnerLogDirectory = '.runner-' + $runName
            # The inner runner log directory also belongs to this run's artifacts but is diagnostic evidence; the outer layer does not delete it,
            # only records whether it exists, avoiding treating lost logs as normal cleanup.
            runnerLogDirectoryPreserved = [IO.Directory]::Exists(
                [IO.Path]::Combine($diagnosticsRoot, '.runner-' + $runName))
            evidencePreserved = [bool]$runRootExisted
            ptyReclamationVerified = $false
            limitation = if ($runRootExisted) {
                'outer wrapper cleaned only its owned run-root environment and config after proving containment and no reparse points; screenshots, reports, and logs were preserved; inner cleanup receipt and PTY reclamation are not verified'
            } else {
                'no run root existed at abort time, so there was nothing to preserve or clean; inner cleanup receipt and PTY reclamation are not verified'
            }
            checkedAtUtc = $abortCleanup.checkedAtUtc
        }
        # The receipt is preferably left in this run's run root (where screenshots and reports are); when the run root does not exist yet it can only be written to the outer
        # root and printed synchronously; the outer root is deleted afterwards, so it cannot claim the file receipt was retained.
        $receiptPath = $null
        try {
            if ([IO.Directory]::Exists($runRoot)) {
                Assert-OwnedRunRootPath -Path $runRoot -Root $diagnosticsRoot -Label 'Right-rail abort receipt root'
                $receiptPath = [IO.Path]::Combine($runRoot, 'right-rail-outer-abort-cleanup.json')
            } else {
                $receiptPath = [IO.Path]::Combine($outerRoot, 'right-rail-outer-abort-cleanup.json')
            }
            [IO.File]::WriteAllText(
                $receiptPath,
                ($receipt | ConvertTo-Json -Depth 4),
                [Text.UTF8Encoding]::new($false))
            [Console]::Error.WriteLine(($receipt | ConvertTo-Json -Depth 4 -Compress))
        } catch {
            $exitCode = 1
            [Console]::Error.WriteLine('Right-rail abort cleanup receipt could not be written: ' + $_.Exception.Message)
        }
        if ($null -ne $abortCleanup.cleanupFailure) {
            $exitCode = 1
            [Console]::Error.WriteLine('Right-rail abort cleanup was not fully provable: ' + $abortCleanup.cleanupFailure)
        }
    }
    if ($exitCode -ne 0 -and [IO.File]::Exists($stderrPath)) {
        [Console]::Error.WriteLine([IO.File]::ReadAllText($stderrPath))
    }
    if ([IO.Directory]::Exists($outerRoot)) {
        # outer root is the temp directory this run created under the diagnostics root; re-verify ownership and the reparse chain before deleting,
        # preventing it from being replaced during the run with a junction pointing into user directories.
        Assert-OwnedRunRootPath -Path $outerRoot -Root $diagnosticsRoot -Label 'Right-rail outer root'
        Assert-NoReparseTree -Path $outerRoot -Label 'Right-rail outer root'
        # On the success path outer stdout/stderr is the only direct copy of the inner console output (the inner layer already moved
        # .runner- stream logs into the run root evidence directory); silently deleting it would leave the successful run's raw output
        # nowhere to be found; here the two stream files are moved into this run's run root evidence directory, named with an outer- prefix
        # to avoid conflicting with the inner stdout.log/stderr.log. Only paths of this run already checked for ownership and reparse are
        # touched; move failure neither changes the exit code nor fakes success, it is only recorded honestly; failure paths (including
        # run root absent or forced abort) keep the original print stderr + delete outerRoot strategy.
        if (-not $forcedAbort -and [IO.Directory]::Exists($runRoot)) {
            $logMove = Move-RightRailOuterLogs -RunRoot $runRoot -DiagnosticsRoot $diagnosticsRoot -StdoutPath $stdoutPath -StderrPath $stderrPath
            if ($null -ne $logMove.failure) {
                # Moving is only supplementary diagnostic material; on failure outerRoot is still deleted, consistent with the existing strategy,
                # and the acceptance verdict must not change just because logs could not be kept.
                [Console]::Error.WriteLine('Right-rail outer log preservation failed: ' + $logMove.failure)
            }
        }
        [IO.Directory]::Delete($outerRoot, $true)
    }
}

exit $exitCode
