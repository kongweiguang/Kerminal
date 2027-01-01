#requires -Version 7.0
# @author kongweiguang
<#
.SYNOPSIS
Runs real NSIS fresh install, in-place upgrade, passive locked-file regression and first-start acceptance on a one-shot GitHub-hosted Windows runner.

.DESCRIPTION
Runs /S and /P with the staged, digest-verified installers; existing fresh-install, uninstall and /S upgrade assertions stay unchanged,
/P additionally verifies the running main binary, exclusive locks and FILE_SHARE_DELETE shared delete locks, and reads real HKCU uninstall entries and protocol keys.
First fresh-install and uninstall the new version, then verify on legacy/blocked data root fixtures that the installer neither aborts nor rewrites user data,
then install v0.3.48 and run passive regression and a new-version in-place upgrade. Full app acceptance only starts the new version; the old version is used only in a short isolated directory
for the running-lock scenarios; finally check format markers, migration backups, settings readback, first frame and staging cleanup, then reclaim all resources.

The script hard-refuses to run outside GitHub-hosted, avoiding installing over or overwriting real user data on this machine. Downloaded content never enters the
trusted harness checkout; installers must live in a separate staging directory outside the checkout.

.PARAMETER NewInstaller
The digest-verified new-version NSIS installer, in the staging directory.

.PARAMETER OldInstaller
The digest-verified legacy v0.3.48 NSIS installer, in the staging directory.

.PARAMETER WorkRoot
An empty working directory dedicated to this harness run; must not be shared with the installer staging directory.

.PARAMETER EvidenceRoot
Evidence root; the script writes the install/ subdirectory and summary.md without overwriting provenance records.

.PARAMETER FixtureSettings
The trusted checkout's v0.3.45 settings fixture, used to build a synthetic 0.3 data root.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$NewInstaller,

    [Parameter(Mandatory = $true)]
    [string]$OldInstaller,

    [Parameter(Mandatory = $true)]
    [string]$WorkRoot,

    [Parameter(Mandatory = $true)]
    [string]$EvidenceRoot,

    [Parameter(Mandatory = $true)]
    [string]$FixtureSettings,

    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+$')]
    [string]$ExpectedNewVersion,

    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+$')]
    [string]$ExpectedOldVersion,

    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[0-9a-fA-F]{64}$')]
    [string]$ExpectedNewSha256,

    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[0-9a-fA-F]{64}$')]
    [string]$ExpectedOldSha256
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# A real install writes HKCU and user directories, which may only happen on a one-shot hosted runner; local execution could overwrite a real installation.
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:RUNNER_OS -ne 'Windows') {
    throw '此 harness 会执行真实 NSIS 安装，只允许在一次性 GitHub-hosted Windows runner 上运行。'
}

$script:RepoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$script:RealLocalAppData = [Environment]::GetEnvironmentVariable('LOCALAPPDATA', 'Process')
$script:RealUserProfile = [Environment]::GetEnvironmentVariable('USERPROFILE', 'Process')
$script:DefaultInstallDir = Join-Path $script:RealLocalAppData 'Kerminal'
$script:ExeName = 'kerminal.exe'
$script:UninstallRoot = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
$script:MachineUninstallRoot = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
$script:ManufacturerKey = 'HKCU:\Software\github\Kerminal'
$script:ProtocolKey = 'HKCU:\Software\Classes\kerminal'
$script:MarkerName = '.kerminal-format.toml'
$script:BootMarkerName = 'plugins\.boot.toml'
$script:MigrationDirName = '.kerminal-migration'
$script:ExpectedNewHash = $ExpectedNewSha256.ToLowerInvariant()
$script:ExpectedOldHash = $ExpectedOldSha256.ToLowerInvariant()
$script:EvidenceRoot = [IO.Path]::GetFullPath($EvidenceRoot)
$script:InstallEvidence = Join-Path $script:EvidenceRoot 'install'
$script:CaseRoot = $null
$script:AppProcess = $null
$script:InstalledDirs = [Collections.Generic.List[string]]::new()
$script:CleanupErrors = [Collections.Generic.List[string]]::new()
$script:SavedConfigRoot = [Environment]::GetEnvironmentVariable('KERMINAL_CONFIG_ROOT', 'Process')
# An empty string differs from missing: treating it as unset avoids finally writing back an invalid override.
if ([string]::IsNullOrEmpty($script:SavedConfigRoot)) { $script:SavedConfigRoot = $null }
$script:FormalRootFixtureOwned = $false
$script:Failure = $null

function Write-JsonFile {
    <#
    JSON is uniformly UTF-8 without BOM, avoiding the Windows default encoding breaking downstream tools and manual review.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][object]$Value
    )

    # InputObject ensures empty arrays are written as [], so failure evidence leaves no unparseable empty JSON file.
    $json = ConvertTo-Json -InputObject $Value -Depth 30
    [IO.File]::WriteAllText($Path, $json + "`n", [Text.UTF8Encoding]::new($false))
}

function Assert-True {
    <#
    Write acceptance conditions as explicit failures; any unmet condition stops immediately and goes to unified cleanup, never continuing to install or start.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][bool]$Condition,
        [Parameter(Mandatory = $true)][string]$Message
    )

    if (-not $Condition) {
        throw $Message
    }
}

function Assert-NoCleanupErrors {
    <#
    Cleanup errors must not be swallowed; explicit steps use this to escalate leftover registry entries, processes or directories into a failure.
    @author kongweiguang
    #>
    if ($script:CleanupErrors.Count -gt 0) {
        throw ('清理未完成：' + ($script:CleanupErrors -join '; '))
    }
}

function New-Directory {
    <#
    Only create missing directories; keep contents when they already exist, letting the caller decide whether reusing the evidence directory is allowed.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-Path -LiteralPath $Path)) {
        [void](New-Item -ItemType Directory -Path $Path -Force)
    }
}

function New-EmptyDirectory {
    <#
    Download, staging and the harness working directory must come from this run; non-empty directories refuse reuse, avoiding old files mixing in.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path)

    $full = [IO.Path]::GetFullPath($Path)
    if (Test-Path -LiteralPath $full) {
        $items = @(Get-ChildItem -LiteralPath $full -Force)
        Assert-True ($items.Count -eq 0) "目录必须为空，拒绝复用：$full"
    } else {
        [void](New-Item -ItemType Directory -Path $full -Force)
    }
    return $full
}

function Test-PathUnder {
    <#
    Use normalized absolute paths to judge nesting, ensuring installers do not come from the trusted checkout or harness working directory.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Root
    )

    $separators = [char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
    $candidate = [IO.Path]::GetFullPath($Path).TrimEnd($separators)
    $container = [IO.Path]::GetFullPath($Root).TrimEnd($separators)
    return $candidate.StartsWith(
        $container + [IO.Path]::DirectorySeparatorChar,
        [StringComparison]::OrdinalIgnoreCase
    )
}

function Test-PathEqual {
    <#
    Windows paths compare case-insensitively; normalize before comparing, avoiding false failures from relative/absolute or trailing separators.
    @author kongweiguang
    #>
    param([string]$Path, [string]$Expected)

    if ([string]::IsNullOrWhiteSpace($Path) -or [string]::IsNullOrWhiteSpace($Expected)) {
        return $false
    }
    try {
        $separators = [char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
        $left = [IO.Path]::GetFullPath($Path).TrimEnd($separators)
        $right = [IO.Path]::GetFullPath($Expected).TrimEnd($separators)
        return [string]::Equals($left, $right, [StringComparison]::OrdinalIgnoreCase)
    } catch {
        return $false
    }
}

function Get-Sha256Hex {
    <#
    Judge main binary and installer identity only by file bytes, not by file name or displayed version.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path)

    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-StaleMainBinaryFiles {
    <#
    Enumerate main binary staging files uniformly, avoiding different wildcards across the three passive scenarios and the first-start cleanup check.
    Return an empty array when the directory does not exist; if it exists but enumeration fails, expose the error directly rather than faking cleanup success.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$InstallDir)

    $staleDirectory = Join-Path $InstallDir '.stale'
    if (-not (Test-Path -LiteralPath $staleDirectory -PathType Container)) { return @() }
    return @(Get-ChildItem -LiteralPath $staleDirectory -Filter ($script:ExeName + '.*.old') -File -ErrorAction Stop | Sort-Object FullName)
}

function Limit-Text {
    <#
    Keep only a bounded prefix of installer logs, avoiding unbounded output overflowing the failure evidence artifact.
    @author kongweiguang
    #>
    param([string]$Text, [int]$MaxLength = 65536)

    if ([string]::IsNullOrEmpty($Text)) { return '' }
    if ($Text.Length -le $MaxLength) { return $Text }
    return $Text.Substring(0, $MaxLength) + "`n...[truncated]"
}

function Get-CompletedText {
    <#
    Read the async pipe after process exit; used only for exited or terminated processes, avoiding synchronous-read deadlocks.
    @author kongweiguang
    #>
    param($Task)

    if ($null -eq $Task) { return '' }
    try { return [string]$Task.GetAwaiter().GetResult() } catch { return '' }
}

function Get-PropertyString {
    <#
    Under StrictMode accessing a missing property throws; returning null uniformly lets the caller classify by business meaning.
    @author kongweiguang
    #>
    param($Object, [string]$Name)

    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) { return $null }
    return [string]$property.Value
}

function ConvertFrom-QuotedValue {
    <#
    NSIS writes InstallLocation as a quoted string; strip only the outermost quotes, keeping characters inside the path.
    @author kongweiguang
    #>
    param([string]$Value)

    if ($null -eq $Value) { return $null }
    $trimmed = $Value.Trim()
    if ($trimmed.Length -ge 2 -and $trimmed.StartsWith('"') -and $trimmed.EndsWith('"')) {
        return $trimmed.Substring(1, $trimmed.Length - 2)
    }
    return $trimmed
}

function Get-ExecutablePathFromCommand {
    <#
    Registry commands may carry quotes, arguments or icon indices; take only the real executable path for ownership checks.
    @author kongweiguang
    #>
    param([string]$Command)

    if ([string]::IsNullOrWhiteSpace($Command)) { return $null }
    $trimmed = $Command.Trim()
    if ($trimmed.StartsWith('"')) {
        $end = $trimmed.IndexOf([char]34, 1)
        if ($end -lt 2) { return $null }
        return $trimmed.Substring(1, $end - 1)
    }
    return ($trimmed -split '\s+', 2)[0]
}

function Get-DefaultRegistryValue {
    <#
    Read the real registry default value; return null when absent, never using an empty string to fake a written value.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-Path -LiteralPath $Path)) { return $null }
    $key = Get-Item -LiteralPath $Path
    $value = $key.GetValue('')
    if ($null -eq $value) { return $null }
    return [string]$value
}

