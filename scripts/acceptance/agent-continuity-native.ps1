# @author kongweiguang
# Starts only the Agent-only native acceptance: reuses the existing private desktop launcher, but narrows the entry to
# --agent-continuity-only and points the user directory, module search path and temp directory all at this run's isolated root.
# This script does not build, read user history, or kill processes by PID; descendant cleanup relies on the launcher's Job Object,
# and success is reported only after the active process count reaches zero and the private desktop is closed; timeout or a non-zero count fails immediately.
# Must be started with pwsh.exe -NoProfile -NonInteractive -File; startup arguments are checked at the entry and fail closed,
# because once the wrapper process loads the user profile or enters interactive mode it writes user history and pollutes the isolation conclusion.
[CmdletBinding()]
param(
    [string]$ExecutablePath = '',
    [ValidateSet('debug', 'release')]
    [string]$BuildProfile = 'debug',
    [string]$RunDirectory = '',
    [ValidateRange(800, 3840)]
    [uint32]$Width = 1440,
    [ValidateRange(600, 2160)]
    [uint32]$Height = 900,
    [ValidateRange(1.0, 3.0)]
    [double]$UiScale = 1.0,
    [ValidateRange(30, 1800)]
    [int]$TimeoutSeconds = 300
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-True {
    # A failed acceptance precondition must abort immediately, avoiding later masking of the error by defaults or stale receipts.
    # @author kongweiguang
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Get-ProcessEnvironmentSnapshot {
    # Copy only variable presence and values for exact restoration in finally, without modifying the parent process's persistent environment.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string[]]$Names)
    $environment = [Environment]::GetEnvironmentVariables('Process')
    $snapshot = @{}
    foreach ($name in $Names) {
        $snapshot[$name] = @{ Present = $environment.Contains($name); Value = $environment[$name] }
    }
    return $snapshot
}

function Set-ProcessEnvironmentValue {
    # PowerShell binds $null passed to .NET string parameters as an empty string; NullString is required to delete a variable,
    # otherwise restoring a variable that did not originally exist leaves an empty value and changes child process presence checks.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Name, [AllowNull()][object]$Value)
    if ($null -eq $Value) {
        [Environment]::SetEnvironmentVariable($Name, [NullString]::Value, 'Process')
    } else {
        [Environment]::SetEnvironmentVariable($Name, [string]$Value, 'Process')
    }
}

function Write-Utf8 {
    # Receipts use UTF-8 without BOM, so JSON readers do not fail parsing on a BOM.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Path, [Parameter(Mandatory = $true)][string]$Content)
    [IO.File]::WriteAllText($Path, $Content, [Text.UTF8Encoding]::new($false))
}

function Test-PathWithinRoot {
    # Compare by full path boundary only, preventing C:\run from matching C:\run-other or depending on the current directory.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Path, [Parameter(Mandatory = $true)][string]$Root)
    $pathValue = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $rootValue = [IO.Path]::GetFullPath($Root).TrimEnd('\')
    return $pathValue.Equals($rootValue, [StringComparison]::OrdinalIgnoreCase) -or
        $pathValue.StartsWith($rootValue + '\', [StringComparison]::OrdinalIgnoreCase)
}

function Assert-RunDirectoryText {
    # The trigger file path is embedded into a PowerShell single-quoted literal; smart single quotes would close the literal early,
    # so they must be rejected before launch instead of relying on the production quoting helper that only escapes ASCII single quotes.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Text)
    if ([string]::IsNullOrWhiteSpace($Text)) { throw 'Agent continuity run directory is empty.' }
    foreach ($character in $Text.ToCharArray()) {
        if ([char]::IsControl($character) -or
            $character -in @([char]0x2018, [char]0x2019, [char]0x201A, [char]0x201B)) {
            throw 'Agent continuity run directory contains a control or Unicode single-quote terminator.'
        }
    }
}

function Assert-NoReparsePoint {
    # The acceptance directory must be a real directory; junctions/symlinks could redirect output or cleanup boundaries into the user directory.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Path)
    $current = [IO.Path]::GetFullPath($Path)
    while (-not [string]::IsNullOrWhiteSpace($current)) {
        if (Test-Path -LiteralPath $current) {
            $item = Get-Item -LiteralPath $current -Force
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Agent continuity path traverses a reparse point: $current"
            }
        }
        $parent = [IO.Path]::GetDirectoryName($current)
        if ([string]::IsNullOrWhiteSpace($parent) -or $parent -eq $current) { break }
        $current = $parent
    }
}

function Get-InheritedKerminalEnvironmentNames {
    # Except for the config root about to be set in this run, all inherited KERMINAL_* switches must be cleared and captured in the restore snapshot;
    # unenumerated parallel acceptance or user shell variables must not change the Agent-only isolation conclusion.
    # @author kongweiguang
    @(
        [Environment]::GetEnvironmentVariables('Process').Keys |
            Where-Object { $_ -like 'KERMINAL_*' -and $_ -ine 'KERMINAL_CONFIG_ROOT' } |
            ForEach-Object { [string]$_ } |
            Sort-Object -Unique
    )
}

function Assert-PathOutsideUserConfiguration {
    # Output must not live under the real user config/home directory; only path identity is compared here, without reading user content.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Path)
    $userProfile = [Environment]::GetFolderPath('UserProfile')
    if ([string]::IsNullOrWhiteSpace($userProfile)) {
        throw 'Cannot resolve the real user profile for isolation checks.'
    }
    $roots = @($userProfile)
    foreach ($name in @('USERPROFILE', 'HOME', 'APPDATA', 'LOCALAPPDATA', 'KERMINAL_CONFIG_ROOT')) {
        $value = [Environment]::GetEnvironmentVariable($name, 'Process')
        if (-not [string]::IsNullOrWhiteSpace($value)) { $roots += $value }
    }
    foreach ($root in $roots) {
        if (Test-PathWithinRoot -Path $Path -Root $root) {
            throw "Agent continuity run directory must not be under a real user configuration root: $root"
        }
    }
}

function Test-Pwsh7VersionText {
    # Accept only the first non-empty line, and only when the whole line equals 7; FileVersionInfo is unreliable for AppExecLink,
    # so the version verdict must come from real process output, and neither the version string nor stderr may enter the report.
    # @author kongweiguang
    param([AllowNull()][string]$Text)
    if ([string]::IsNullOrWhiteSpace($Text)) { return $false }
    $lines = @($Text -split "`r?`n" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -First 1)
    if ($lines.Count -ne 1) { return $false }
    return ([string]$lines[0]).Trim() -ceq '7'
}

function Invoke-Pwsh7VersionProbe {
    # Actually run the fixed version query in a separate restricted child process; startup success, no timeout, exit 0 and
    # output 7 must all hold. Runner/ProcessFactory exist only for static test injection; the production path always starts a real process;
    # timeout only ends the process created by this probe itself and confirms exit within a bounded period, never enumerating or stopping other processes.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [int]$TimeoutMilliseconds = 15000,
        [scriptblock]$Runner,
        [scriptblock]$ProcessFactory
    )
    if ($null -ne $Runner) {
        try {
            $result = & $Runner $Path
            return [pscustomobject]@{
                Ok = [bool]$result.Ok
                Text = [string]$result.Text
                Reason = [string]$result.Reason
            }
        } catch {
            return [pscustomobject]@{ Ok = $false; Text = ''; Reason = 'runner-error' }
        }
    }
    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $Path
    $startInfo.Arguments = '-NoLogo -NoProfile -NonInteractive -Command "$PSVersionTable.PSVersion.Major"'
    $startInfo.UseShellExecute = $false
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.CreateNoWindow = $true
    # The probe runs before the isolated directory is created, explicitly disabling telemetry/update checks to minimize one-off writes to the real user environment.
    $startInfo.Environment['POWERSHELL_TELEMETRY_OPTOUT'] = '1'
    $startInfo.Environment['POWERSHELL_UPDATECHECK'] = 'Off'
    $startInfo.Environment['DOTNET_CLI_TELEMETRY_OPTOUT'] = '1'
    $startInfo.Environment['DOTNET_NOLOGO'] = '1'
    try {
        $process = if ($null -ne $ProcessFactory) {
            & $ProcessFactory $Path
        } else {
            [Diagnostics.Process]::Start($startInfo)
        }
    } catch {
        return [pscustomobject]@{ Ok = $false; Text = ''; Reason = 'start-error' }
    }
    try {
        if (-not $process.WaitForExit($TimeoutMilliseconds)) {
            try {
                $process.Kill()
            } catch {
                return [pscustomobject]@{ Ok = $false; Text = ''; Reason = 'kill-error' }
            }
            # After Kill, exit must be confirmed within a bound; an unconfirmed exit must not be swallowed as an ordinary timeout.
            if (-not $process.WaitForExit(5000)) {
                return [pscustomobject]@{ Ok = $false; Text = ''; Reason = 'kill-timeout' }
            }
            return [pscustomobject]@{ Ok = $false; Text = ''; Reason = 'timeout' }
        }
        $text = $process.StandardOutput.ReadToEnd()
        [void]$process.StandardError.ReadToEnd()
        if ($process.ExitCode -ne 0) {
            return [pscustomobject]@{ Ok = $false; Text = $text; Reason = 'exit-code' }
        }
        return [pscustomobject]@{
            Ok = (Test-Pwsh7VersionText -Text $text)
            Text = $text
            Reason = 'completed'
        }
    } finally {
        $process.Dispose()
    }
}

function Select-Pwsh7Candidate {
    # Pure selection: return the first candidate whose probe passes, in the given order; no processes are run, making it easy for static tests to cover
    # alias preference, fallback from a failing alias to a real/plain exe, and returning null when all fail.
    # @author kongweiguang
    param(
        [AllowEmptyCollection()][string[]]$Candidates = @(),
        [Parameter(Mandatory = $true)][scriptblock]$Probe
    )
    foreach ($candidate in $Candidates) {
        if ([string]::IsNullOrWhiteSpace($candidate)) { continue }
        $result = & $Probe $candidate
        if ([bool]$result.Ok) {
            return [pscustomobject]@{ Path = $candidate; Reason = [string]$result.Reason }
        }
    }
    return $null
}

function Resolve-Pwsh7 {
    # Pin and verify a runnable pwsh 7 before launch. Store's AppExecLink cannot report a version via FileVersionInfo,
    # so each candidate actually queries $PSVersionTable in its own restricted child process; a verified alias is preferred as the
    # entry, the real PSHOME only supplies Modules, and the selected entry directory goes first on PATH so a bare pwsh does not resolve
    # back to the real package path that cannot start. Without an alias, a plain non-Store exe is still usable.
    # @author kongweiguang
    $commands = @(Get-Command -Name 'pwsh.exe' -CommandType Application -ErrorAction SilentlyContinue)
    $pathCandidates = [Collections.Generic.List[string]]::new()
    foreach ($command in $commands) {
        if (-not [string]::IsNullOrWhiteSpace([string]$command.Source)) {
            $pathCandidates.Add([IO.Path]::GetFullPath([string]$command.Source))
        }
    }
    $realPath = Join-Path $PSHOME 'pwsh.exe'
    if (-not (Test-Path -LiteralPath $realPath -PathType Leaf)) { $realPath = $null }
    # An alias only counts at the standard WindowsApps entry; other paths returned by Get-Command remain plain PATH candidates,
    # so arbitrary non-PSHOME paths are not treated as App Execution Aliases.
    $aliasPath = $null
    $localAppData = [Environment]::GetFolderPath('LocalApplicationData')
    if (-not [string]::IsNullOrWhiteSpace($localAppData)) {
        $aliasCandidate = Join-Path $localAppData 'Microsoft\WindowsApps\pwsh.exe'
        if (Test-Path -LiteralPath $aliasCandidate -PathType Leaf) {
            $aliasPath = [IO.Path]::GetFullPath($aliasCandidate)
        }
    }
    $ordered = [Collections.Generic.List[string]]::new()
    foreach ($candidate in @($aliasPath, $realPath) + $pathCandidates) {
        if (-not [string]::IsNullOrWhiteSpace($candidate) -and -not $ordered.Contains($candidate)) {
            $ordered.Add($candidate)
        }
    }
    $selected = Select-Pwsh7Candidate -Candidates @($ordered) -Probe {
        param($candidate)
        Invoke-Pwsh7VersionProbe -Path $candidate
    }
    if ($null -eq $selected) {
        throw 'Agent continuity requires a runnable pwsh 7; no candidate passed the restricted version probe.'
    }
    # The real install directory only serves as the Modules source; when an alias is selected, Home still points at the real PSHOME.
    $realHome = if ($null -ne $realPath) { Split-Path -Parent $realPath } else { $null }
    $modulesHome = if (-not [string]::IsNullOrWhiteSpace($realHome) -and (Test-Path -LiteralPath (Join-Path $realHome 'Modules') -PathType Container)) {
        $realHome
    } else {
        Split-Path -Parent $selected.Path
    }
    $modules = Join-Path $modulesHome 'Modules'
    if (-not (Test-Path -LiteralPath $modules -PathType Container)) {
        throw "pwsh 7 built-in module directory is missing: $modules"
    }
    $pathKind = if ($selected.Path -eq $aliasPath) { 'alias' } elseif ($selected.Path -eq $realPath) { 'real' } else { 'path' }
    return [pscustomobject]@{
        Path = $selected.Path
        Home = $modulesHome
        Modules = $modules
        RealPath = $realPath
        AliasPath = $aliasPath
        EntryDirectory = Split-Path -Parent $selected.Path
        PathKind = $pathKind
        VersionMajor = 7
    }
}

function Get-AgentContinuityPtyProbeLine {
    # Accept only strict whole-line whitelists (four fixed stage values + signed numbers/unknown); lines with extra fields or
    # sensitive tails after the same prefix must be skipped, so commands/paths/environment never enter the report.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$StderrPath)
    if (-not (Test-Path -LiteralPath $StderrPath -PathType Leaf)) { return $null }
    $pattern = '^KERMINAL_ACCEPTANCE_PTY_PROBE stage=(attribute|job|create_process|unknown) raw_os_error=(-?\d+|unknown)$'
    $line = Get-Content -LiteralPath $StderrPath -ErrorAction SilentlyContinue |
        Where-Object { $_ -cmatch $pattern } |
        Select-Object -First 1
    if ([string]::IsNullOrWhiteSpace([string]$line)) { return $null }
    return [string]$line
}

function Get-AgentContinuityPtyMatrix {
    # Accept only strict whole-line whitelists: fixed shell label, fixed result enum, optional UUID session and fixed close result.
    # Probe lines are associated in order with the nearest start shell label; lines with extra fields after the same prefix are always skipped,
    # preventing commands, paths or environment from entering the report.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$StderrPath)
    if (-not (Test-Path -LiteralPath $StderrPath -PathType Leaf)) {
        return [pscustomobject]@{ lines = @(); probes = @() }
    }
    $matrixPattern = '^KERMINAL_ACCEPTANCE_PTY_MATRIX shell=(cmd|powershell|pwsh_real|pwsh_alias) (result=(start|ok|failed|timeout|cancelled|skipped)( session=[0-9a-fA-F-]{36})?|close=(ok|failed))$'
    $probePattern = '^KERMINAL_ACCEPTANCE_PTY_PROBE stage=(attribute|job|create_process|unknown) raw_os_error=(-?\d+|unknown)$'
    $lines = [Collections.Generic.List[string]]::new()
    $probes = [Collections.Generic.List[object]]::new()
    $currentShell = $null
    foreach ($line in Get-Content -LiteralPath $StderrPath -ErrorAction SilentlyContinue) {
        $text = [string]$line
        if ($text -cmatch $matrixPattern) {
            $lines.Add($text)
            if ($text -cmatch '^KERMINAL_ACCEPTANCE_PTY_MATRIX shell=(cmd|powershell|pwsh_real|pwsh_alias) result=start$') {
                $currentShell = $Matches[1]
            } elseif ($text -cmatch '^KERMINAL_ACCEPTANCE_PTY_MATRIX shell=(cmd|powershell|pwsh_real|pwsh_alias) (result=(failed|timeout|cancelled|skipped)|close=(ok|failed))$') {
                # Clear the label when a sub-item ends; later probes come from production flows outside the matrix and must not keep posing as the previous shell.
                $currentShell = $null
            }
            continue
        }
        if ($text -cmatch $probePattern) {
            $probes.Add([pscustomobject]@{
                shell = $currentShell
                line = $text
            })
        }
    }
    return [pscustomobject]@{ lines = @($lines); probes = @($probes) }
}

function Get-AcceptanceExecutableHash {
    # The wrapper only records the identity of the build artifact actually launched in this run; a missing feature is exposed by the main program's exit(2) and
    # the missing dedicated report separately, without scanning binary strings or relying on an external build receipt.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Acceptance executable is missing: $Path"
    }
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-OuterShellArguments {
    # Static tests dot-source the functions with a scriptblock so $PSScriptRoot is empty; therefore the source root and host parameters are both passed explicitly,
    # and the script entry and tests share the same decision; any missing item must fail closed before creating directories.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$SourceRoot,
        [AllowEmptyCollection()][string[]]$Arguments = @()
    )
    $missing = [Collections.Generic.List[string]]::new()
    $hasNoProfile = $false
    $hasNonInteractive = $false
    $fileIndex = -1
    for ($index = 0; $index -lt $Arguments.Count; $index++) {
        $value = [string]$Arguments[$index]
        if ($value -ieq '-NoProfile') { $hasNoProfile = $true; continue }
        if ($value -ieq '-NonInteractive') { $hasNonInteractive = $true; continue }
        # -NoLogo only suppresses the startup banner and does not change profile or interactive semantics, so common startup forms are allowed.
        if ($value -ieq '-NoLogo') { continue }
        if ($value -ieq '-File') {
            $fileIndex = $index
            break
        }
        $missing.Add($value)
    }
    # -File is allowed, but it must explicitly point at this wrapper script; otherwise a different script runs outside,
    # and the isolation and cleanup gates in this file never execute.
    $fileIsOwned = $false
    if ($fileIndex -ge 0 -and $fileIndex + 1 -lt $Arguments.Count) {
        $candidate = [IO.Path]::GetFullPath([string]$Arguments[$fileIndex + 1])
        $expected = [IO.Path]::GetFullPath((Join-Path $SourceRoot 'agent-continuity-native.ps1'))
        $fileIsOwned = $candidate.Equals($expected, [StringComparison]::OrdinalIgnoreCase)
    }
    if (-not $fileIsOwned) {
        throw 'Agent continuity wrapper must be launched with pwsh.exe -NoProfile -NonInteractive -File <agent-continuity-native.ps1>; refusing an interactive or profile-loading host.'
    }
    if (-not $hasNoProfile) {
        throw 'Agent continuity wrapper requires -NoProfile on the pwsh command line; refusing to continue with an unproven outer shell.'
    }
    if (-not $hasNonInteractive) {
        throw 'Agent continuity wrapper requires -NonInteractive on the pwsh command line; refusing to continue with an interactive host.'
    }
    if ($missing.Count -ne 0) {
        throw "Agent continuity wrapper received unsupported pwsh host arguments: $($missing -join ' ')"
    }
}

function Get-StartOverloadSignatures {
    # The shared launcher now keeps both an eight-parameter compatibility overload and a nine-parameter Job entry; the old "Start must be unique" assertion
    # would misjudge the compatibility overload as ambiguous. Collect each Start parameter list by matching parentheses instead of truncating with IndexOf(')'),
    # so default values or generics in parameters do not shift the result.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Source)

    $signatures = [Collections.Generic.List[object]]::new()
    foreach ($header in [regex]::Matches($Source, 'public\s+static\s+NativeDesktopProcess\s+Start\s*\(')) {
        $open = $header.Index + $header.Length - 1
        $depth = 0
        $close = -1
        for ($index = $open; $index -lt $Source.Length; $index++) {
            if ($Source[$index] -eq '(') { $depth++ }
            elseif ($Source[$index] -eq ')') {
                $depth--
                if ($depth -eq 0) { $close = $index; break }
            }
        }
        if ($close -lt 0) {
            throw 'The private desktop launcher Start signature is not closed.'
        }
        $parameters = @(
            $Source.Substring($open + 1, $close - $open - 1) -split ',' |
                ForEach-Object { $_.Trim() } |
                Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
        )
        $signatures.Add([pscustomobject]@{
            HeaderIndex = $header.Index
            Close = $close
            Parameters = $parameters
        })
    }
    return $signatures
}

function Get-CSharpMethodBody {
    # When taking a method body, match braces and skip string literals so braces inside strings do not end the scan early;
    # this is only used to check the Start overloads, not as a general C# parser.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][int]$CloseParenIndex
    )

    $openBrace = $Source.IndexOf('{', $CloseParenIndex + 1)
    if ($openBrace -lt 0) {
        throw 'The private desktop launcher Start body is missing.'
    }
    $depth = 0
    $inString = $false
    $escaped = $false
    for ($index = $openBrace; $index -lt $Source.Length; $index++) {
        $character = $Source[$index]
        if ($inString) {
            if ($escaped) { $escaped = $false }
            elseif ($character -eq '\') { $escaped = $true }
            elseif ($character -eq '"') { $inString = $false }
            continue
        }
        if ($character -eq '"') { $inString = $true; continue }
        if ($character -eq '{') { $depth++ }
        elseif ($character -eq '}') {
            $depth--
            if ($depth -eq 0) {
                return $Source.Substring($openBrace + 1, $index - $openBrace - 1)
            }
        }
    }
    throw 'The private desktop launcher Start body is not closed.'
}

function Assert-AgentContinuityStartContract {
    # Agent-only runs must go through the nine-parameter Job entry; the shared launcher restored the eight-parameter compatibility overload for old consumers,
    # so Start is no longer required to be unique; instead exactly two forms are accepted: eight-parameter compatibility + nine-parameter Job. The eight-parameter form may only
    # delegate to the nine-parameter form with false (preserving old consumers' no-Job behavior), and the nine-parameter form's last parameter must still be bool useJobObject.
    # Missing, duplicate, triple overloads, a non-bool last parameter, swapped parameter types or the eight-parameter form calling StartCore directly all fail closed,
    # preventing the wrong overload from bypassing Job cleanup.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Source)

    $signatures = @(Get-StartOverloadSignatures -Source $Source)
    if ($signatures.Count -ne 2) {
        throw "The private desktop launcher must expose exactly the 8-parameter compatibility overload and the 9-parameter job overload; found $($signatures.Count) Start method(s)."
    }
    $expectedPrefix = @(
        'string executable',
        'string workingDirectory',
        'string outputDirectory',
        'string stdoutPath',
        'string stderrPath',
        'string desktopName',
        'uint width',
        'uint height'
    )
    $eight = @($signatures | Where-Object { $_.Parameters.Count -eq 8 })
    $nine = @($signatures | Where-Object { $_.Parameters.Count -eq 9 })
    if ($eight.Count -ne 1 -or $nine.Count -ne 1) {
        throw 'The private desktop launcher must expose one 8-parameter and one 9-parameter Start overload.'
    }
    foreach ($overload in @($eight[0], $nine[0])) {
        for ($index = 0; $index -lt $expectedPrefix.Count; $index++) {
            if ($overload.Parameters[$index] -cne $expectedPrefix[$index]) {
                throw "The Start overload parameter $index must remain '$($expectedPrefix[$index])'."
            }
        }
    }
    if ($nine[0].Parameters[8] -cnotmatch '^bool\s+useJobObject$') {
        throw 'The ninth Start parameter must remain the bool job-object switch.'
    }
    # The eight-parameter overload may only forward to the nine-parameter form with an explicit false; if it calls StartCore directly, passes true, or builds
    # its own startup path, old consumers are silently upgraded to Job semantics or bypass the shared validation in the nine-parameter entry.
    $eightBody = Get-CSharpMethodBody -Source $Source -CloseParenIndex $eight[0].Close
    $delegations = [regex]::Matches($eightBody, '\bStart\s*\(')
    if ($delegations.Count -ne 1 -or
        $eightBody -notmatch '(?s)\bStart\s*\([^)]*,\s*false\s*\)\s*;' -or
        $eightBody -match '\btrue\b' -or
        $eightBody.Contains('StartCore') -or
        $eightBody.Contains('CreateProcess')) {
        throw 'The 8-parameter Start overload must delegate to the 9-parameter overload with useJobObject=false.'
    }
    # The nine-parameter overload must pass useJobObject through to StartCore and must not hard-code a fixed value.
    $nineBody = Get-CSharpMethodBody -Source $Source -CloseParenIndex $nine[0].Close
    if ([regex]::Matches($nineBody, '\bStartCore\s*\(').Count -ne 1 -or
        $nineBody -notmatch '(?s)\bStartCore\s*\([^)]*useJobObject') {
        throw 'The 9-parameter Start overload must forward useJobObject to StartCore.'
    }
}

function Get-AgentContinuityDesktopLauncherSource {
    # Reuse the existing launcher's private desktop, handle whitelist and stream redirection; only replace the single entry command,
    # without copying Win32 details or modifying the shared script itself.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$SourceRoot)
    $tokens = $null
    $errors = $null
    $sourcePath = Join-Path $SourceRoot 'settings-parity.ps1'
    $syntax = [System.Management.Automation.Language.Parser]::ParseFile($sourcePath, [ref]$tokens, [ref]$errors)
    if ($errors.Count -ne 0) { throw 'Cannot parse the private desktop launcher source.' }
    $assignments = @($syntax.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
            $node.Left.Extent.Text -ceq '$script:NativeDesktopLauncherSource'
    }, $true))
    if ($assignments.Count -ne 1 -or
        $assignments[0].Right.Expression -isnot [System.Management.Automation.Language.StringConstantExpressionAst]) {
        throw 'The private desktop launcher source is missing or ambiguous.'
    }
    $source = $assignments[0].Right.Expression.Value
    $old = '+ " --settings-acceptance --output-dir " + QuoteArgument(outputDirectory)'
    $new = '+ " --right-rail-acceptance --agent-continuity-only --output-dir " + QuoteArgument(outputDirectory)'
    $first = $source.IndexOf($old, [StringComparison]::Ordinal)
    if ($first -lt 0 -or $source.IndexOf($old, $first + $old.Length, [StringComparison]::Ordinal) -ge 0) {
        throw 'The existing launcher command has changed; refusing an unverified replacement.'
    }
    $result = $source.Replace($old, $new).Replace(
        'namespace Kerminal.SettingsParity',
        'namespace Kerminal.AgentContinuityAcceptance'
    )
    # The shared script is still being reworked, so these words appearing in the string is not a callable contract. The extracted body here is
    # C# and cannot be handed to the PowerShell parser; anchored regexes verify the exact shape and delegation of the eight-parameter compatibility overload and nine-parameter Job overload,
    # then check private desktop, Job and agent readback properties item by item, so old static checks do not pose as final compatibility proof.
    Assert-AgentContinuityStartContract -Source $result
    $startCoreHeaders = [regex]::Matches(
        $result,
        'private\s+static\s+NativeDesktopProcess\s+StartCore\s*\('
    )
    if ($startCoreHeaders.Count -ne 1) {
        throw 'The private desktop launcher must expose exactly one StartCore method.'
    }
    $startCoreOpen = $startCoreHeaders[0].Index + $startCoreHeaders[0].Length - 1
    $startCoreClose = $result.IndexOf(')', $startCoreOpen)
    if ($startCoreClose -lt 0) {
        throw 'The private desktop launcher StartCore signature is not closed.'
    }
    $startCoreParameters = @(
        $result.Substring($startCoreOpen + 1, $startCoreClose - $startCoreOpen - 1) -split ',' |
            Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    )
    if ($startCoreParameters.Count -ne 9) {
        throw "The private desktop launcher StartCore signature changed; expected 9 parameters, found $($startCoreParameters.Count)."
    }
    foreach ($required in @(
        'CreateDesktopW',
        'WinSta0',
        'QuoteArgument',
        'KerminalRail-settings-',
        'CreateJobObject',
        'AssignProcessToJobObject',
        'TerminateJobObject',
        'QueryActiveProcessCount',
        'JobAssigned',
        'JobCleanupVerified',
        'JobCleanupForced',
        'JobActiveProcessesAtExit',
        'DesktopClosed'
    )) {
        if (-not $result.Contains($required)) {
            throw "The private desktop launcher source lost a required safety element: $required"
        }
    }
    return $result
}