function Get-RegistryValueNames {
    <#
    An empty string value may still be an existing value entry; judge by the value-name list whether URL Protocol is really registered.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-Path -LiteralPath $Path)) { return @() }
    $key = Get-Item -LiteralPath $Path
    return @($key.GetValueNames())
}

function Get-InstalledKerminal {
    <#
    Enumerate uninstall entries from real HKCU/HKLM only by DisplayName=Kerminal; do not assume legacy and new versions share the same key name.
    @author kongweiguang
    #>
    param([ValidateSet('HKCU', 'HKLM')][string]$Hive = 'HKCU')

    $root = if ($Hive -eq 'HKCU') { $script:UninstallRoot } else { $script:MachineUninstallRoot }
    if (-not (Test-Path -LiteralPath $root)) { return @() }

    $results = [Collections.Generic.List[object]]::new()
    foreach ($key in @(Get-ChildItem -LiteralPath $root -ErrorAction SilentlyContinue)) {
        $properties = Get-ItemProperty -LiteralPath $key.PSPath -ErrorAction SilentlyContinue
        if ($null -eq $properties) { continue }
        $displayName = Get-PropertyString -Object $properties -Name 'DisplayName'
        if ($displayName -cne 'Kerminal') { continue }

        $installLocation = Get-PropertyString -Object $properties -Name 'InstallLocation'
        $uninstallString = Get-PropertyString -Object $properties -Name 'UninstallString'
        $displayIcon = Get-PropertyString -Object $properties -Name 'DisplayIcon'
        $results.Add([pscustomobject]@{
                Hive              = $Hive
                KeyPath           = [string]$key.PSPath
                DisplayName       = $displayName
                DisplayVersion    = Get-PropertyString -Object $properties -Name 'DisplayVersion'
                InstallLocation   = ConvertFrom-QuotedValue -Value $installLocation
                UninstallString   = Get-ExecutablePathFromCommand -Command $uninstallString
                DisplayIcon       = Get-ExecutablePathFromCommand -Command $displayIcon
                Publisher         = Get-PropertyString -Object $properties -Name 'Publisher'
                RawInstallLocation = $installLocation
                RawUninstallString = $uninstallString
                RawDisplayIcon     = $displayIcon
            })
    }
    return @($results.ToArray())
}

function Get-KerminalProcessesForPath {
    <#
    Find main and plugin child processes only by install directory ownership, avoiding killing Kerminal in other installations or user sessions.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$ExecutablePath)

    $installDirectory = [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($ExecutablePath))
    $found = [Collections.Generic.List[object]]::new()
    foreach ($name in @('kerminal.exe', 'kerminal-plugin.exe')) {
        try {
            $processes = @(Get-CimInstance -ClassName Win32_Process -Filter "Name = '$name'" -ErrorAction Stop)
            foreach ($process in $processes) {
                $path = Get-PropertyString -Object $process -Name 'ExecutablePath'
                if ([string]::IsNullOrWhiteSpace($path)) { continue }
                if (Test-PathEqual -Path ([IO.Path]::GetDirectoryName($path)) -Expected $installDirectory) {
                    $found.Add($process)
                }
            }
        } catch {
            foreach ($process in @(Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($name)) -ErrorAction SilentlyContinue)) {
                try {
                    if (Test-PathEqual -Path ([IO.Path]::GetDirectoryName($process.Path)) -Expected $installDirectory) {
                        $found.Add($process)
                    }
                } catch { }
            }
        }
    }
    return @($found.ToArray())
}

function Stop-KerminalProcessesForPath {
    <#
    Both installer and uninstaller require the app to exit; terminate only processes under this install directory, and wait for handles to be released before touching files.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$ExecutablePath)

    $stopped = 0
    foreach ($process in @(Get-KerminalProcessesForPath -ExecutablePath $ExecutablePath)) {
        $processId = if ($null -ne $process.PSObject.Properties['ProcessId']) { [int]$process.ProcessId } else { [int]$process.Id }
        try {
            # A process may have exited on its own between enumeration and termination; no longer existing is not a reclamation failure.
            if ($null -eq (Get-Process -Id $processId -ErrorAction SilentlyContinue)) { continue }
            Stop-Process -Id $processId -Force -ErrorAction Stop
            Wait-Process -Id $processId -Timeout 10 -ErrorAction SilentlyContinue
            $stopped++
        } catch {
            $script:CleanupErrors.Add("终止进程 $processId 失败：$($_.Exception.Message)")
        }
    }
    return $stopped
}

function Wait-For {
    <#
    Registry writes, first frame and migration commit are asynchronously observable states; poll uniformly and report the last error on timeout.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$Description,
        [Parameter(Mandatory = $true)][int]$TimeoutSeconds,
        [Parameter(Mandatory = $true)][scriptblock]$Condition
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $lastError = $null
    while ([DateTime]::UtcNow -lt $deadline) {
        try {
            if (& $Condition) { return }
        } catch {
            $lastError = $_.Exception.Message
        }
        Start-Sleep -Milliseconds 250
    }
    $suffix = if ($lastError) { " 最后错误：$lastError" } else { '' }
    throw "等待超时（${TimeoutSeconds}s）：$Description$suffix"
}

function Assert-InstallerFileVersion {
    <#
    NSIS version resources are part of installer identity; besides the digest, check ProductVersion/FileVersion.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Version,
        [Parameter(Mandatory = $true)][string]$Label
    )

    $info = (Get-Item -LiteralPath $Path).VersionInfo
    $pattern = '^' + [regex]::Escape($Version) + '(\.[0-9]+)*$'
    $matches = @(@([string]$info.ProductVersion, [string]$info.FileVersion) | Where-Object { $_ -match $pattern })
    Assert-True ($matches.Count -ge 1) "$Label 版本不是 $Version：ProductVersion=$($info.ProductVersion) FileVersion=$($info.FileVersion)"
}

function Invoke-Installer {
    <#
    By default only /S (NSIS silent) and the current-user default install mode are used; no /D, to actually take the default path and real HKCU registry.
    Passive regression may explicitly pass /P. AllowNonZeroExit returns a structured result with exit code, timeout state and duration,
    but timeout still throws; only this switch call produces a return value, keeping the default call's no-output contract unchanged.
    The installer runs from the separate staging directory, with working directory also fixed there, never launching from the download directory.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Label,
        [int]$TimeoutSeconds = 300,
        [string]$WorkingDirectory,
        [string[]]$Arguments = @('/S'),
        [switch]$AllowNonZeroExit
    )

    $safeLabel = $Label -replace '[^A-Za-z0-9._-]', '-'
    $stdoutPath = Join-Path $script:InstallEvidence "installer-$safeLabel.stdout.log"
    $stderrPath = Join-Path $script:InstallEvidence "installer-$safeLabel.stderr.log"
    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $Path
    $startInfo.Arguments = $Arguments -join ' '
    # The installer always launches from the staging directory; the uninstaller runs in TEMP instead, avoiding its own working directory locking the install directory to be deleted.
    $startInfo.WorkingDirectory = if (-not [string]::IsNullOrWhiteSpace($WorkingDirectory)) {
        $WorkingDirectory
    } else {
        Split-Path -Parent $Path
    }
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
    $startInfo.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $stdoutTask = $null
    $stderrTask = $null
    $timer = [Diagnostics.Stopwatch]::StartNew()
    try {
        if (-not $process.Start()) { throw "无法启动安装器：$Path" }
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
            try { $process.Kill($true) } catch { }
            [void]$process.WaitForExit(10000)
            throw "$Label 安装器超时（${TimeoutSeconds}s）：$Path"
        }
        $stdout = Limit-Text (Get-CompletedText $stdoutTask)
        $stderr = Limit-Text (Get-CompletedText $stderrTask)
        [IO.File]::WriteAllText($stdoutPath, $stdout, [Text.UTF8Encoding]::new($false))
        [IO.File]::WriteAllText($stderrPath, $stderr, [Text.UTF8Encoding]::new($false))
        $timer.Stop()
        $result = [pscustomobject][ordered]@{
            exitCode        = $process.ExitCode
            timedOut        = $false
            durationSeconds = [math]::Round($timer.Elapsed.TotalSeconds, 3)
            arguments       = @($Arguments)
            stdout          = $stdout
            stderr          = $stderr
            stdoutPath      = $stdoutPath
            stderrPath      = $stderrPath
        }
        if ($process.ExitCode -ne 0 -and -not $AllowNonZeroExit) {
            throw "$Label 安装器退出码 $($process.ExitCode)。stderr: $stderr"
        }
        if ($AllowNonZeroExit) { return $result }
    } finally {
        $timer.Stop()
        $process.Dispose()
    }
}

function Assert-ProtocolRegistration {
    <#
    The protocol must point at this install directory's kerminal.exe and keep URL Protocol and the %1 argument;
    compare only real HKCU values, avoiding treating mere key existence as registered.
    The upstream NSIS template writes the description as the literal `URL:${BUNDLEID} protocol`, which is a copy defect rather than a wrong target;
    here only require a non-empty description and hand the actual value to the report, while the functional target is still strictly checked.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$InstallDir)

    $expectedExe = [IO.Path]::GetFullPath((Join-Path $InstallDir $script:ExeName))
    Assert-True (Test-Path -LiteralPath $script:ProtocolKey) "协议键不存在：$script:ProtocolKey"
    $names = @(Get-RegistryValueNames -Path $script:ProtocolKey)
    Assert-True ($names -contains 'URL Protocol') '协议键缺少 URL Protocol 值'
    $description = Get-DefaultRegistryValue -Path $script:ProtocolKey
    Assert-True (-not [string]::IsNullOrWhiteSpace($description)) '协议描述为空'

    $icon = Get-DefaultRegistryValue -Path (Join-Path $script:ProtocolKey 'DefaultIcon')
    Assert-True (-not [string]::IsNullOrWhiteSpace($icon)) 'DefaultIcon 为空'
    $iconExe = Get-ExecutablePathFromCommand -Command $icon
    Assert-True (Test-PathEqual -Path $iconExe -Expected $expectedExe) "DefaultIcon 未指向安装目录：$icon"

    $command = Get-DefaultRegistryValue -Path (Join-Path $script:ProtocolKey 'shell\open\command')
    Assert-True (-not [string]::IsNullOrWhiteSpace($command)) '协议命令为空'
    $commandExe = Get-ExecutablePathFromCommand -Command $command
    Assert-True (Test-PathEqual -Path $commandExe -Expected $expectedExe) "协议命令未指向安装目录：$command"
    Assert-True ($command.TrimStart().StartsWith('"')) "协议命令未引用可执行文件路径：$command"
    Assert-True ($command.TrimEnd().EndsWith('"%1"')) "协议命令缺少 %1 参数：$command"

    return [ordered]@{
        description = $description
        icon        = $icon
        command     = $command
    }
}

function Assert-Installation {
    <#
    Uniformly check real HKCU version/path/uninstaller, main binary version and protocol; the new version additionally checks bundled license resources and manufacturer path key.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$ExpectedVersion,
        [Parameter(Mandatory = $true)][string]$ExpectedPath,
        [switch]$RequireProtocol,
        [switch]$RequireShippedResources,
        [switch]$VerifyManufacturerKey
    )

    $entries = @(Get-InstalledKerminal -Hive HKCU)
    Assert-True ($entries.Count -eq 1) "期望恰好一个 HKCU Kerminal 卸载项，实际 $($entries.Count) 个：$(($entries | ForEach-Object { $_.KeyPath }) -join ', ')"
    $entry = $entries[0]
    Assert-True ([string]$entry.DisplayVersion -eq $ExpectedVersion) "DisplayVersion 不是 $ExpectedVersion：$($entry.DisplayVersion)"
    Assert-True (-not [string]::IsNullOrWhiteSpace($entry.InstallLocation)) 'InstallLocation 为空'
    Assert-True (Test-PathEqual -Path $entry.InstallLocation -Expected $ExpectedPath) "InstallLocation 不是 $ExpectedPath：$($entry.InstallLocation)"

    $installDir = [IO.Path]::GetFullPath($ExpectedPath)
    $exe = Join-Path $installDir $script:ExeName
    Assert-True (Test-Path -LiteralPath $exe -PathType Leaf) "主程序不存在：$exe"
    # The Rust main binary only embeds icon resources and has no VERSIONINFO; an empty version is the current product's normal state;
    # lock the version number only when a version resource exists, as version identity is mainly proven by the digest-verified installer and HKCU DisplayVersion.
    $info = (Get-Item -LiteralPath $exe).VersionInfo
    $productVersion = [string]$info.ProductVersion
    $fileVersion = [string]$info.FileVersion
    if (-not [string]::IsNullOrWhiteSpace($productVersion) -or -not [string]::IsNullOrWhiteSpace($fileVersion)) {
        $versionPattern = '^' + [regex]::Escape($ExpectedVersion) + '(\.[0-9]+)*$'
        Assert-True ($productVersion -match $versionPattern -or $fileVersion -match $versionPattern) "主程序版本不是 $ExpectedVersion：ProductVersion=$productVersion FileVersion=$fileVersion"
    }

    $uninstaller = Join-Path $installDir 'uninstall.exe'
    Assert-True (Test-Path -LiteralPath $uninstaller -PathType Leaf) "卸载器不存在：$uninstaller"
    Assert-True (Test-PathEqual -Path $entry.UninstallString -Expected $uninstaller) "UninstallString 不是 $uninstaller：$($entry.RawUninstallString)"
    Assert-True (Test-PathEqual -Path $entry.DisplayIcon -Expected $exe) "DisplayIcon 未指向主程序：$($entry.RawDisplayIcon)"

    if ($RequireShippedResources) {
        foreach ($relative in @(
                'licenses\LICENSE',
                'licenses\THIRD_PARTY_NOTICES.md',
                'licenses\THIRD_PARTY_DEPENDENCIES.html',
                'licenses\GPUI_KIT_LUCIDE_LICENSE.txt'
            )) {
            Assert-True (Test-Path -LiteralPath (Join-Path $installDir $relative) -PathType Leaf) "安装缺少资源：$relative"
        }
    }

    if ($RequireProtocol) {
        $protocol = Assert-ProtocolRegistration -InstallDir $installDir
        # Keep the actual protocol text and command in the report; the description is affected by the upstream template literal, so a summary verified cannot cover it.
        Add-Member -InputObject $entry -NotePropertyName ProtocolDescription -NotePropertyValue $protocol.description -Force
        Add-Member -InputObject $entry -NotePropertyName ProtocolCommand -NotePropertyValue $protocol.command -Force
    }

    if ($VerifyManufacturerKey) {
        $manufacturer = Get-DefaultRegistryValue -Path $script:ManufacturerKey
        Assert-True (Test-PathEqual -Path $manufacturer -Expected $installDir) "厂商安装目录键不是 $installDir：$manufacturer"
    }

    $machineEntries = @(Get-InstalledKerminal -Hive HKLM)
    # Strict mode cannot enumerate members on an empty array; a normal currentUser install has no HKLM uninstall entries.
    Assert-True ($machineEntries.Count -eq 0) "currentUser 安装不应写 HKLM 卸载项：$(($machineEntries | ForEach-Object { $_.KeyPath }) -join ', ')"

    return $entry
}

function Assert-CleanRunner {
    <#
    After fresh install and uninstall, real HKCU/HKLM, default directory, protocol, fixed shortcuts and production data root must stay clean;
    refuse to continue when the production data root exists, ensuring acceptance runs only on a clean runner with a comparable isolation baseline.
    @author kongweiguang
    #>
    param([switch]$RequireFormalRootAbsent)

    foreach ($hive in @('HKCU', 'HKLM')) {
        $entries = @(Get-InstalledKerminal -Hive $hive)
        # An empty list is exactly the preflight success condition; build property diagnostics only on failure, avoiding strict mode rejecting an empty list.
        if ($entries.Count -gt 0) {
            throw "${hive} 仍有 Kerminal 卸载项：$($entries.KeyPath -join ', ')"
        }
    }
    Assert-True (-not (Test-Path -LiteralPath $script:DefaultInstallDir)) "默认安装目录仍存在：$script:DefaultInstallDir"
    Assert-True (-not (Test-Path -LiteralPath $script:ProtocolKey)) "协议键仍存在：$script:ProtocolKey"
    Assert-True (-not (Test-Path -LiteralPath $script:ManufacturerKey)) "厂商键仍存在：$script:ManufacturerKey"
    # A clean runner should not preset these three fixed shortcuts; after install/uninstall they must also return to absent.
    foreach ($shortcut in @(Get-KerminalShortcutPaths)) {
        Assert-True (-not (Test-Path -LiteralPath $shortcut)) "快捷方式仍存在：$shortcut"
    }
    Assert-True (@(Get-KerminalProcessesForPath -ExecutablePath (Join-Path $script:DefaultInstallDir $script:ExeName)).Count -eq 0) '仍有 Kerminal 进程未回收'

    if ($RequireFormalRootAbsent) {
        $formalRoot = Join-Path $script:RealUserProfile '.kerminal'
        Assert-True (-not (Test-Path -LiteralPath $formalRoot)) "正式数据根存在，拒绝在真实数据上继续：$formalRoot"
    }
}

function Remove-DirectoryWithRetry {
    <#
    Windows process handles may linger briefly after exit; limited retries avoid treating normal reclamation delay as residue.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path, [int]$Attempts = 8)

    if (-not (Test-Path -LiteralPath $Path)) { return }
    for ($attempt = 0; $attempt -lt $Attempts; $attempt++) {
        try {
            Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction Stop
            return
        } catch {
            Start-Sleep -Milliseconds 500
        }
    }
    Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction Stop
}

function Get-DirectorySnapshot {
    <#
    Record relative paths, types and file digests inside the data root; compare item by item before and after install, proving the installer neither reads nor rewrites user data.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-Path -LiteralPath $Path)) { return @() }
    $root = [IO.Path]::GetFullPath($Path)
    return @(Get-ChildItem -LiteralPath $root -Recurse -Force | Sort-Object FullName | ForEach-Object {
            $relative = [IO.Path]::GetRelativePath($root, $_.FullName)
            if ($_.PSIsContainer) {
                [pscustomobject]@{ relativePath = $relative; kind = 'directory'; sha256 = $null }
            } else {
                [pscustomobject]@{ relativePath = $relative; kind = 'file'; sha256 = Get-Sha256Hex -Path $_.FullName }
            }
        })
}

function Format-DirectorySnapshot {
    <#
    Serialize snapshots with stable text, avoiding false passes from comparing object references or property enumeration order.
    @author kongweiguang
    #>
    param([object[]]$Snapshot)

    $lines = @(foreach ($entry in @($Snapshot)) {
            if ([string]$entry.kind -eq 'directory') {
                "D|$($entry.relativePath)"
            } else {
                "F|$($entry.relativePath)|$($entry.sha256)"
            }
        })
    return (@($lines | Sort-Object) -join "`n")
}

function Assert-DirectorySnapshotUnchanged {
    <#
    The installer must not abort due to user data state nor rewrite the data root during installation; only identical full snapshots before and after pass.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][object[]]$Before,
        [Parameter(Mandatory = $true)][string]$Label
    )

    $after = @(Get-DirectorySnapshot -Path $Path)
    $expected = Format-DirectorySnapshot -Snapshot $Before
    $actual = Format-DirectorySnapshot -Snapshot $after
    Assert-True ($actual -ceq $expected) "$Label 改动了用户数据目录：$Path"
}

function Seed-FormalRootData {
    <#
    Place legacy or blocked fixtures in the production data root only on a clean runner, verifying the installer neither aborts nor rewrites because of user data state.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][ValidateSet('legacy', 'blocked')][string]$Kind,
        [Parameter(Mandatory = $true)][string]$FixtureSettings
    )

    $root = Join-Path $script:RealUserProfile '.kerminal'
    Assert-True (-not (Test-Path -LiteralPath $root)) "正式数据根已存在，拒绝覆盖种子夹具：$root"
    New-Directory -Path $root
    if ($Kind -eq 'legacy') {
        Copy-Item -LiteralPath $FixtureSettings -Destination (Join-Path $root 'settings.toml') -Force
    } else {
        # The future format marker must really trigger RecoveryRequired/blocked; the foreign sentinel also proves neither dry-run nor the installer rewrites it.
        $marker = Join-Path $root '.kerminal-format.toml'
        [IO.File]::WriteAllText($marker, "data_format = 5`nmigration_contract = 6`n", [Text.UTF8Encoding]::new($false))
        $sentinel = Join-Path $root 'sentinel.txt'
        [IO.File]::WriteAllText($sentinel, "blocked-user-data-sentinel`n", [Text.UTF8Encoding]::new($false))
    }
    $script:FormalRootFixtureOwned = $true
    return $root
}

function Remove-FormalRootDataFixture {
    <#
    Only clean the production data root fixture created by this acceptance; cleanup failures go into the unified error list, avoiding leftover production data.
    @author kongweiguang
    #>
    if (-not $script:FormalRootFixtureOwned) { return }
    $root = Join-Path $script:RealUserProfile '.kerminal'
    try {
        Remove-DirectoryWithRetry -Path $root
        $script:FormalRootFixtureOwned = $false
    } catch {
        $script:CleanupErrors.Add("删除正式数据根夹具失败：$($_.Exception.Message)")
    }
}