function Assert-AgentContinuityCapture {
    # Accept only PNG evidence inside this run's output directory, checking file name, PNG signature and IHDR dimensions, preventing the report from pointing
    # outside the directory, to empty files, or to mismatched placeholder artifacts. Pixels are not decoded here, so this proves the evidence file exists with
    # matching dimensions; the visible frame itself is still covered by Rust-side stable frame sampling and full-transparency rejection, and cannot be claimed as visual pass.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)]$Capture,
        [Parameter(Mandatory = $true)][string]$OutputDirectory,
        [Parameter(Mandatory = $true)][string]$Operation
    )
    $fileName = [string]$Capture.file
    if ($fileName -cne "functional-$Operation.png" -or [IO.Path]::GetFileName($fileName) -cne $fileName) {
        throw "Functional evidence file name is invalid: $Operation $fileName"
    }
    $path = Join-Path $OutputDirectory $fileName
    if (-not (Test-PathWithinRoot -Path $path -Root $OutputDirectory)) {
        throw "Functional evidence escapes the output directory: $fileName"
    }
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Functional evidence is missing: $fileName"
    }
    $bytes = [IO.File]::ReadAllBytes($path)
    if ($bytes.Length -lt 24) { throw "Functional evidence is too small: $fileName" }
    $signature = [byte[]]@(137, 80, 78, 71, 13, 10, 26, 10)
    for ($index = 0; $index -lt $signature.Length; $index++) {
        if ($bytes[$index] -ne $signature[$index]) { throw "Functional evidence is not a PNG: $fileName" }
    }
    if ([Text.Encoding]::ASCII.GetString($bytes, 12, 4) -cne 'IHDR') {
        throw "Functional evidence has no PNG IHDR chunk: $fileName"
    }
    $pngWidth = [uint64]$bytes[16] * 16777216 + [uint64]$bytes[17] * 65536 + [uint64]$bytes[18] * 256 + [uint64]$bytes[19]
    $pngHeight = [uint64]$bytes[20] * 16777216 + [uint64]$bytes[21] * 65536 + [uint64]$bytes[22] * 256 + [uint64]$bytes[23]
    if ($pngWidth -ne [uint64]$Capture.width -or $pngHeight -ne [uint64]$Capture.height) {
        throw "Functional evidence dimensions differ from the report: $fileName"
    }
    # pixelSha256 is the renderer's raw pixel digest, not the PNG file digest; it is not recomputed or compared against the file hash here,
    # only the report field format is checked, avoiding passing a file that looks like a PNG off as visible frame evidence. Real rendering conclusions still rely on
    # the Rust-side save_frame full-transparency rejection, IHDR dimensions and stable-frame wait, plus the checkpoint uniqueness below.
    if ([string]$Capture.pixelSha256 -cnotmatch '^[0-9a-f]{64}$') {
        throw "Functional evidence pixel digest is invalid: $fileName"
    }
}