function Get-KerminalShortcutPaths {
    <#
    The installer always writes three fixed shortcuts (desktop and Start menu); preflight, cleanup and readback share one table, avoiding path drift.
    @author kongweiguang
    #>
    $programs = [Environment]::GetFolderPath('Programs')
    return @(
        (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Kerminal.lnk'),
        (Join-Path $programs 'Kerminal.lnk'),
        (Join-Path (Join-Path $programs 'Kerminal') 'Kerminal.lnk')
    )
}

function Get-ShortcutTargetPath {
    <#
    Read only the .lnk's real target for ownership checks; return null when missing, corrupt or unparseable, never deleting by file name.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    $shell = $null
    try {
        $shell = New-Object -ComObject WScript.Shell
        $target = [string]$shell.CreateShortcut($Path).TargetPath
        if ([string]::IsNullOrWhiteSpace($target)) { return $null }
        return $target
    } catch {
        return $null
    } finally {
        if ($null -ne $shell) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell) }
    }
}

function Remove-Installation {
    <#
    Besides the uninstaller, do ownership-based defensive cleanup: delete only when registry values still point at this install directory;
    also reclaim processes, shortcuts and leftover directories, ensuring the next scenario starts from a clean HKCU.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$InstallDir,
        [Parameter(Mandatory = $true)][string]$Label
    )

    if ([string]::IsNullOrWhiteSpace($InstallDir)) { return }
    $installDirFull = [IO.Path]::GetFullPath($InstallDir)
    $exe = Join-Path $installDirFull $script:ExeName
    $uninstaller = Join-Path $installDirFull 'uninstall.exe'

    [void](Stop-KerminalProcessesForPath -ExecutablePath $exe)
    if (Test-Path -LiteralPath $uninstaller -PathType Leaf) {
        try {
            Invoke-Installer -Path $uninstaller -Label $Label -TimeoutSeconds 180 -WorkingDirectory $env:TEMP
        } catch {
            $script:CleanupErrors.Add("$Label 卸载器：$($_.Exception.Message)")
        }
    }

    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not (Test-Path -LiteralPath $exe) -and @(Get-InstalledKerminal -Hive HKCU).Count -eq 0) { break }
        Start-Sleep -Milliseconds 500
    }

    foreach ($entry in @(Get-InstalledKerminal -Hive HKCU)) {
        if (Test-PathEqual -Path $entry.InstallLocation -Expected $installDirFull) {
            try {
                Remove-Item -LiteralPath $entry.KeyPath -Recurse -Force -ErrorAction Stop
            } catch {
                $script:CleanupErrors.Add("$Label 删除卸载项失败：$($_.Exception.Message)")
            }
        }
    }

    $manufacturer = Get-DefaultRegistryValue -Path $script:ManufacturerKey
    if (Test-PathEqual -Path $manufacturer -Expected $installDirFull) {
        try {
            Remove-Item -LiteralPath $script:ManufacturerKey -Recurse -Force -ErrorAction Stop
        } catch {
            $script:CleanupErrors.Add("$Label 删除厂商键失败：$($_.Exception.Message)")
        }
    }

    $command = Get-DefaultRegistryValue -Path (Join-Path $script:ProtocolKey 'shell\open\command')
    if (Test-PathEqual -Path (Get-ExecutablePathFromCommand -Command $command) -Expected $exe) {
        try {
            Remove-Item -LiteralPath $script:ProtocolKey -Recurse -Force -ErrorAction Stop
        } catch {
            $script:CleanupErrors.Add("$Label 删除协议键失败：$($_.Exception.Message)")
        }
    }

    foreach ($shortcut in @(Get-KerminalShortcutPaths)) {
        if (-not (Test-Path -LiteralPath $shortcut)) { continue }
        $target = Get-ShortcutTargetPath -Path $shortcut
        # Delete only shortcuts pointing at this install directory; the clean runner preflight already ensured same-named items are not pre-existing user environment.
        if ([string]::IsNullOrWhiteSpace($target) -or -not (Test-PathUnder -Path $target -Root $installDirFull)) {
            $script:CleanupErrors.Add("$Label 快捷方式目标不属于安装目录，未删除：$shortcut -> $target")
            continue
        }
        try {
            Remove-Item -LiteralPath $shortcut -Force -ErrorAction Stop
        } catch {
            $script:CleanupErrors.Add("$Label 删除快捷方式失败：$($_.Exception.Message)")
            continue
        }
        # Read back after deletion; if the file still exists deletion did not take effect, and target ownership cannot mask the residue.
        if (Test-Path -LiteralPath $shortcut) {
            $remainingTarget = Get-ShortcutTargetPath -Path $shortcut
            $script:CleanupErrors.Add("$Label 快捷方式删除后仍存在：$shortcut -> $remainingTarget")
        }
    }

    if (Test-Path -LiteralPath $installDirFull) {
        try {
            Remove-DirectoryWithRetry -Path $installDirFull
        } catch {
            $script:CleanupErrors.Add("$Label 删除安装目录失败：$($_.Exception.Message)")
        }
    }

    [void](Stop-KerminalProcessesForPath -ExecutablePath $exe)

    if (Test-Path -LiteralPath $exe) { $script:CleanupErrors.Add("$Label 后主程序仍存在：$exe") }
    if (Test-Path -LiteralPath $installDirFull) { $script:CleanupErrors.Add("$Label 后安装目录仍存在：$installDirFull") }
    $remaining = @(Get-InstalledKerminal -Hive HKCU | Where-Object { Test-PathEqual -Path $_.InstallLocation -Expected $installDirFull })
    if ($remaining.Count -ne 0) { $script:CleanupErrors.Add("$Label 后仍有指向安装目录的卸载项") }
    $remainingProtocol = Get-ExecutablePathFromCommand -Command (Get-DefaultRegistryValue -Path (Join-Path $script:ProtocolKey 'shell\open\command'))
    if (Test-PathEqual -Path $remainingProtocol -Expected $exe) { $script:CleanupErrors.Add("$Label 后协议仍指向安装目录") }
}

function Find-MigrationBackupSettings {
    <#
    The migration backup directory name is a UUID; look it up only by the controlled relative path before/managed/settings.toml, without guessing other structures.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$DataRoot)

    $migrationRoot = Join-Path $DataRoot $script:MigrationDirName
    if (-not (Test-Path -LiteralPath $migrationRoot)) { return $null }
    foreach ($directory in @(Get-ChildItem -LiteralPath $migrationRoot -Directory -ErrorAction SilentlyContinue)) {
        $candidate = Join-Path $directory.FullName 'before\managed\settings.toml'
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
    }
    return $null
}

function Test-FormatMarker {
    <#
    The migration marker is the transaction's last commit item and must match the current data format and migration contract; an old contract cannot count as upgrade success.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$DataRoot)

    $path = Join-Path $DataRoot $script:MarkerName
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { return $false }
    $text = Get-Content -Raw -LiteralPath $path
    return (
        $text -match '(?m)^\s*data_format\s*=\s*4\s*$' -and
        $text -match '(?m)^\s*migration_contract\s*=\s*5\s*$'
    )
}

function Test-MigrationBackup {
    <#
    Also check active.json is committed, the settings.toml before digest and the real backup bytes; all three agreeing proves recoverability.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$DataRoot,
        [Parameter(Mandatory = $true)][string]$OriginalHash
    )

    $migrationRoot = Join-Path $DataRoot $script:MigrationDirName
    $activePath = Join-Path $migrationRoot 'active.json'
    if (-not (Test-Path -LiteralPath $activePath -PathType Leaf)) { return $false }
    try {
        $active = Get-Content -Raw -LiteralPath $activePath | ConvertFrom-Json -Depth 20
    } catch {
        return $false
    }
    if ([string]$active.state -ne 'committed') { return $false }
    $files = @($active.files | Where-Object { [string]$_.relative_path -eq 'settings.toml' })
    if ($files.Count -ne 1) { return $false }
    if ([string]$files[0].before_sha256 -ine $OriginalHash) { return $false }
    $backup = Find-MigrationBackupSettings -DataRoot $DataRoot
    if ($null -eq $backup) { return $false }
    return ((Get-Sha256Hex -Path $backup) -eq $OriginalHash)
}

function Test-SettingsReadback {
    <#
    Settings after migration still keep user-distinguishable non-default values, showing the synthetic legacy config was read rather than reset to defaults.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$DataRoot)

    $path = Join-Path $DataRoot 'settings.toml'
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { return $false }
    $text = Get-Content -Raw -LiteralPath $path
    foreach ($pattern in @(
            '(?m)^\s*schema_version\s*=\s*1\s*$',
            '(?m)^\s*themeMode\s*=\s*"dark"\s*(#.*)?$',
            '(?m)^\s*interfaceDensity\s*=\s*"compact"\s*(#.*)?$',
            '(?m)^\s*fontSize\s*=\s*16\s*(#.*)?$',
            '(?m)^\s*fontFamily\s*=\s*"Cascadia Code"\s*(#.*)?$'
        )) {
        if ($text -notmatch $pattern) { return $false }
    }
    return $true
}

function Test-FirstFrame {
    <#
    Check the first frame and startup identity from an independent startup marker inside the isolated root; plugin config presence or process liveness cannot substitute for the first frame.
    @author kongweiguang
    #>
    param([Parameter(Mandatory = $true)][string]$DataRoot)

    $path = Join-Path $DataRoot $script:BootMarkerName
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { return $false }
    $text = Get-Content -Raw -LiteralPath $path
    return (
        $text -cmatch '(?m)^\s*phase\s*=\s*"first_frame"\s*$' -and
        $text -cmatch '(?m)^\s*id\s*=\s*"[^"\s]+"\s*$'
    )
}

function Copy-EvidenceFile {
    <#
    Copy only small files that exist as evidence; failure paths also do not mask the original error for a missing file.
    @author kongweiguang
    #>
    param([string]$Source, [string]$Destination)

    if (Test-Path -LiteralPath $Source -PathType Leaf) {
        Copy-Item -LiteralPath $Source -Destination $Destination -Force
    }
}