function Assert-AgentContinuityReport {
    # After the run, closure still comes from the report and real evidence: mode, isolation, config root, process identity, 12 checkpoints
    # and an empty remote collection list must all hold at once; a process exit code alone cannot claim acceptance is complete.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)]$Report,
        [Parameter(Mandatory = $true)][string]$OutputDirectory,
        [Parameter(Mandatory = $true)][string]$ConfigDirectory,
        [Parameter(Mandatory = $true)][string]$DesktopName,
        [Parameter(Mandatory = $true)][int]$ProcessId,
        [Parameter(Mandatory = $true)][uint32]$Width,
        [Parameter(Mandatory = $true)][uint32]$Height
    )
    Assert-True ([int]$Report.schemaVersion -eq 6) 'Agent continuity report schemaVersion must be 6.'
    Assert-True ([string]$Report.captureMode -ceq 'native_local_agent_continuity_same_tab_split_without_fixture') 'Agent continuity report captureMode is unexpected.'
    Assert-True ([string]$Report.captureBackend -ceq 'native_window_render_to_image') 'Agent continuity report captureBackend is unexpected.'
    Assert-True ([string]$Report.fixtureHostId -ceq 'agent-continuity-local') 'Agent continuity report host identity is unexpected.'
    Assert-True ([string]$Report.fixtureHostKeyPolicy -ceq 'not_applicable_local_profile_without_remote_fixture') 'Agent continuity report host-key policy is unexpected.'
    Assert-True (-not [bool]$Report.windowVisible) 'Agent continuity window must stay hidden.'
    Assert-True ([uint32]$Report.requestedWindowWidth -eq $Width) 'Agent continuity requested width differs from the launcher.'
    Assert-True ([uint32]$Report.requestedWindowHeight -eq $Height) 'Agent continuity requested height differs from the launcher.'
    Assert-True ([double]$Report.windowWidth -gt 0 -and [double]$Report.windowHeight -gt 0) 'Agent continuity window size is invalid.'
    $reportedConfig = [IO.Path]::GetFullPath([string]$Report.configDirectory)
    $reportedSource = [IO.Path]::GetFullPath([string]$Report.fixtureConfigSource)
    $expectedConfig = [IO.Path]::GetFullPath($ConfigDirectory)
    Assert-True ($reportedConfig.Equals($expectedConfig, [StringComparison]::OrdinalIgnoreCase)) 'Agent continuity report configDirectory is not the isolated output config.'
    Assert-True ($reportedSource.Equals($expectedConfig, [StringComparison]::OrdinalIgnoreCase)) 'Agent continuity report fixtureConfigSource is not the isolated output config.'
    $isolation = $Report.nativeIsolation
    Assert-True ($null -ne $isolation) 'Agent continuity report has no native isolation evidence.'
    Assert-True ([bool]$isolation.platformSupported) 'Agent continuity isolation is not platform-supported.'
    Assert-True ([bool]$isolation.isolationProven) 'Agent continuity isolation is not proven.'
    Assert-True ($null -ne $isolation.uiThreadId) 'Agent continuity isolation has no UI thread identity.'
    Assert-True ([string]$isolation.uiThreadDesktopName -ceq $DesktopName) 'Agent continuity UI thread does not own the private desktop.'
    Assert-True (-not [string]::IsNullOrWhiteSpace([string]$isolation.inputDesktopName)) 'Agent continuity isolation has no input desktop identity.'
    Assert-True ([string]$isolation.inputDesktopName -cne $DesktopName) 'Agent continuity desktop is the input desktop.'
    Assert-True ([int]$isolation.processId -eq $ProcessId) 'Agent continuity isolation process identity differs from the launcher handle.'
    Assert-True (@($Report.themes).Count -eq 0) 'Agent continuity report must not contain remote theme captures.'
    foreach ($remoteProperty in @('tmuxPresentations', 'containerPresentations')) {
        $property = $Report.PSObject.Properties[$remoteProperty]
        Assert-True ($null -eq $property -or @($property.Value).Count -eq 0) "Agent continuity report contains remote captures: $remoteProperty"
    }
    $expectedOperations = @(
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
    $records = @($Report.functional)
    Assert-True ($records.Count -eq $expectedOperations.Count) 'Agent continuity report checkpoint count is unexpected.'
    foreach ($operation in $expectedOperations) {
        $matches = @($records | Where-Object { [string]$_.operation -ceq $operation })
        Assert-True ($matches.Count -eq 1) "Agent continuity report checkpoint is missing or duplicated: $operation"
        $record = $matches[0]
        Assert-True (-not [string]::IsNullOrWhiteSpace([string]$record.outcome)) "Agent continuity checkpoint has no outcome: $operation"
        Assert-AgentContinuityCapture -Capture $record.evidence -OutputDirectory $OutputDirectory -Operation $operation
    }
}

function Assert-AgentContinuityDirectories {
    # The success path must leave a brand-new local profile, report and evidence, and must not leave host, known_hosts,
    # vault/key or uncleaned agent-continuity run directories.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$RunDirectory,
        [Parameter(Mandatory = $true)][string]$OutputDirectory,
        [Parameter(Mandatory = $true)][string]$ConfigDirectory,
        [Parameter(Mandatory = $true)][string]$ShellPath
    )
    Assert-True (Test-PathWithinRoot -Path $OutputDirectory -Root $RunDirectory) 'Agent continuity output is outside the run directory.'
    $profilePath = Join-Path $ConfigDirectory 'profiles\agent-continuity-local.toml'
    if (-not (Test-Path -LiteralPath $profilePath -PathType Leaf)) {
        throw 'Agent continuity local profile is missing.'
    }
    $profile = [IO.File]::ReadAllText($profilePath)
    $workingDirectory = Join-Path $OutputDirectory ''
    $workingDirectory = $workingDirectory.TrimEnd('\')
    $escapedShellPath = $ShellPath.Replace('\', '\\')
    foreach ($requiredLine in @(
        'schema_version = 1',
        'id = "agent-continuity-local"',
        ('shell = "' + $escapedShellPath + '"'),
        'args = ["-NoLogo", "-NoProfile"]',
        ('cwd = "' + $workingDirectory.Replace('\', '\\') + '"'),
        'is_default = true'
    )) {
        if (-not $profile.Contains($requiredLine)) {
            throw "Agent continuity local profile lacks: $requiredLine"
        }
    }
    if (Test-Path -LiteralPath (Join-Path $ConfigDirectory 'hosts')) {
        throw 'Agent continuity config unexpectedly contains hosts.'
    }
    # The isolated config generates its own vault-key.toml; only this single expected path is allowed, and other
    # vault/known_hosts/key files are still rejected, avoiding copying user credentials or host keys into the acceptance directory.
    $expectedVaultKey = Join-Path $ConfigDirectory 'secrets\vault-key.toml'
    $forbidden = @(Get-ChildItem -LiteralPath $ConfigDirectory -Recurse -Force -File -ErrorAction Stop | Where-Object {
        $_.FullName -ine $expectedVaultKey -and
        ($_.Name -match '^(known_hosts|vault.*|id_.*)$' -or $_.Extension -in @('.key', '.pem'))
    })
    if ($forbidden.Count -ne 0) {
        throw "Agent continuity config contains credential or host-key material: $($forbidden.Name -join ', ')"
    }
    $leftoverRuns = @(Get-ChildItem -LiteralPath $OutputDirectory -Force -Directory -ErrorAction Stop | Where-Object {
        $_.Name -like 'agent-continuity-*'
    })
    if ($leftoverRuns.Count -ne 0) {
        throw "Agent continuity run directory was not cleaned: $($leftoverRuns.Name -join ', ')"
    }
}

function Assert-NoResidualProcess {
    # The Job Object active-process count is the primary cleanup evidence; read-only CIM cross-checks command lines referencing and descendants,
    # excluding the current process and its ancestors, so launching the wrapper does not misjudge because the run directory appears in the parent shell command line.
    # Read-only snapshots, no processes killed by PID; brief polling leaves a convergence window for normal shutdown, and timeout still fails closed.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][string]$RunDirectory,
        [Parameter(Mandatory = $true)][int]$ProcessId,
        [long]$CreationTimeUtcTicks = 0,
        [int]$WaitMilliseconds = 3000
    )
    $excluded = [Collections.Generic.HashSet[int]]::new()
    [void]$excluded.Add($PID)
    [void]$excluded.Add($ProcessId)
    $current = $PID
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        $snapshot = @(Get-CimInstance -ClassName Win32_Process -ErrorAction Stop)
        $byParent = @{}
        foreach ($entry in $snapshot) {
            $parentId = [int]$entry.ParentProcessId
            if (-not $byParent.ContainsKey($parentId)) {
                $byParent[$parentId] = [Collections.Generic.List[object]]::new()
            }
            $byParent[$parentId].Add($entry)
        }
        $ancestor = $PID
        for ($depth = 0; $depth -lt 32; $depth++) {
            $entry = $snapshot | Where-Object { [int]$_.ProcessId -eq $ancestor } | Select-Object -First 1
            if ($null -eq $entry) { break }
            $parent = [int]$entry.ParentProcessId
            if ($parent -le 0 -or -not $excluded.Add($parent)) { break }
            $ancestor = $parent
        }

        $descendants = [Collections.Generic.List[object]]::new()
        $pending = [Collections.Generic.Queue[int]]::new()
        $pending.Enqueue($ProcessId)
        $visited = [Collections.Generic.HashSet[int]]::new()
        [void]$visited.Add($ProcessId)
        while ($pending.Count -gt 0) {
            $parentId = $pending.Dequeue()
            if (-not $byParent.ContainsKey($parentId)) { continue }
            foreach ($child in $byParent[$parentId]) {
                $childId = [int]$child.ProcessId
                if ($childId -le 0 -or -not $visited.Add($childId) -or $excluded.Contains($childId)) { continue }
                # The parent PID may be reused; if the starting process's creation time is available, only records no earlier than it count as descendants.
                $createdTicks = 0L
                if ($null -ne $child.CreationDate) {
                    try { $createdTicks = ([datetime]$child.CreationDate).ToUniversalTime().Ticks } catch { $createdTicks = 0L }
                }
                if ($CreationTimeUtcTicks -gt 0 -and $createdTicks -gt 0 -and $createdTicks -lt $CreationTimeUtcTicks) {
                    continue
                }
                $descendants.Add($child)
                $pending.Enqueue($childId)
            }
        }

        $residual = @($snapshot | Where-Object {
            -not $excluded.Contains([int]$_.ProcessId) -and
            -not [string]::IsNullOrWhiteSpace([string]$_.CommandLine) -and
            ([string]$_.CommandLine).IndexOf($RunDirectory, [StringComparison]::OrdinalIgnoreCase) -ge 0
        })
        if ($descendants.Count -eq 0 -and $residual.Count -eq 0) { return }
        if ($deadline.ElapsedMilliseconds -ge $WaitMilliseconds) {
            $details = @($descendants + $residual) |
                Sort-Object -Property ProcessId -Unique |
                ForEach-Object { '{0}:{1}' -f $_.ProcessId, $_.Name }
            throw "Residual process still references or descends from the isolated run; cleanup is unproven: $($details -join ', ')"
        }
        Start-Sleep -Milliseconds 100
    }
}

if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) {
    throw 'agent-continuity-native.ps1 must be launched by PowerShell 7 (pwsh.exe).'
}
if ([Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
    throw 'agent-continuity-native.ps1 only supports Windows private desktops.'
}
# The wrapper process's own host arguments are part of the isolation boundary: user profile, interactive history or unknown startup switches must not be silently accepted.
# Fail closed before creating any directory or modifying the environment, so an unmet isolation precondition leaves no partial run state.
Assert-OuterShellArguments -SourceRoot $PSScriptRoot -Arguments @(
    [Environment]::GetCommandLineArgs() | Select-Object -Skip 1
)

$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$pwsh = Resolve-Pwsh7
# Report only the effective path kind and the actually verified major version, without outputting candidate paths or the user environment.
Write-Host "pwsh 7 probe: pathKind=$($pwsh.PathKind) major=$($pwsh.VersionMajor)"
$executable = if ([string]::IsNullOrWhiteSpace($ExecutablePath)) {
    Join-Path $repositoryRoot "target\$BuildProfile\kerminal.exe"
} else {
    [IO.Path]::GetFullPath($ExecutablePath)
}

if ([string]::IsNullOrWhiteSpace($RunDirectory)) {
    $runBase = Join-Path $repositoryRoot 'target\acceptance\agent-continuity-native'
    $runRoot = Join-Path $runBase ([Guid]::NewGuid().ToString('N'))
} elseif ([IO.Path]::IsPathRooted($RunDirectory)) {
    $runRoot = [IO.Path]::GetFullPath($RunDirectory)
} else {
    $runRoot = [IO.Path]::GetFullPath((Join-Path $repositoryRoot $RunDirectory))
}
Assert-RunDirectoryText -Text $runRoot
Assert-PathOutsideUserConfiguration -Path $runRoot
Assert-NoReparsePoint -Path $runRoot
if (Test-Path -LiteralPath $runRoot) {
    throw "Agent continuity run directory already exists: $runRoot"
}
$outputDirectory = Join-Path $runRoot 'output'
$configDirectory = Join-Path $outputDirectory 'config'
$profileRoot = Join-Path $runRoot 'environment\user'
$appDataRoaming = Join-Path $profileRoot 'AppData\Roaming'
$appDataLocal = Join-Path $profileRoot 'AppData\Local'
$tempRoot = Join-Path $runRoot 'environment\Temp'
$environmentConfig = Join-Path $runRoot 'environment-config'
$xdgConfig = Join-Path $runRoot 'environment\xdg\config'
$xdgData = Join-Path $runRoot 'environment\xdg\data'
$xdgCache = Join-Path $runRoot 'environment\xdg\cache'
$xdgState = Join-Path $runRoot 'environment\xdg\state'
$desktopName = 'KerminalRail-settings-agent-{0}' -f [Guid]::NewGuid().ToString('N')
$stdoutPath = Join-Path $runRoot 'app-stdout.log'
$stderrPath = Join-Path $runRoot 'app-stderr.log'

$inheritedKerminalNames = @(Get-InheritedKerminalEnvironmentNames)
$environmentNames = @(
    'USERPROFILE', 'HOME', 'HOMEDRIVE', 'HOMEPATH', 'APPDATA', 'LOCALAPPDATA',
    'TEMP', 'TMP', 'TMPDIR', 'PATH', 'PSModulePath',
    'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'XDG_STATE_HOME',
    'POWERSHELL_TELEMETRY_OPTOUT', 'POWERSHELL_UPDATECHECK',
    'DOTNET_CLI_TELEMETRY_OPTOUT', 'DOTNET_NOLOGO', 'DOTNET_CLI_HOME', 'NUGET_PACKAGES',
    'KERMINAL_CONFIG_ROOT', 'KERMINAL_RIGHT_RAIL_FIXTURE_MANIFEST',
    'KERMINAL_SFTP_FOLLOW_MANIFEST', 'KERMINAL_SETTINGS_ACCEPTANCE_SCOPE',
    'KERMINAL_ACCEPTANCE_PWSH', 'KERMINAL_ACCEPTANCE_PTY_PROBE',
    'KERMINAL_ACCEPTANCE_PWSH_REAL', 'KERMINAL_ACCEPTANCE_PWSH_ALIAS',
    'KERMINAL_ACCEPTANCE_UI_SCALE'
)
$previousEnvironment = Get-ProcessEnvironmentSnapshot -Names $environmentNames
$previousKerminalEnvironment = if ($inheritedKerminalNames.Count -gt 0) {
    Get-ProcessEnvironmentSnapshot -Names $inheritedKerminalNames
} else {
    @{}
}
$nativeProcess = $null
$runFailure = $null
$cleanupFailures = [Collections.Generic.List[string]]::new()
$desktopClosed = $false
$jobAssigned = $false
# Only set to true after the loop clearing inherited switches has run completely; the receipt cannot be hard-coded true, otherwise a mid-loop cleanup failure
# would report incomplete clearing as isolated.
$otherKerminalEnvironmentCleared = $false
$jobCleanupVerified = $false
$jobCleanupForced = $false
$jobActiveProcessesAtExit = $null
$report = $null
$processId = $null
$processCreationTimeUtcTicks = 0L
$exitCode = $null
$executableHash = $null

try {
    [void][IO.Directory]::CreateDirectory($runRoot)
    foreach ($directory in @(
        $environmentConfig,
        $profileRoot,
        (Join-Path $profileRoot 'Documents\PowerShell\Modules'),
        (Join-Path $appDataRoaming 'Microsoft\Windows\PowerShell\PSReadLine'),
        (Join-Path $appDataLocal 'Microsoft\Windows\PowerShell'),
        (Join-Path $profileRoot '.dotnet'),
        (Join-Path $profileRoot '.nuget\packages'),
        $tempRoot,
        $xdgConfig,
        $xdgData,
        $xdgCache,
        $xdgState
    )) {
        [void][IO.Directory]::CreateDirectory($directory)
    }
    if (Test-Path -LiteralPath $outputDirectory) {
        throw "Agent continuity output directory already exists: $outputDirectory"
    }

    $drive = [IO.Path]::GetPathRoot($profileRoot)
    if ([string]::IsNullOrWhiteSpace($drive)) { throw 'Cannot resolve the isolated home drive.' }
    $drive = $drive.TrimEnd('\')
    if ($drive -notmatch '^[A-Za-z]:$') {
        throw "Agent continuity isolated home must be on a local drive, found root: $drive"
    }
    $homePath = $profileRoot.Substring($drive.Length)
    if (-not $homePath.StartsWith('\')) { $homePath = '\' + $homePath }
    $basePath = if ($previousEnvironment['PATH'].Present) { [string]$previousEnvironment['PATH'].Value } else { '' }
    $childPath = if ([string]::IsNullOrWhiteSpace($basePath)) { $pwsh.EntryDirectory } else { $pwsh.EntryDirectory + ';' + $basePath }

    Set-ProcessEnvironmentValue -Name 'USERPROFILE' -Value $profileRoot
    Set-ProcessEnvironmentValue -Name 'HOME' -Value $profileRoot
    Set-ProcessEnvironmentValue -Name 'HOMEDRIVE' -Value $drive
    Set-ProcessEnvironmentValue -Name 'HOMEPATH' -Value $homePath
    Set-ProcessEnvironmentValue -Name 'APPDATA' -Value $appDataRoaming
    Set-ProcessEnvironmentValue -Name 'LOCALAPPDATA' -Value $appDataLocal
    Set-ProcessEnvironmentValue -Name 'TEMP' -Value $tempRoot
    Set-ProcessEnvironmentValue -Name 'TMP' -Value $tempRoot
    Set-ProcessEnvironmentValue -Name 'TMPDIR' -Value $tempRoot
    Set-ProcessEnvironmentValue -Name 'PATH' -Value $childPath
    Set-ProcessEnvironmentValue -Name 'PSModulePath' -Value $pwsh.Modules
    Set-ProcessEnvironmentValue -Name 'XDG_CONFIG_HOME' -Value $xdgConfig
    Set-ProcessEnvironmentValue -Name 'XDG_DATA_HOME' -Value $xdgData
    Set-ProcessEnvironmentValue -Name 'XDG_CACHE_HOME' -Value $xdgCache
    Set-ProcessEnvironmentValue -Name 'XDG_STATE_HOME' -Value $xdgState
    Set-ProcessEnvironmentValue -Name 'POWERSHELL_TELEMETRY_OPTOUT' -Value '1'
    Set-ProcessEnvironmentValue -Name 'POWERSHELL_UPDATECHECK' -Value 'Off'
    Set-ProcessEnvironmentValue -Name 'DOTNET_CLI_TELEMETRY_OPTOUT' -Value '1'
    Set-ProcessEnvironmentValue -Name 'DOTNET_NOLOGO' -Value '1'
    Set-ProcessEnvironmentValue -Name 'DOTNET_CLI_HOME' -Value (Join-Path $profileRoot '.dotnet')
    Set-ProcessEnvironmentValue -Name 'NUGET_PACKAGES' -Value (Join-Path $profileRoot '.nuget\packages')
    foreach ($name in $inheritedKerminalNames) {
        # Old values captured in $environmentNames are restored in finally; remove them here first so child processes inherit no arbitrary switches.
        Set-ProcessEnvironmentValue -Name $name -Value $null
    }
    $otherKerminalEnvironmentCleared = $true
    Set-ProcessEnvironmentValue -Name 'KERMINAL_CONFIG_ROOT' -Value $environmentConfig
    # The verified absolute pwsh path is passed to the acceptance profile builder, avoiding child processes resolving an alias or shim via PATH;
    # this value is read before the app creates the profile and is then removed by the app's own KERMINAL_* cleanup.
    Set-ProcessEnvironmentValue -Name 'KERMINAL_ACCEPTANCE_PWSH' -Value $pwsh.Path
    # The local PTY spawn probe only accepts an explicit 1; the app boot captures it before clearing and resets it only for Agent-only runs.
    Set-ProcessEnvironmentValue -Name 'KERMINAL_ACCEPTANCE_PTY_PROBE' -Value '1'
    # The matrix needs two absolute paths for the real install and the alias; pass null when missing so the app reports skipped instead of success.
    Set-ProcessEnvironmentValue -Name 'KERMINAL_ACCEPTANCE_PWSH_REAL' -Value $pwsh.RealPath
    Set-ProcessEnvironmentValue -Name 'KERMINAL_ACCEPTANCE_PWSH_ALIAS' -Value $pwsh.AliasPath
    # In-window UI rem/font scaling; the report notes this is not system DPI emulation.
    Set-ProcessEnvironmentValue -Name 'KERMINAL_ACCEPTANCE_UI_SCALE' -Value $UiScale.ToString([Globalization.CultureInfo]::InvariantCulture)
    Set-ProcessEnvironmentValue -Name 'KERMINAL_RIGHT_RAIL_FIXTURE_MANIFEST' -Value $null
    Set-ProcessEnvironmentValue -Name 'KERMINAL_SFTP_FOLLOW_MANIFEST' -Value $null
    Set-ProcessEnvironmentValue -Name 'KERMINAL_SETTINGS_ACCEPTANCE_SCOPE' -Value $null

    $executableHash = Get-AcceptanceExecutableHash -Path $executable
    $launcherSource = Get-AgentContinuityDesktopLauncherSource -SourceRoot $PSScriptRoot
    if (-not ('Kerminal.AgentContinuityAcceptance.NativeDesktopLauncher' -as [type])) {
        Add-Type -TypeDefinition $launcherSource -Language CSharp
    }
    $nativeProcess = [Kerminal.AgentContinuityAcceptance.NativeDesktopLauncher]::Start(
        $executable,
        $repositoryRoot,
        $outputDirectory,
        $stdoutPath,
        $stderrPath,
        $desktopName,
        [uint32]$Width,
        [uint32]$Height,
        $true
    )
    # Handle identity is pinned right after launch: even if it later times out, the failure receipt still points at this run's exact process,
    # and termination later only uses that handle or its Job Object, never looking up or killing a process by a reusable PID.
    $processId = [int]$nativeProcess.ProcessId
    $processCreationTimeUtcTicks = [long]$nativeProcess.CreationTimeUtcTicks
    $jobAssigned = [bool]$nativeProcess.JobAssigned
    if (-not $jobAssigned) {
        throw 'The launcher did not assign the owned acceptance process to a job object; descendant cleanup cannot be proven.'
    }
    if (-not $nativeProcess.WaitForExit([uint32]($TimeoutSeconds * 1000))) {
        throw [TimeoutException]::new("Agent continuity acceptance timed out after $TimeoutSeconds seconds; the owned job object will be terminated and verified before cleanup is reported.")
    }
    $exitCode = [int]$nativeProcess.GetExitCode()
    if ($exitCode -ne 0) { throw "Agent continuity acceptance exited with code $exitCode." }

    $reportPath = Join-Path $outputDirectory 'report.json'
    if (-not (Test-Path -LiteralPath $reportPath -PathType Leaf)) {
        throw 'Agent continuity report.json is missing.'
    }
    try { $report = Get-Content -LiteralPath $reportPath -Raw | ConvertFrom-Json }
    catch { throw 'Agent continuity report.json is not valid JSON.' }
    Assert-AgentContinuityReport -Report $report -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory `
        -DesktopName $desktopName -ProcessId $processId -Width $Width -Height $Height
    Assert-AgentContinuityDirectories -RunDirectory $runRoot -OutputDirectory $outputDirectory -ConfigDirectory $configDirectory -ShellPath $pwsh.Path
    Assert-NoResidualProcess -RunDirectory $runRoot -ProcessId $processId -CreationTimeUtcTicks $processCreationTimeUtcTicks
}
catch {
    $runFailure = $_
}
finally {
    if ($null -ne $nativeProcess) {
        $wasRunning = -not $nativeProcess.WaitForExit(0)
        if ($wasRunning) {
            try {
                if ($jobAssigned) {
                    $nativeProcess.TerminateJobAndWait(1, 30000)
                } else {
                    $nativeProcess.Terminate(1)
                    $cleanupFailures.Add('The launcher-owned process was terminated by its exact handle, but no job object proves descendant cleanup.')
                }
                if (-not $nativeProcess.WaitForExit(30000)) {
                    throw 'The launcher-owned process did not exit after owned process-tree termination.'
                }
            }
            catch {
                $cleanupFailures.Add("Owned process-tree termination failed: $($_.Exception.Message)")
            }
        }
        if ($nativeProcess.WaitForExit(0)) {
            try {
                $nativeProcess.Dispose()
            }
            catch {
                $cleanupFailures.Add("Private desktop/job cleanup failed: $($_.Exception.Message)")
            }
            finally {
                # Dispose checks the Job active process count before closing the handle; even if closing other handles throws,
                # these identities and counts must still be written to the receipt, avoiding reading handle close failure as no descendant evidence.
                $desktopClosed = [bool]$nativeProcess.DesktopClosed
                $jobAssigned = [bool]$nativeProcess.JobAssigned
                $jobCleanupVerified = [bool]$nativeProcess.JobCleanupVerified
                $jobCleanupForced = [bool]$nativeProcess.JobCleanupForced
                $jobActiveProcessesAtExit = [uint32]$nativeProcess.JobActiveProcessesAtExit
            }
        } else {
            $cleanupFailures.Add('The launcher-owned process is still running; the private desktop and job object were left open and cleanup is unproven.')
        }
    }
    foreach ($name in $environmentNames) {
        try {
            $previous = $previousEnvironment[$name]
            Set-ProcessEnvironmentValue -Name $name -Value $(if ($previous.Present) { $previous.Value } else { $null })
        }
        catch {
            $cleanupFailures.Add("Environment restoration failed for ${name}: $($_.Exception.Message)")
        }
    }
    foreach ($name in $inheritedKerminalNames) {
        try {
            $previous = $previousKerminalEnvironment[$name]
            Set-ProcessEnvironmentValue -Name $name -Value $(if ($previous.Present) { $previous.Value } else { $null })
        }
        catch {
            $cleanupFailures.Add("Inherited KERMINAL environment restoration failed for ${name}: $($_.Exception.Message)")
        }
    }
}

# The proof gate must include cleanupFailures so failure receipts are also persisted; errors must not be thrown only on the success branch and lose handle/Job readback.
if ($null -ne $nativeProcess) {
    if (-not $desktopClosed) {
        $cleanupFailures.Add('The private desktop handle did not report a confirmed close; refusing to report success.')
    }
    if (-not $jobAssigned) {
        $cleanupFailures.Add('The launcher did not expose an owned job object, so descendant cleanup is unproven.')
    } elseif ($jobCleanupForced) {
        # Forced termination only proves the Job was emptied, not that descendants exited naturally; a success receipt must reject such pretense.
        $cleanupFailures.Add('The owned job object required forced termination; natural descendant reclamation was not proven.')
    } elseif (-not $jobCleanupVerified) {
        $cleanupFailures.Add("The owned job object did not verify an empty process set at exit (active=$jobActiveProcessesAtExit).")
    }
}

$failureMessages = [Collections.Generic.List[string]]::new()
if ($null -ne $runFailure) { $failureMessages.Add([string]$runFailure.Exception.Message) }
foreach ($message in $cleanupFailures) { $failureMessages.Add($message) }
# Success and failure receipts keep the same strictly filtered matrix evidence; probe lines are associated with shell labels in order.
$ptyProbeLine = Get-AgentContinuityPtyProbeLine -StderrPath $stderrPath
$ptyMatrix = Get-AgentContinuityPtyMatrix -StderrPath $stderrPath
if ($failureMessages.Count -ne 0) {
    $failureText = $failureMessages -join '; '
    $descendantTreeProven = $jobAssigned -and $jobCleanupVerified -and -not $jobCleanupForced
    if (Test-Path -LiteralPath $runRoot) {
        try {
            $failureResult = [ordered]@{
                schemaVersion = 1
                status = 'failed'
                processId = $processId
                processCreationTimeUtcTicks = $processCreationTimeUtcTicks
                exitCode = $exitCode
                privateDesktopClosed = $desktopClosed
                jobAssigned = $jobAssigned
                jobCleanupVerified = $jobCleanupVerified
                jobCleanupForced = $jobCleanupForced
                jobActiveProcessesAtExit = $jobActiveProcessesAtExit
                descendantTreeProven = $descendantTreeProven
                executableSha256 = $executableHash
                pwshPathKind = [string]$pwsh.PathKind
                pwshVersionMajor = [int]$pwsh.VersionMajor
                uiScale = [double]$UiScale
                uiScaleKind = 'window_rem_not_system_dpi'
                runDirectory = $runRoot
                outputDirectory = $outputDirectory
                knownFolderApiCovered = $false
                userTokenIsolated = $false
                otherKerminalEnvironmentCleared = $otherKerminalEnvironmentCleared
                isolationScope = 'Process environment, output paths, private desktop and owned job object only; Windows KnownFolder API and same-user token are not redirected.'
                failure = $failureText
                ptyProbe = $ptyProbeLine
                ptyMatrix = @($ptyMatrix.lines)
                ptyProbes = @($ptyMatrix.probes)
                cleanupFailures = @($cleanupFailures)
            }
            Write-Utf8 -Path (Join-Path $runRoot 'process-result.json') -Content ((ConvertTo-Json -InputObject $failureResult) + [Environment]::NewLine)
        }
        catch {
            $failureText = $failureText + '; failed to write process-result.json: ' + $_.Exception.Message
        }
    }
    throw $failureText
}
$descendantTreeProven = $jobAssigned -and $jobCleanupVerified -and -not $jobCleanupForced

$result = [ordered]@{
    schemaVersion = 1
    status = 'passed'
    processId = $processId
    processCreationTimeUtcTicks = $processCreationTimeUtcTicks
    exitCode = $exitCode
    privateDesktopClosed = $desktopClosed
    desktopName = $desktopName
    jobAssigned = $jobAssigned
    jobCleanupVerified = $jobCleanupVerified
    jobCleanupForced = $jobCleanupForced
    jobActiveProcessesAtExit = $jobActiveProcessesAtExit
    descendantTreeProven = $descendantTreeProven
    executableSha256 = $executableHash
    pwshPathKind = [string]$pwsh.PathKind
    pwshVersionMajor = [int]$pwsh.VersionMajor
    uiScale = [double]$UiScale
    uiScaleKind = 'window_rem_not_system_dpi'
    runDirectory = $runRoot
    outputDirectory = $outputDirectory
    reportCaptureMode = [string]$report.captureMode
    knownFolderApiCovered = $false
    userTokenIsolated = $false
    otherKerminalEnvironmentCleared = $otherKerminalEnvironmentCleared
    launcherCleanupProven = $desktopClosed -and $descendantTreeProven
    ptyProbe = $ptyProbeLine
    ptyMatrix = @($ptyMatrix.lines)
    ptyProbes = @($ptyMatrix.probes)
    cleanupScope = 'Exact launcher process, private desktop handle, and owned job object; the job active process count was verified zero at exit without forced termination. Windows KnownFolder API and same-user token are not redirected.'
}
Write-Utf8 -Path (Join-Path $runRoot 'process-result.json') -Content ((ConvertTo-Json -InputObject $result) + [Environment]::NewLine)
Write-Host "Agent continuity acceptance completed: $runRoot"