function Copy-AppEvidence {
    <#
    Save marker, migration journal, backup, settings, logs and first-frame state before deleting the isolated root; cover both success and failure paths.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$DataRoot,
        [Parameter(Mandatory = $true)][string]$Destination,
        [Parameter(Mandatory = $true)][string]$FixtureSettings,
        [string]$Stdout = '',
        [string]$Stderr = '',
        [string]$ErrorText = ''
    )

    New-Directory -Path $Destination
    Copy-EvidenceFile -Source (Join-Path $DataRoot $script:MarkerName) -Destination (Join-Path $Destination 'marker.toml')
    Copy-EvidenceFile -Source (Join-Path $DataRoot 'settings.toml') -Destination (Join-Path $Destination 'settings-after.toml')
    Copy-EvidenceFile -Source (Join-Path $DataRoot (Join-Path $script:MigrationDirName 'active.json')) -Destination (Join-Path $Destination 'migration-active.json')
    Copy-EvidenceFile -Source (Join-Path $DataRoot $script:BootMarkerName) -Destination (Join-Path $Destination 'plugins-boot.toml')
    Copy-EvidenceFile -Source $FixtureSettings -Destination (Join-Path $Destination 'settings-before.toml')

    $backup = Find-MigrationBackupSettings -DataRoot $DataRoot
    if ($null -ne $backup) {
        Copy-Item -LiteralPath $backup -Destination (Join-Path $Destination 'settings-before-backup.toml') -Force
    }

    $migrationRoot = Join-Path $DataRoot $script:MigrationDirName
    $migrationTree = @()
    if (Test-Path -LiteralPath $migrationRoot) {
        $migrationTree = @(Get-ChildItem -LiteralPath $migrationRoot -Recurse -Force -ErrorAction SilentlyContinue | ForEach-Object {
                [pscustomobject]@{
                    relativePath = [IO.Path]::GetRelativePath($DataRoot, $_.FullName)
                    length       = if ($_.PSIsContainer) { $null } else { $_.Length }
                }
            })
    }
    Write-JsonFile -Path (Join-Path $Destination 'migration-tree.json') -Value $migrationTree
    [IO.File]::WriteAllText((Join-Path $Destination 'stdout.log'), $Stdout, [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText((Join-Path $Destination 'stderr.log'), $Stderr, [Text.UTF8Encoding]::new($false))
    if (-not [string]::IsNullOrWhiteSpace($ErrorText)) {
        [IO.File]::WriteAllText((Join-Path $Destination 'error.txt'), $ErrorText, [Text.UTF8Encoding]::new($false))
    }

    $logRoot = Join-Path $DataRoot 'logs'
    if (Test-Path -LiteralPath $logRoot) {
        $logText = @(Get-ChildItem -LiteralPath $logRoot -Filter '*.log' -File -ErrorAction SilentlyContinue | ForEach-Object {
                "===== $($_.Name) ====="
                Get-Content -LiteralPath $_.FullName -Tail 200 -ErrorAction SilentlyContinue
            }) -join "`n"
        [IO.File]::WriteAllText((Join-Path $Destination 'kerminal-log-tail.txt'), $logText, [Text.UTF8Encoding]::new($false))
    }
}

function Start-AcceptanceApp {
    <#
    Only start the new version: use a short isolated root under LOCALAPPDATA with synthetic 0.3 settings to verify the marker, real backup,
    settings readback and first frame; after closing or force reclaiming, confirm no same-directory child processes and delete the isolated root.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$InstallDir,
        [Parameter(Mandatory = $true)][string]$Executable,
        [Parameter(Mandatory = $true)][string]$FixtureSettings,
        [Parameter(Mandatory = $true)][string]$FixtureHash
    )

    $caseRoot = Join-Path $script:RealLocalAppData ('kla-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
    Assert-True ($caseRoot.Length -le 100) "隔离数据根过长，可能触发路径限制：$caseRoot"
    $dataRoot = Join-Path $caseRoot 'data'
    $localRoot = Join-Path $caseRoot 'local'
    $roamingRoot = Join-Path $caseRoot 'roaming'
    $tempRoot = Join-Path $caseRoot 'temp'
    foreach ($directory in @($dataRoot, $localRoot, $roamingRoot, $tempRoot)) {
        New-Directory -Path $directory
    }
    $script:CaseRoot = $caseRoot
    Copy-Item -LiteralPath $FixtureSettings -Destination (Join-Path $dataRoot 'settings.toml') -Force

    $formalRoot = Join-Path $script:RealUserProfile '.kerminal'
    $betaRoot = Join-Path $script:RealUserProfile '.kerminal-gpui'
    $formalExisted = Test-Path -LiteralPath $formalRoot
    $betaExisted = Test-Path -LiteralPath $betaRoot
    $appEvidence = Join-Path $script:InstallEvidence 'app'

    $saved = @{}
    foreach ($name in @('KERMINAL_CONFIG_ROOT', 'LOCALAPPDATA', 'APPDATA', 'TEMP', 'TMP')) {
        $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }
    $process = $null
    $stdoutTask = $null
    $stderrTask = $null
    $forced = $false
    $markerValid = $false
    $backupValid = $false
    $settingsValid = $false
    $firstFrame = $false
    try {
        try {
            [Environment]::SetEnvironmentVariable('KERMINAL_CONFIG_ROOT', $dataRoot, 'Process')
            [Environment]::SetEnvironmentVariable('LOCALAPPDATA', $localRoot, 'Process')
            [Environment]::SetEnvironmentVariable('APPDATA', $roamingRoot, 'Process')
            [Environment]::SetEnvironmentVariable('TEMP', $tempRoot, 'Process')
            [Environment]::SetEnvironmentVariable('TMP', $tempRoot, 'Process')

            $startInfo = [Diagnostics.ProcessStartInfo]::new()
            $startInfo.FileName = $Executable
            $startInfo.Arguments = ''
            $startInfo.WorkingDirectory = $InstallDir
            $startInfo.UseShellExecute = $false
            $startInfo.CreateNoWindow = $false
            $startInfo.RedirectStandardOutput = $true
            $startInfo.RedirectStandardError = $true
            $startInfo.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
            $startInfo.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)
            $process = [Diagnostics.Process]::new()
            $process.StartInfo = $startInfo
            if (-not $process.Start()) { throw "无法启动新版应用：$Executable" }
            $script:AppProcess = $process
            $stdoutTask = $process.StandardOutput.ReadToEndAsync()
            $stderrTask = $process.StandardError.ReadToEndAsync()
        } finally {
            foreach ($name in $saved.Keys) {
                $value = $saved[$name]
                if ($null -eq $value) {
                    # Restoring a missing variable requires deletion; assigning $null on Windows leaves an empty string passed on to child processes.
                    Remove-Item "Env:$name" -ErrorAction SilentlyContinue
                } else {
                    [Environment]::SetEnvironmentVariable($name, $value, 'Process')
                }
            }
        }

        $deadline = [DateTime]::UtcNow.AddSeconds(180)
        $lastError = $null
        while ([DateTime]::UtcNow -lt $deadline) {
            if ($process.HasExited) {
                $stderr = Get-CompletedText $stderrTask
                throw "Kerminal 在验收完成前退出（exit=$($process.ExitCode)）。stderr: $stderr"
            }
            try {
                $markerValid = Test-FormatMarker -DataRoot $dataRoot
                $backupValid = Test-MigrationBackup -DataRoot $dataRoot -OriginalHash $FixtureHash
                $settingsValid = Test-SettingsReadback -DataRoot $dataRoot
                $firstFrame = Test-FirstFrame -DataRoot $dataRoot
            } catch {
                $lastError = $_.Exception.Message
            }
            if ($markerValid -and $backupValid -and $settingsValid -and $firstFrame) { break }
            Start-Sleep -Milliseconds 250
        }
        if (-not ($markerValid -and $backupValid -and $settingsValid -and $firstFrame)) {
            throw "等待新版启动/迁移超时：marker=$markerValid backup=$backupValid settings=$settingsValid firstFrame=$firstFrame lastError=$lastError"
        }

        # Keep a short grace period after the first frame: an app exiting early on its own means startup validation did not stably complete, and even exit code 0 fails honestly.
        Start-Sleep -Milliseconds 1000
        if ($process.HasExited) {
            throw "Kerminal 首帧后自行提前退出（exit=$($process.ExitCode)），不能判定为正常启动。stderr: $(Get-CompletedText $stderrTask)"
        }

        $exitMode = 'running'
        $closed = $false
        try { $closed = $process.CloseMainWindow() } catch { $closed = $false }
        if ($closed) {
            if ($process.WaitForExit(20000)) { $exitMode = 'close-message' }
        }
        if (-not $process.HasExited) {
            # Force reclaim only when the close message times out or there is no main window; mark forced-timeout explicitly, never posing as normal close.
            $forced = $true
            $exitMode = 'forced-timeout'
            try { $process.Kill($true) } catch { }
            [void]$process.WaitForExit(15000)
        }
        if (-not $process.HasExited) { throw "Kerminal 进程未能回收：PID $($process.Id)" }
        if ($exitMode -eq 'running') {
            if (-not $closed) {
                # Without a usable close channel the app exited on its own, still a self-initiated exit and cannot be recorded as normal close.
                throw "Kerminal 在关闭请求前后自行退出（exit=$($process.ExitCode)），不能判定为正常启动。stderr: $(Get-CompletedText $stderrTask)"
            }
            # The close request was delivered and the process finished exiting after the wait boundary; this also belongs to the close-message path.
            $exitMode = 'close-message'
        }
        $exitCode = $process.ExitCode
        if ($exitMode -eq 'close-message' -and $exitCode -ne 0) {
            throw "Kerminal 响应关闭消息后非零退出（exit=$exitCode）。stderr: $(Get-CompletedText $stderrTask)"
        }
        $stdout = Get-CompletedText $stdoutTask
        $stderr = Get-CompletedText $stderrTask

        foreach ($item in @(Get-KerminalProcessesForPath -ExecutablePath $Executable)) {
            $processId = if ($null -ne $item.PSObject.Properties['ProcessId']) { [int]$item.ProcessId } else { [int]$item.Id }
            Stop-Process -Id $processId -Force -ErrorAction SilentlyContinue
            Wait-Process -Id $processId -Timeout 10 -ErrorAction SilentlyContinue
        }
        Assert-True (@(Get-KerminalProcessesForPath -ExecutablePath $Executable).Count -eq 0) '新版应用或其同目录子进程未被回收'

        Assert-True ((Test-Path -LiteralPath $formalRoot) -eq $formalExisted) "隔离启动改动了正式数据根存在状态：$formalRoot"
        Assert-True ((Test-Path -LiteralPath $betaRoot) -eq $betaExisted) "隔离启动改动了 Beta 数据根存在状态：$betaRoot"

        Copy-AppEvidence -DataRoot $dataRoot -Destination $appEvidence -FixtureSettings $FixtureSettings -Stdout $stdout -Stderr $stderr
        $backupSettings = Find-MigrationBackupSettings -DataRoot $dataRoot
        $result = [ordered]@{
            status                 = 'passed'
            firstFrameObserved     = $firstFrame
            formatMarker           = $markerValid
            migrationBackup        = $backupValid
            settingsReadback       = $settingsValid
            migrationBackupPath    = if ($null -ne $backupSettings) { [IO.Path]::GetRelativePath($dataRoot, $backupSettings) } else { $null }
            originalSettingsSha256 = $FixtureHash
            migratedSettingsSha256 = Get-Sha256Hex -Path (Join-Path $dataRoot 'settings.toml')
            processId              = $process.Id
            exitCode               = $exitCode
            exitMode               = $exitMode
            forcedTermination      = $forced
            stdout                 = 'app/stdout.log'
            stderr                 = 'app/stderr.log'
            dataRoot               = $dataRoot
        }

        Remove-DirectoryWithRetry -Path $caseRoot
        $script:CaseRoot = $null
        return $result
    } catch {
        # Process.Start may fail before creating the process, when HasExited is unavailable; reclaim safely by queryable state.
        if ($null -ne $process) {
            try {
                if (-not $process.HasExited) {
                    try { $process.Kill($true) } catch { }
                    [void]$process.WaitForExit(15000)
                }
            } catch { }
        }
        try {
            Copy-AppEvidence -DataRoot $dataRoot -Destination $appEvidence -FixtureSettings $FixtureSettings `
                -Stdout (Get-CompletedText $stdoutTask) -Stderr (Get-CompletedText $stderrTask) -ErrorText $_.Exception.Message
        } catch { }
        throw
    }
}

function Invoke-Step {
    <#
    Each install/start scenario records its own duration and failure reason; the top level still cleans up uniformly, and the report does not depend on console text.
    @author kongweiguang
    #>
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][scriptblock]$Action
    )

    $timer = [Diagnostics.Stopwatch]::StartNew()
    try {
        $result = & $Action
        $script:Report.steps += [ordered]@{
            name      = $Name
            status    = 'passed'
            elapsedMs = [math]::Round($timer.Elapsed.TotalMilliseconds, 1)
        }
        return $result
    } catch {
        $script:Report.steps += [ordered]@{
            name      = $Name
            status    = 'failed'
            elapsedMs = [math]::Round($timer.Elapsed.TotalMilliseconds, 1)
            error     = $_.Exception.Message
        }
        throw
    }
}

function Save-Report {
    <#
    Write the report and summary last, ensuring even failures leave install path, registry, isolated root and cleanup errors.
    @author kongweiguang
    #>
    $script:Report.endedAt = (Get-Date).ToUniversalTime().ToString('o')
    $script:Report.cleanup = [ordered]@{
        errors        = @($script:CleanupErrors)
        caseRoot      = $script:CaseRoot
        installedDirs = @($script:InstalledDirs | Select-Object -Unique)
    }
    Write-JsonFile -Path (Join-Path $script:InstallEvidence 'report.json') -Value $script:Report

    $lines = [Collections.Generic.List[string]]::new()
    $lines.Add('# Windows install acceptance')
    $lines.Add('')
    $lines.Add("- Result: **$($script:Report.status)**")
    $lines.Add("- New installer: $($script:Report.installers.new.version) SHA-256 ``$($script:Report.installers.new.sha256)``")
    $lines.Add("- Old installer: $($script:Report.installers.old.version) SHA-256 ``$($script:Report.installers.old.sha256)``")
    if ($null -ne $script:Report.scenarios.fresh) {
        $lines.Add("- Fresh install: ``$($script:Report.scenarios.fresh.InstallLocation)`` version $($script:Report.scenarios.fresh.DisplayVersion); protocol and HKCU verified")
        # The description text is decided by the installer template; showing it verbatim distinguishes functional target pass from the upstream copy defect.
        if ($null -ne $script:Report.scenarios.fresh.PSObject.Properties['ProtocolDescription']) {
            $lines.Add("- Protocol description: ``$($script:Report.scenarios.fresh.ProtocolDescription)``")
        }
    }
    if ($null -ne $script:Report.scenarios.old) {
        $lines.Add("- Old install: ``$($script:Report.scenarios.old.path)`` version $($script:Report.scenarios.old.version); running-lock regression uses an isolated config root")
    }
    if ($null -ne $script:Report.scenarios.legacyData) {
        $lines.Add("- Legacy data install: version $($script:Report.scenarios.legacyData.installVersion) installed without touching legacy data")
    }
    if ($null -ne $script:Report.scenarios.upgrade) {
        $lines.Add("- Upgrade: version $($script:Report.scenarios.upgrade.version) kept path ``$($script:Report.scenarios.upgrade.path)``; protocol points to it")
        if ($script:Report.scenarios.upgrade.Contains('dataRootState')) {
            $lines.Add("- Upgrade data root: state=$($script:Report.scenarios.upgrade.dataRootState) unchanged=$($script:Report.scenarios.upgrade.dataRootUnchanged)")
        }
        if ($script:Report.scenarios.upgrade.Contains('dryRunReadiness')) {
            $lines.Add("- Blocked fixture dry-run: exit=$($script:Report.scenarios.upgrade.dryRunExitCode) readiness=$($script:Report.scenarios.upgrade.dryRunReadiness) disposition=$($script:Report.scenarios.upgrade.dryRunDisposition)")
        }
    }
    if ($null -ne $script:Report.appLaunch) {
        $app = $script:Report.appLaunch
        $lines.Add("- New app launch: firstFrame=$($app.firstFrameObserved) marker=$($app.formatMarker) backup=$($app.migrationBackup) settingsReadback=$($app.settingsReadback)")
        if ($app.Contains('staleCleanupVerified')) {
            $lines.Add("- Passive stale cleanup: first startup removed $($app.stagedFilesBeforeLaunch.Count) staged main binary file(s)")
        }
        # Clearly distinguish normal exit via close message from timeout forced reclamation, avoiding recording a forced kill as normal close.
        $lines.Add("- New app shutdown: mode=$($app.exitMode) exit=$($app.exitCode) forced=$($app.forcedTermination)")
        $lines.Add("- Migrated settings SHA-256: ``$($app.migratedSettingsSha256)``; original ``$($app.originalSettingsSha256)``")
    }
    if ($script:CleanupErrors.Count -eq 0) {
        $lines.Add('- Cleanup: HKCU uninstall entry, protocol key, install files, shortcuts and isolated data root removed; no owned processes remain')
    } else {
        $lines.Add("- Cleanup errors: $($script:CleanupErrors.Count); see install/report.json")
    }
    if ($script:Report.errors.Count -gt 0) {
        $lines.Add("- Errors: $($script:Report.errors -join '; ')")
    }
    $markdown = ($lines -join "`n") + "`n"
    [IO.File]::WriteAllText((Join-Path $script:EvidenceRoot 'summary.md'), $markdown, [Text.UTF8Encoding]::new($false))
    if ($env:GITHUB_STEP_SUMMARY) {
        Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value $markdown
    }
}

# Installers may only come from the digest-verified separate staging directory; neither the trusted harness checkout nor the harness working directory mixes in downloaded content.
$workRoot = New-EmptyDirectory -Path $WorkRoot
New-Directory -Path $script:EvidenceRoot
$script:InstallEvidence = New-EmptyDirectory -Path $script:InstallEvidence

Assert-True (Test-Path -LiteralPath $NewInstaller -PathType Leaf) "新安装器不存在：$NewInstaller"
Assert-True (Test-Path -LiteralPath $OldInstaller -PathType Leaf) "旧安装器不存在：$OldInstaller"
Assert-True (-not (Test-PathUnder -Path $NewInstaller -Root $script:RepoRoot)) '新安装器不能位于可信 harness 检出内'
Assert-True (-not (Test-PathUnder -Path $OldInstaller -Root $script:RepoRoot)) '旧安装器不能位于可信 harness 检出内'
Assert-True (-not (Test-PathUnder -Path $NewInstaller -Root $workRoot)) '新安装器不能位于 harness 工作目录内'
Assert-True (-not (Test-PathUnder -Path $OldInstaller -Root $workRoot)) '旧安装器不能位于 harness 工作目录内'
Assert-True (-not [string]::Equals([IO.Path]::GetFullPath($NewInstaller), [IO.Path]::GetFullPath($OldInstaller), [StringComparison]::OrdinalIgnoreCase)) '新旧安装器不能是同一文件'

$newHash = Get-Sha256Hex -Path $NewInstaller
$oldHash = Get-Sha256Hex -Path $OldInstaller
Assert-True ($newHash -eq $script:ExpectedNewHash) "新安装器 SHA-256 不匹配：$newHash"
Assert-True ($oldHash -eq $script:ExpectedOldHash) "旧安装器 SHA-256 不匹配：$oldHash"
Assert-InstallerFileVersion -Path $NewInstaller -Version $ExpectedNewVersion -Label '新安装器'
Assert-InstallerFileVersion -Path $OldInstaller -Version $ExpectedOldVersion -Label '旧安装器'

Assert-True (Test-Path -LiteralPath $FixtureSettings -PathType Leaf) "settings fixture 不存在：$FixtureSettings"
Assert-True (Test-PathUnder -Path $FixtureSettings -Root $script:RepoRoot) 'settings fixture 必须来自受信任检出'
$fixtureHash = Get-Sha256Hex -Path $FixtureSettings

$script:Report = [ordered]@{
    schema      = 1
    status      = 'running'
    startedAt   = (Get-Date).ToUniversalTime().ToString('o')
    endedAt     = $null
    environment = [ordered]@{
        repository  = $env:GITHUB_REPOSITORY
        runId       = $env:GITHUB_RUN_ID
        runAttempt  = $env:GITHUB_RUN_ATTEMPT
        runnerName  = $env:RUNNER_NAME
        runnerImage = $env:ImageOS
        os          = [Environment]::OSVersion.VersionString
        powershell  = $PSVersionTable.PSVersion.ToString()
    }
    installers  = [ordered]@{
        new = [ordered]@{ path = $NewInstaller; version = $ExpectedNewVersion; sha256 = $newHash }
        old = [ordered]@{ path = $OldInstaller; version = $ExpectedOldVersion; sha256 = $oldHash }
    }
    scenarios   = [ordered]@{
        fresh                        = $null
        legacyData                   = $null
        old                          = $null
        passiveRunningMainBlocked    = $null
        passiveExclusiveLockBlocked  = $null
        upgrade                      = $null
        passiveShareDeleteLockUpgrade = $null
    }
    appLaunch   = $null
    cleanup     = $null
    errors      = @()
    steps       = @()
}

try {
    # The installer is already decoupled from user data preflight and no longer reads KERMINAL_CONFIG_ROOT; still really remove the variable, avoiding later child processes inheriting an external data root.
    Remove-Item Env:KERMINAL_CONFIG_ROOT -ErrorAction SilentlyContinue

    Invoke-Step -Name 'preflight' -Action {
        Assert-CleanRunner -RequireFormalRootAbsent
        # An empty string also enters the child process environment; confirm the variable truly does not exist, keeping the acceptance environment aligned with the default data root.
        Assert-True ($null -eq [Environment]::GetEnvironmentVariable('KERMINAL_CONFIG_ROOT', 'Process')) 'KERMINAL_CONFIG_ROOT 必须真正移除，避免继承外部数据根'
        [ordered]@{ clean = $true; defaultInstallDir = $script:DefaultInstallDir }
    } | Out-Null

    $script:Report.scenarios.fresh = Invoke-Step -Name 'fresh-install' -Action {
        $script:InstalledDirs.Add($script:DefaultInstallDir) | Out-Null
        Invoke-Installer -Path $NewInstaller -Label 'fresh-install' -TimeoutSeconds 300
        Wait-For -Description '新版 HKCU 卸载项和 0.4.0 版本' -TimeoutSeconds 90 -Condition {
            $entries = @(Get-InstalledKerminal -Hive HKCU)
            return ($entries.Count -eq 1 -and [string]$entries[0].DisplayVersion -eq $ExpectedNewVersion)
        }
        $entry = Assert-Installation -ExpectedVersion $ExpectedNewVersion -ExpectedPath $script:DefaultInstallDir -RequireProtocol -RequireShippedResources -VerifyManufacturerKey
        return $entry
    }

    Invoke-Step -Name 'fresh-uninstall' -Action {
        Remove-Installation -InstallDir $script:DefaultInstallDir -Label 'fresh-uninstall'
        Assert-NoCleanupErrors
        Assert-CleanRunner -RequireFormalRootAbsent
        [ordered]@{ removed = $true }
    } | Out-Null

    $script:Report.scenarios.legacyData = Invoke-Step -Name 'legacy-data-install' -Action {
        $script:InstalledDirs.Add($script:DefaultInstallDir) | Out-Null
        $legacyRoot = Seed-FormalRootData -Kind 'legacy' -FixtureSettings $FixtureSettings
        $legacyBefore = @(Get-DirectorySnapshot -Path $legacyRoot)
        Invoke-Installer -Path $NewInstaller -Label 'legacy-data-install' -TimeoutSeconds 300
        Wait-For -Description 'legacy 数据存在时新版 HKCU 安装完成' -TimeoutSeconds 90 -Condition {
            $entries = @(Get-InstalledKerminal -Hive HKCU)
            return ($entries.Count -eq 1 -and [string]$entries[0].DisplayVersion -eq $ExpectedNewVersion)
        }
        $entry = Assert-Installation -ExpectedVersion $ExpectedNewVersion -ExpectedPath $script:DefaultInstallDir -RequireProtocol -RequireShippedResources -VerifyManufacturerKey
        Assert-DirectorySnapshotUnchanged -Path $legacyRoot -Before $legacyBefore -Label 'legacy-data-install'
        Remove-Installation -InstallDir $script:DefaultInstallDir -Label 'legacy-data-uninstall'
        Assert-NoCleanupErrors
        Assert-DirectorySnapshotUnchanged -Path $legacyRoot -Before $legacyBefore -Label 'legacy-data-uninstall'
        Remove-FormalRootDataFixture
        Assert-NoCleanupErrors
        Assert-CleanRunner -RequireFormalRootAbsent
        return [ordered]@{
            installVersion = $entry.DisplayVersion
            dataRoot       = $legacyRoot
            dataUnchanged  = $true
        }
    }

    $script:Report.scenarios.old = Invoke-Step -Name 'old-install' -Action {
        $script:InstalledDirs.Add($script:DefaultInstallDir) | Out-Null
        Invoke-Installer -Path $OldInstaller -Label 'old-install' -TimeoutSeconds 300
        Wait-For -Description '旧版 HKCU 卸载项和 0.3.48 版本' -TimeoutSeconds 90 -Condition {
            $entries = @(Get-InstalledKerminal -Hive HKCU)
            return ($entries.Count -eq 1 -and [string]$entries[0].DisplayVersion -eq $ExpectedOldVersion)
        }
        $entries = @(Get-InstalledKerminal -Hive HKCU)
        $oldPath = [string]$entries[0].InstallLocation
        Assert-True (-not [string]::IsNullOrWhiteSpace($oldPath)) '旧版安装器未写 InstallLocation'
        Assert-True (Test-PathEqual -Path $oldPath -Expected $script:DefaultInstallDir) "旧版安装路径 $oldPath 与当前用户默认路径 $script:DefaultInstallDir 不一致"
        $entry = Assert-Installation -ExpectedVersion $ExpectedOldVersion -ExpectedPath $oldPath -RequireProtocol:$false -RequireShippedResources:$false -VerifyManufacturerKey:$false
        # old-install itself does not start the legacy app; if the old installer still auto-launches it, terminate only processes under this install directory.
        # Only the later running-lock scenario briefly starts the legacy version under an isolated root, without running legacy full app acceptance.
        $stoppedCount = [int](Stop-KerminalProcessesForPath -ExecutablePath (Join-Path $oldPath $script:ExeName))
        return [ordered]@{
            path             = $oldPath
            version          = $entry.DisplayVersion
            exeSha256        = Get-Sha256Hex -Path (Join-Path $oldPath $script:ExeName)
            stoppedProcesses = $stoppedCount
        }
    }

    $script:Report.scenarios.passiveRunningMainBlocked = Invoke-Step -Name 'passive-running-main-blocked' -Action {
        $oldPath = [string]$script:Report.scenarios.old.path
        $exePath = Join-Path $oldPath $script:ExeName
        $caseRoot = Join-Path $script:RealLocalAppData ('klp-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
        Assert-True ($caseRoot.Length -le 100) "passive 隔离数据根过长：$caseRoot"
        $dataRoot = Join-Path $caseRoot 'data'
        New-Directory -Path $dataRoot
        $script:CaseRoot = $caseRoot
        $savedConfigRoot = [Environment]::GetEnvironmentVariable('KERMINAL_CONFIG_ROOT', 'Process')
        $process = $null
        $stepResult = $null
        try {
            # Only the legacy child process inherits the isolated root; restore immediately after Start-Process returns, avoiding the installer or later steps inheriting that directory.
            try {
                [Environment]::SetEnvironmentVariable('KERMINAL_CONFIG_ROOT', $dataRoot, 'Process')
                $process = Start-Process -FilePath $exePath -WorkingDirectory $oldPath -PassThru
            } finally {
                if ($null -eq $savedConfigRoot) {
                    Remove-Item Env:KERMINAL_CONFIG_ROOT -ErrorAction SilentlyContinue
                } else {
                    [Environment]::SetEnvironmentVariable('KERMINAL_CONFIG_ROOT', $savedConfigRoot, 'Process')
                }
            }

            Assert-True ($null -ne $process) '旧版主程序未返回进程对象'
            Wait-For -Description '旧版主程序进入运行状态' -TimeoutSeconds 15 -Condition {
                return (-not $process.HasExited -and $null -ne (Get-Process -Id $process.Id -ErrorAction SilentlyContinue))
            }
            # On Windows Server give the legacy main window and image handles time to stabilize, confirming it does not exit immediately after launch.
            Start-Sleep -Seconds 2
            Assert-True (-not $process.HasExited) "旧版主程序在 passive 安装前已退出：PID $($process.Id)"
            $oldExeHash = Get-Sha256Hex -Path $exePath
            $installer = Invoke-Installer -Path $NewInstaller -Arguments @('/P') -AllowNonZeroExit -Label 'passive-running-main-blocked' -TimeoutSeconds 90
            Assert-True ($installer.exitCode -ne 0) "运行中主程序应阻止 passive 升级，实际退出码：$($installer.exitCode)"
            Assert-True ($installer.timedOut -eq $false) '运行中主程序场景不能因模态对话框而超时'
            Assert-True ((Get-Sha256Hex -Path $exePath) -eq $oldExeHash) '运行中主程序场景改动了旧版 kerminal.exe'
            Assert-True (-not $process.HasExited) 'passive 安装器终止了用户的旧版主程序会话'
            Assert-True ($null -ne (Get-Process -Id $process.Id -ErrorAction SilentlyContinue)) '旧版主程序在 passive 安装后已消失'
            $stepResult = [ordered]@{
                exitCode        = $installer.exitCode
                timedOut        = $installer.timedOut
                durationSeconds = $installer.durationSeconds
                oldExeSha256    = $oldExeHash
                oldProcessAlive = (-not $process.HasExited)
                processId       = $process.Id
                configRoot      = $dataRoot
            }
        } finally {
            [void](Stop-KerminalProcessesForPath -ExecutablePath $exePath)
            $remaining = @(Get-KerminalProcessesForPath -ExecutablePath $exePath)
            if ($remaining.Count -gt 0) {
                $script:CleanupErrors.Add("passive-running-main-blocked 仍有 $($remaining.Count) 个进程未回收")
            }
            if ($null -ne $process) { $process.Dispose() }
            try {
                Remove-DirectoryWithRetry -Path $caseRoot
                $script:CaseRoot = $null
            } catch {
                $script:CleanupErrors.Add("删除 passive-running-main-blocked 隔离根失败：$($_.Exception.Message)")
            }
        }
        Assert-NoCleanupErrors
        return $stepResult
    }

    $script:Report.scenarios.passiveExclusiveLockBlocked = Invoke-Step -Name 'passive-exclusive-lock-blocked' -Action {
        $oldPath = [string]$script:Report.scenarios.old.path
        $exePath = Join-Path $oldPath $script:ExeName
        Wait-For -Description '独占锁场景前旧版进程全部退出' -TimeoutSeconds 60 -Condition {
            return (@(Get-KerminalProcessesForPath -ExecutablePath $exePath).Count -eq 0)
        }

        # Share only read, denying later writes and deletes; finally ensures no assertion failure leaves a handle open.
        $handle = [IO.File]::Open($exePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        $stepResult = $null
        try {
            $oldExeHash = Get-Sha256Hex -Path $exePath
            $installer = Invoke-Installer -Path $NewInstaller -Arguments @('/P') -AllowNonZeroExit -Label 'passive-exclusive-lock-blocked' -TimeoutSeconds 60
            Assert-True ($installer.exitCode -ne 0) "独占锁应阻止 passive 升级，实际退出码：$($installer.exitCode)"
            Assert-True ($installer.timedOut -eq $false) '独占锁场景不能因模态对话框而超时'
            Assert-True ((Get-Sha256Hex -Path $exePath) -eq $oldExeHash) '独占锁场景改动了旧版 kerminal.exe'
            $staleFiles = @(Get-StaleMainBinaryFiles -InstallDir $oldPath)
            Assert-True ($staleFiles.Count -eq 0) "独占锁失败后仍留下主程序暂存文件：$(($staleFiles | ForEach-Object { $_.FullName }) -join ', ')"
            $stepResult = [ordered]@{
                exitCode        = $installer.exitCode
                timedOut        = $installer.timedOut
                durationSeconds = $installer.durationSeconds
                oldExeSha256    = $oldExeHash
                staleFileCount  = $staleFiles.Count
            }
        } finally {
            $handle.Dispose()
        }
        Assert-True (@(Get-StaleMainBinaryFiles -InstallDir $oldPath).Count -eq 0) '独占锁句柄释放后仍存在主程序暂存文件'
        return $stepResult
    }

    $script:Report.scenarios.upgrade = Invoke-Step -Name 'upgrade-install' -Action {
        $oldPath = [string]$script:Report.scenarios.old.path
        Wait-For -Description '升级前旧版进程全部退出' -TimeoutSeconds 60 -Condition {
            return (@(Get-KerminalProcessesForPath -ExecutablePath (Join-Path $oldPath $script:ExeName)).Count -eq 0)
        }
        $blockedRoot = Seed-FormalRootData -Kind 'blocked' -FixtureSettings $FixtureSettings
        $blockedBefore = @(Get-DirectorySnapshot -Path $blockedRoot)
        Invoke-Installer -Path $NewInstaller -Label 'upgrade-install' -TimeoutSeconds 300
        Wait-For -Description '覆盖升级后 HKCU 版本变为 0.4.0' -TimeoutSeconds 90 -Condition {
            $entries = @(Get-InstalledKerminal -Hive HKCU)
            return ($entries.Count -eq 1 -and [string]$entries[0].DisplayVersion -eq $ExpectedNewVersion)
        }
        $entry = Assert-Installation -ExpectedVersion $ExpectedNewVersion -ExpectedPath $oldPath -RequireProtocol -RequireShippedResources -VerifyManufacturerKey
        $newExeHash = Get-Sha256Hex -Path (Join-Path $oldPath $script:ExeName)
        Assert-True ($newExeHash -ne [string]$script:Report.scenarios.old.exeSha256) '覆盖升级后主程序摘要未变化'
        Assert-DirectorySnapshotUnchanged -Path $blockedRoot -Before $blockedBefore -Label 'blocked-data-upgrade'

        Remove-FormalRootDataFixture
        Assert-NoCleanupErrors
        return [ordered]@{
            path                = $oldPath
            version             = $entry.DisplayVersion
            exeSha256           = $newExeHash
            protocol            = Get-DefaultRegistryValue -Path (Join-Path $script:ProtocolKey 'shell\open\command')
            protocolDescription = $entry.ProtocolDescription
            oldVersion          = $script:Report.scenarios.old.version
            dataRootState       = 'blocked'
            dataRootUnchanged   = $true
        }
    }

    $script:Report.scenarios.passiveShareDeleteLockUpgrade = Invoke-Step -Name 'passive-share-delete-lock-stages-and-upgrades' -Action {
        $oldPath = [string]$script:Report.scenarios.old.path
        $exePath = Join-Path $oldPath $script:ExeName

        # Existing /S upgrade assertions stay unchanged; here clean up and reinstall the legacy version so C is a real old -> new /P upgrade,
        # adjacent to first-start validation with no other installer clearing .stale evidence in between.
        Remove-Installation -InstallDir $oldPath -Label 'passive-share-delete-old-reset'
        Assert-NoCleanupErrors
        Assert-CleanRunner -RequireFormalRootAbsent
        Invoke-Installer -Path $OldInstaller -Label 'passive-share-delete-old-install' -TimeoutSeconds 300
        Wait-For -Description 'passive 场景重装后的旧版 HKCU 卸载项' -TimeoutSeconds 90 -Condition {
            $entries = @(Get-InstalledKerminal -Hive HKCU)
            return ($entries.Count -eq 1 -and [string]$entries[0].DisplayVersion -eq $ExpectedOldVersion)
        }
        $oldEntry = Assert-Installation -ExpectedVersion $ExpectedOldVersion -ExpectedPath $oldPath -RequireProtocol:$false -RequireShippedResources:$false -VerifyManufacturerKey:$false
        [void](Stop-KerminalProcessesForPath -ExecutablePath $exePath)
        Wait-For -Description '共享删除锁场景前旧版进程全部退出' -TimeoutSeconds 60 -Condition {
            return (@(Get-KerminalProcessesForPath -ExecutablePath $exePath).Count -eq 0)
        }

        # Share read and delete but not write, simulating AV/Defender or a kernel SEC_IMAGE read handle.
        $handle = [IO.File]::Open($exePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, ([IO.FileShare]::Read -bor [IO.FileShare]::Delete))
        $stepResult = $null
        try {
            $oldExeHash = Get-Sha256Hex -Path $exePath
            Assert-True ($oldExeHash -eq [string]$script:Report.scenarios.old.exeSha256) 'passive 场景重装的旧版主程序摘要与 old-install 不一致'
            # Also capture the structured result to record duration, but immediately require exit code 0 here, without relaxing the success criterion.
            $installer = Invoke-Installer -Path $NewInstaller -Arguments @('/P') -AllowNonZeroExit -Label 'passive-share-delete-lock-stages-and-upgrades' -TimeoutSeconds 120
            Assert-True ($installer.exitCode -eq 0) "共享删除锁应允许暂存并完成升级，实际退出码：$($installer.exitCode)；stderr: $($installer.stderr)"
            Assert-True ($installer.timedOut -eq $false) '共享删除锁升级不能因模态对话框而超时'
            $entry = Assert-Installation -ExpectedVersion $ExpectedNewVersion -ExpectedPath $oldPath -RequireProtocol -RequireShippedResources -VerifyManufacturerKey
            $newExeHash = Get-Sha256Hex -Path $exePath
            Assert-True ($newExeHash -ne $oldExeHash) '共享删除锁升级后主程序摘要未变化'
            $handle.Position = 0
            $hasher = [Security.Cryptography.SHA256]::Create()
            try {
                $hashBytes = $hasher.ComputeHash($handle)
            } finally {
                $hasher.Dispose()
            }
            $heldHandleHash = [Convert]::ToHexString($hashBytes).ToLowerInvariant()
            Assert-True ($heldHandleHash -eq $oldExeHash) '共享删除锁句柄对应的旧 inode 内容在升级过程中被改动'
            $staleFiles = @(Get-StaleMainBinaryFiles -InstallDir $oldPath)
            $stepResult = [ordered]@{
                path            = $oldPath
                version         = $entry.DisplayVersion
                exitCode        = $installer.exitCode
                timedOut        = $installer.timedOut
                durationSeconds = $installer.durationSeconds
                oldVersion      = $oldEntry.DisplayVersion
                oldExeSha256    = $oldExeHash
                newExeSha256    = $newExeHash
                heldHandleSha256 = $heldHandleHash
                stagedFiles     = @($staleFiles | ForEach-Object { $_.FullName })
                unlinkedWhileHandleOpen = ($staleFiles.Count -eq 0)
            }
        } finally {
            $handle.Dispose()
        }
        return $stepResult
    }

    $script:Report.appLaunch = Invoke-Step -Name 'new-app-launch' -Action {
        $upgradePath = [string]$script:Report.scenarios.passiveShareDeleteLockUpgrade.path
        $staleBeforeLaunch = @(Get-StaleMainBinaryFiles -InstallDir $upgradePath)
        $seededStaleFile = $false
        if ($staleBeforeLaunch.Count -eq 0) {
            $staleDir = Join-Path $upgradePath '.stale'
            New-Directory -Path $staleDir
            [IO.File]::WriteAllBytes((Join-Path $staleDir 'kerminal.exe.99.old'), [byte[]](0x4d, 0x5a))
            $seededStaleFile = $true
            $staleBeforeLaunch = @(Get-StaleMainBinaryFiles -InstallDir $upgradePath)
        }
        Assert-True ($staleBeforeLaunch.Count -ge 1) '首次启动前应仍有共享删除锁留下的旧主程序暂存文件'
        $appResult = Start-AcceptanceApp -InstallDir $upgradePath -Executable (Join-Path $upgradePath $script:ExeName) -FixtureSettings $FixtureSettings -FixtureHash $fixtureHash
        $staleAfterLaunch = @(Get-StaleMainBinaryFiles -InstallDir $upgradePath)
        Assert-True ($staleAfterLaunch.Count -eq 0) "新版首次启动未清理暂存主程序：$(($staleAfterLaunch | ForEach-Object { $_.FullName }) -join ', ')"
        $appResult['staleCleanupVerified'] = $true
        $appResult['stagedFilesBeforeLaunch'] = @($staleBeforeLaunch | ForEach-Object { $_.FullName })
        $appResult['seededStaleFile'] = $seededStaleFile
        return $appResult
    }

    Invoke-Step -Name 'upgrade-uninstall' -Action {
        $upgradePath = [string]$script:Report.scenarios.upgrade.path
        Remove-Installation -InstallDir $upgradePath -Label 'upgrade-uninstall'
        Assert-NoCleanupErrors
        Assert-CleanRunner -RequireFormalRootAbsent
        [ordered]@{ removed = $true }
    } | Out-Null

    $script:Report.status = 'passed'
} catch {
    $script:Failure = $_
    $script:Report.status = 'failed'
    $script:Report.errors += $_.Exception.Message
} finally {
    if ($null -ne $script:AppProcess -and -not $script:AppProcess.HasExited) {
        try { $script:AppProcess.Kill($true) } catch { }
        [void]$script:AppProcess.WaitForExit(15000)
    }
    foreach ($installDir in @($script:InstalledDirs | Select-Object -Unique)) {
        try {
            Remove-Installation -InstallDir $installDir -Label 'final-cleanup'
        } catch {
            $script:CleanupErrors.Add("最终清理 $installDir 失败：$($_.Exception.Message)")
        }
    }
    if ($null -ne $script:CaseRoot) {
        try {
            Remove-DirectoryWithRetry -Path $script:CaseRoot
            $script:CaseRoot = $null
        } catch {
            $script:CleanupErrors.Add("删除隔离数据根失败：$($_.Exception.Message)")
        }
    }
    if ($script:FormalRootFixtureOwned) {
        Remove-FormalRootDataFixture
    }
    if ($null -ne $script:SavedConfigRoot) {
        [Environment]::SetEnvironmentVariable('KERMINAL_CONFIG_ROOT', $script:SavedConfigRoot, 'Process')
    }
    try {
        Save-Report
    } catch {
        $script:CleanupErrors.Add("写报告失败：$($_.Exception.Message)")
    }
}

if ($null -ne $script:Failure) {
    throw $script:Failure
}
if ($script:CleanupErrors.Count -gt 0) {
    throw ('验收清理未完成：' + ($script:CleanupErrors -join '; '))
}
