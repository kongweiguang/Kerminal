# @author kongweiguang
#Requires -Version 7.0
param(
    [Parameter(Mandatory)][string]$ExecutablePath,
    [string]$ExpectedSidecarSha256,
    [string]$PluginPath,
    [string]$PluginCliPath,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [ValidateSet('light','dark','system','all')][string]$Theme='light',
    [ValidateRange(60,900)][int]$TimeoutSeconds=300
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'

function Initialize-PluginListLauncher {
    # Extract only the existing background launcher's declarations and full Job assembly block; do not run the old probe or assemble the platform lifecycle by hand.
    # @author kongweiguang
    $tokens=$null; $errors=$null
    $ast=[Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'native-desktop-launcher.ps1'),[ref]$tokens,[ref]$errors)
    if ($errors.Count) { throw 'Cannot parse the existing native desktop launcher.' }
    $parts=[Collections.Generic.List[string]]::new()
    foreach ($name in @('Get-NativeDesktopLauncherSource','Replace-NativeDesktopLauncherPart','Stop-OwnedDesktopProbe')) {
        $matches=@($ast.FindAll({param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $name},$true))
        if ($matches.Count -ne 1) { throw "Launcher function is missing or ambiguous: $name" }
        $parts.Add($matches[0].Extent.Text)
    }
    $jobs=@($ast.FindAll({param($node) $node -is [Management.Automation.Language.AssignmentStatementAst] -and $node.Left.Extent.Text -ceq '$jobSource'},$true))
    $launch=@($ast.FindAll({param($node) $node -is [Management.Automation.Language.IfStatementAst] -and $node.Extent.Text.StartsWith("if (-not ('Kerminal.NativeDesktopAcceptance.NativeDesktopLauncher'",[StringComparison]::Ordinal)},$true))
    if ($jobs.Count -ne 1 -or $launch.Count -ne 1) { throw 'The complete Job launcher cannot be identified.' }
    $parts.Add($jobs[0].Extent.Text); $parts.Add($launch[0].Extent.Text)
    $source=$parts -join "`n"
    # Dynamic scriptblocks have no source file; pin the extracted function's dependency directory first so its PSScriptRoot does not become empty.
    $source=$source.Replace('$PSScriptRoot',("'"+$PSScriptRoot.Replace("'","''")+"'"))
    $old='--native-acceptance --output-dir '
    $new='--plugin-list-performance-acceptance --dev-plugin " + QuoteArgument(Environment.GetEnvironmentVariable("KERMINAL_PLUGIN_LIST_DEV_PLUGIN")) + " --output-dir '
    if ($source.Split($old).Count -ne 2) { throw 'The native desktop launcher command changed.' }
    $source=$source.Replace($old,$new).Replace('Kerminal.NativeDesktopAcceptance','Kerminal.PluginListPerformance')
    . ([scriptblock]::Create($source))
}


function Get-ListHardwareMetadata {
    # A hardware inventory is not the actual GPU backend; the latter stays unknown, avoiding marking software rendering as hardware pass.
    # @author kongweiguang
    try {
        [pscustomobject]@{
            OS=(Get-CimInstance Win32_OperatingSystem | Select-Object Caption,Version,BuildNumber)
            CPU=@(Get-CimInstance Win32_Processor | Select-Object Name,NumberOfCores,NumberOfLogicalProcessors)
            MemoryBytes=(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory
            VideoControllers=@(Get-CimInstance Win32_VideoController | Select-Object Name,DriverVersion,AdapterRAM)
            ActualRendererBackend='unknown'
        }
    } catch { [pscustomobject]@{Error=$_.Exception.Message;ActualRendererBackend='unknown'} }
}

function Get-ListProcessSample {
    # The PID may leave the process table before the kernel exit handle signals; a missing sample does not mean success, and the exit code and report are still checked via the original handle.
    # @author kongweiguang
    param([int]$OwnedProcessId, [long]$ElapsedMilliseconds)
    $owned=$null
    try {
        $owned=[Diagnostics.Process]::GetProcessById($OwnedProcessId)
        $owned.Refresh()
        return [pscustomobject]@{UtcMilliseconds=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds();ElapsedMilliseconds=$ElapsedMilliseconds;ProcessId=$OwnedProcessId;WorkingSetBytes=$owned.WorkingSet64;PrivateMemoryBytes=$owned.PrivateMemorySize64;CpuMilliseconds=$owned.TotalProcessorTime.TotalMilliseconds}
    } catch {
        $cause=$_.Exception.GetBaseException()
        if($cause -is [ArgumentException]){return $null}
        if($cause -is [InvalidOperationException] -and $null -ne $owned -and $owned.HasExited){return $null}
        throw
    } finally {if($null -ne $owned){$owned.Dispose()}}
}

function Get-ListProcessTreeSample {
    # Collect only along the current candidate PID's parent-child relations and save the image path and file SHA256; short-lived exit races may
    # leave individual rows without a path, so the sampling stage keeps complete rows and the gate accepts only real Sidecar processes with a path belonging to the copy.
    # @author kongweiguang
    param([int]$RootProcessId, [long]$ElapsedMilliseconds, [hashtable]$ImageHashes)
    $rows = @(Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name, ExecutablePath, CommandLine, CreationDate)
    $ids = [Collections.Generic.HashSet[uint32]]::new()
    $null = $ids.Add([uint32]$RootProcessId)
    do {
        $added = $false
        foreach ($row in $rows) {
            if ($ids.Contains([uint32]$row.ParentProcessId) -and $ids.Add([uint32]$row.ProcessId)) { $added = $true }
        }
    } while ($added)
    $members = @($rows | Where-Object { $ids.Contains([uint32]$_.ProcessId) } | ForEach-Object {
        $imagePath = $_.ExecutablePath
        if ([string]::IsNullOrWhiteSpace($imagePath)) {
            try { $imagePath = (Get-Process -Id $_.ProcessId -ErrorAction Stop).Path } catch { $imagePath = $null }
        }
        $imageSha256 = $null
        if (-not [string]::IsNullOrWhiteSpace($imagePath)) {
            if (-not $ImageHashes.ContainsKey($imagePath)) {
                try { $ImageHashes[$imagePath] = (Get-FileHash -LiteralPath $imagePath -Algorithm SHA256).Hash.ToLowerInvariant() } catch { $ImageHashes[$imagePath] = $null }
            }
            $imageSha256 = $ImageHashes[$imagePath]
        }
        # Memory samples and JSON readbacks both use property access; an OrderedDictionary that does not expose keys as properties would make the evidence gate misjudge them as missing.
        [pscustomobject][ordered]@{
            pid = [int]$_.ProcessId
            parentPid = [int]$_.ParentProcessId
            name = $_.Name
            executablePath = $imagePath
            imageSha256 = $imageSha256
            commandLine = $_.CommandLine
            created = $_.CreationDate
        }
    })
    return [pscustomobject][ordered]@{
        elapsedMs = $ElapsedMilliseconds
        unixMs = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
        processes = $members
    }
}

function Assert-PluginListProcessTree {
    # The Sidecar process must come from the candidate desktop process tree, with its image inside this run's read-only plugin copy, and the sample and file SHA
    # must agree; the optional expected digest additionally binds the candidate build receipt, so a process name alone cannot pass.
    # @author kongweiguang
    param($Samples, [string]$CandidatePath, [string]$CandidateSha256, [int]$RootProcessId, [string]$ExpectedSidecarSha256, [string]$PluginCopyPath, [string]$PluginId)
    if ($null -eq $Samples -or @($Samples).Count -lt 1) { throw 'Plugin list process tree samples are missing.' }
    $root = $null
    $hosts = [ordered]@{}
    $treeLines = [Collections.Generic.HashSet[string]]::new()
    $copyPath = ConvertTo-NormalListPath $PluginCopyPath
    foreach ($sample in @($Samples)) {
        foreach ($process in @($sample.processes)) {
            $processId = Get-RequiredNumber $process 'pid'
            $name = Get-RequiredString $process 'name'
            $imagePath = $process.PSObject.Properties['executablePath'].Value
            $imageSha = $process.PSObject.Properties['imageSha256'].Value
            $line = "$processId`t$name`t$imageSha"
            $null = $treeLines.Add($line)
            if ($processId -eq $RootProcessId) { $root = $process }
            # The Sidecar is launched from a standalone binary inside the plugin package; use the image path to attribute it to this run's read-only copy,
            # and the process name only narrows candidates and cannot alone prove this plugin's binary is what runs.
            if ($name -ieq 'sidecar.exe' -or $name -ieq 'sidecar') {
                $hostPath = ConvertTo-NormalListPath (Get-RequiredString $process 'executablePath')
                $hostSha = Get-RequiredString $process 'imageSha256'
                $prefix = $copyPath.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
                if (-not $hostPath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { throw "Plugin sidecar image is outside this run plugin copy: $hostPath" }
                if (-not [string]::IsNullOrWhiteSpace($ExpectedSidecarSha256) -and $hostSha -cne $ExpectedSidecarSha256) { throw 'Plugin sidecar sampled image hash does not match the expected build identity.' }
                $key = "$processId|$hostPath|$hostSha"
                if (-not $hosts.Contains($key)) {
                    $hosts[$key] = [pscustomobject]@{ProcessId = $processId; Name = $name; ImagePath = $hostPath; ImageSha256 = $hostSha; PluginId = $PluginId }
                }
            }
        }
    }
    if ($null -eq $root) { throw 'Candidate desktop process was not observed in the process tree.' }
    $rootPath = ConvertTo-NormalListPath (Get-RequiredString $root 'executablePath')
    $candidatePath = ConvertTo-NormalListPath $CandidatePath
    if (-not $rootPath.Equals($candidatePath, [StringComparison]::OrdinalIgnoreCase)) { throw 'Candidate desktop image path does not match the launched executable.' }
    $rootSha = (Get-FileHash -LiteralPath $rootPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($rootSha -cne $CandidateSha256 -or (Get-RequiredString $root 'imageSha256') -cne $rootSha) { throw 'Candidate desktop image hash mismatch.' }
    if (@($hosts.Keys).Count -lt 1) { throw 'Plugin sidecar process was not observed in the candidate process tree.' }
    $verified = @()
    foreach ($hostEntry in $hosts.Values) {
        $path = ConvertTo-NormalListPath $hostEntry.ImagePath
        $sha = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($sha -cne $hostEntry.ImageSha256) { throw "Plugin sidecar image hash does not match the sampled bytes: $path" }
        if (-not [string]::IsNullOrWhiteSpace($ExpectedSidecarSha256) -and $sha -cne $ExpectedSidecarSha256) { throw "Plugin sidecar image hash does not match the expected build identity: $path" }
        $verified += [pscustomobject]@{ProcessId = $hostEntry.ProcessId; Name = $hostEntry.Name; ImagePath = $path; ImageSha256 = $sha; PluginId = $hostEntry.PluginId }
    }
    $treeText = ((@($treeLines) | Sort-Object -CaseSensitive) -join "`n")
    $treeSha = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($treeText))).ToLowerInvariant()
    return [pscustomobject]@{
        RootProcessId = $RootProcessId
        RootImagePath = $rootPath
        RootImageSha256 = $rootSha
        ExpectedSidecarSha256 = $ExpectedSidecarSha256
        SidecarProcesses = $verified
        ProcessTreeSha256 = $treeSha
        SampleCount = @($Samples).Count
    }
}

function ConvertTo-NormalListPath {
    # Rust canonicalize returns a \\?\ prefix on Windows; the gate only compares the same real path, so prefix differences do not cause false failures.
    # @author kongweiguang
    param([string]$Path)
    $full = [IO.Path]::GetFullPath($Path)
    if ($full.StartsWith('\\?\UNC\', [StringComparison]::OrdinalIgnoreCase)) { return '\\' + $full.Substring(8) }
    if ($full.StartsWith('\\?\', [StringComparison]::OrdinalIgnoreCase)) { return $full.Substring(4) }
    return $full
}

function Get-ListTargetOs {
    # Align with Rust's std::env::consts::OS; other platforms explicitly return non-windows.
    # @author kongweiguang
    if ($IsWindows) { return 'windows' }
    if ($IsLinux) { return 'linux' }
    if ($IsMacOS) { return 'macos' }
    return 'unknown'
}

function Get-ListTargetArch {
    # PowerShell uses x64/arm64 names while Rust uses x86_64/aarch64; the gate must compare the same semantics.
    # @author kongweiguang
    $architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    if ($architecture -ieq 'x64') { return 'x86_64' }
    if ($architecture -ieq 'arm64') { return 'aarch64' }
    if ($architecture -ieq 'x86') { return 'x86' }
    return $architecture.ToLowerInvariant()
}

function Complete-OwnedProcessCleanup {
    # finally cleanup must keep the first original error and continue the remaining steps; new exceptions from querying the Job or Dispose
    # are only aggregated as additional diagnostics and must not overwrite the sampling failure itself or the first cleanup failure.
    # @author kongweiguang
    param($Process, [int]$WaitMilliseconds = 10000)
    $errors = [Collections.Generic.List[string]]::new()
    if ($null -eq $Process) { return ,$errors }
    $active = $null
    try { $active = $Process.GetJobSnapshot().ActiveProcesses } catch { $errors.Add("GetJobSnapshot failed: $($_.Exception.Message)") }
    # On snapshot failure still attempt termination, avoiding leaving a running candidate Job just because a diagnostic query failed.
    if ($null -eq $active -or $active -gt 0) {
        try { $Process.TerminateJob(1) } catch { $errors.Add("TerminateJob failed: $($_.Exception.Message)") }
    }
    try {
        if (-not $Process.WaitForExit($WaitMilliseconds)) { $errors.Add('Owned candidate did not terminate.') }
    } catch { $errors.Add("WaitForExit failed: $($_.Exception.Message)") }
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(10)
        while ($true) {
            if ($Process.GetJobSnapshot().ActiveProcesses -eq 0) { break }
            if ([DateTime]::UtcNow -ge $deadline) { $errors.Add('Owned Job still has descendants.'); break }
            Start-Sleep -Milliseconds 100
        }
    } catch { $errors.Add("GetJobSnapshot failed: $($_.Exception.Message)") }
    # Dispose goes last and is caught independently, ensuring every earlier cleanup action was attempted at least once.
    try { $Process.Dispose() } catch { $errors.Add("Dispose failed: $($_.Exception.Message)") }
    return ,$errors
}

function Get-CleanupFailureMessage {
    # The first failure is the primary diagnostic, cleanup errors are only appended after; cleanup failures become the final error only when there is no primary failure.
    # This way a Dispose or second Job query failure does not overwrite the real sampling failure.
    # @author kongweiguang
    param($PrimaryFailure, $CleanupErrors)
    $cleanupCount = @($CleanupErrors).Count
    if ($null -ne $PrimaryFailure) {
        if ($cleanupCount -gt 0) { return "$($PrimaryFailure.Exception.Message) Cleanup also failed: $($CleanupErrors -join '; ')" }
        return $PrimaryFailure
    }
    if ($cleanupCount -gt 0) { return "Owned process cleanup failed: $($CleanupErrors -join '; ')" }
    return $null
}

function Get-RequiredNumber {
    # Reject missing, strings, non-finite and non-integer values, preventing PowerShell from turning nulls or booleans into valid zeros.
    # @author kongweiguang
    param($Object, [string]$Name, [bool]$AllowNegative = $false)
    if ($null -eq $Object -or $null -eq $Object.PSObject.Properties[$Name]) { throw "Missing numeric field: $Name" }
    $value = $Object.PSObject.Properties[$Name].Value
    if ($null -eq $value -or $value -is [bool] -or $value -is [string] -or $value -isnot [ValueType]) { throw "Invalid numeric field: $Name" }
    try { $number = [double]$value } catch { throw "Invalid numeric field: $Name" }
    if (![double]::IsFinite($number) -or [math]::Abs($number) -gt 9007199254740991 -or $number -ne [math]::Floor($number) -or (!$AllowNegative -and $number -lt 0)) { throw "Invalid numeric field: $Name" }
    return $number
}

function Get-RequiredBoolean {
    # Under StrictMode, neither missing properties nor the string "true" can pose as real boolean evidence.
    # @author kongweiguang
    param($Object, [string]$Name)
    if ($null -eq $Object -or $null -eq $Object.PSObject.Properties[$Name] -or $Object.PSObject.Properties[$Name].Value -isnot [bool]) { throw "Boolean field '$Name' is missing or invalid." }
    return [bool]$Object.PSObject.Properties[$Name].Value
}

function Get-RequiredFiniteNumber {
    # Geometry fields allow DPI fractions but still reject missing, strings, booleans, NaN and non-positive values.
    # @author kongweiguang
    param($Object, [string]$Name)
    if ($null -eq $Object -or $null -eq $Object.PSObject.Properties[$Name]) { throw "Missing numeric field: $Name" }
    $value = $Object.PSObject.Properties[$Name].Value
    if ($null -eq $value -or $value -is [bool] -or $value -is [string] -or $value -isnot [ValueType]) { throw "Invalid numeric field: $Name" }
    $number = [double]$value
    if (![double]::IsFinite($number) -or $number -le 0 -or $number -gt 9007199254740991) { throw "Invalid numeric field: $Name" }
    return $number
}

function Get-RequiredString {
    # Accept only non-empty strings; numbers or empty instances cannot serve as stage, identity or business key evidence.
    # @author kongweiguang
    param($Object, [string]$Name)
    if ($null -eq $Object -or $null -eq $Object.PSObject.Properties[$Name]) { throw "Missing string field: $Name" }
    $value = $Object.PSObject.Properties[$Name].Value
    if ($value -isnot [string] -or [string]::IsNullOrWhiteSpace($value)) { throw "Invalid string field: $Name" }
    return [string]$value
}

function Get-RequiredObject {
    # Accept only PSCustomObject; strings, arrays, hashtables and .NET instances cannot pose as nested report objects.
    # @author kongweiguang
    param($Object, [string]$Name)
    if ($null -eq $Object -or $null -eq $Object.PSObject.Properties[$Name]) { throw "Missing object field: $Name" }
    $value = $Object.PSObject.Properties[$Name].Value
    if ($null -eq $value) { throw "Missing object field: $Name" }
    if ($value -isnot [pscustomobject]) { throw "Invalid object field: $Name" }
    return $value
}

function Get-RequiredArray {
    # Array fields must remain real arrays; scalars or objects cannot pose as per-item evidence collections even if @() can wrap them.
    # @author kongweiguang
    param($Object, [string]$Name)
    if ($null -eq $Object -or $null -eq $Object.PSObject.Properties[$Name]) { throw "Missing array field: $Name" }
    $value = $Object.PSObject.Properties[$Name].Value
    if ($value -isnot [Array]) { throw "Invalid array field: $Name" }
    return ,@($value)
}

function Get-PluginDigestRule {
    # Rule text is written into the Rust report and verified verbatim here; cross-language recomputation must not choose different sort or join orders.
    # @author kongweiguang
    return 'sha256 over all regular files under plugin root, sorted by ordinal UTF-8 path bytes, each file contributing uint64-le path length, path bytes, uint64-le content length, content bytes'
}

function ConvertTo-UInt64LittleEndian {
    # Generate little-endian bytes explicitly, without relying on runtime BitConverter endianness assumptions.
    # @author kongweiguang
    param([long]$Value)
    if ($Value -lt 0) { throw 'Length must not be negative.' }
    return [byte[]]@(
        [byte]($Value -band 0xff),
        [byte](($Value -shr 8) -band 0xff),
        [byte](($Value -shr 16) -band 0xff),
        [byte](($Value -shr 24) -band 0xff),
        [byte](($Value -shr 32) -band 0xff),
        [byte](($Value -shr 40) -band 0xff),
        [byte](($Value -shr 48) -band 0xff),
        [byte](($Value -shr 56) -band 0xff)
    )
}

function Compare-Utf8Ordinal {
    # Rust's String ordering compares UTF-8 bytes; .NET ordinal comparison uses UTF-16 code units,
    # which differ for non-BMP characters, so UTF-8 byte sequences are compared explicitly here.
    # @author kongweiguang
    param([string]$Left, [string]$Right)
    $leftBytes = [Text.Encoding]::UTF8.GetBytes($Left)
    $rightBytes = [Text.Encoding]::UTF8.GetBytes($Right)
    $length = [Math]::Min($leftBytes.Length, $rightBytes.Length)
    for ($i = 0; $i -lt $length; $i++) {
        if ($leftBytes[$i] -cne $rightBytes[$i]) { return $(if ($leftBytes[$i] -lt $rightBytes[$i]) { -1 } else { 1 }) }
    }
    return $leftBytes.Length.CompareTo($rightBytes.Length)
}

function Get-PluginContentDigest {
    # Independently enumerate the plugin directory's actual regular files and recompute the digest per shared rules; manifest, Sidecar binaries and views
    # all enter the digest, and any change to binary or view bytes will disagree with the Rust report.
    # @author kongweiguang
    param([string]$PluginPath)
    $root = [IO.Path]::GetFullPath((Resolve-Path -LiteralPath $PluginPath).Path)
    $paths = [Collections.Generic.List[string]]::new()
    foreach ($file in @(Get-ChildItem -LiteralPath $root -Recurse -File -Force -ErrorAction Stop)) {
        # Symlinks and directory junctions point outside the plugin root and must not enter the digest as regular file bytes; hard links are still the same regular file.
        $linkType = $file.PSObject.Properties['LinkType']
        if ($null -ne $linkType -and $null -ne $linkType.Value -and $linkType.Value -notin @('HardLink')) { throw "Plugin package contains a link: $($file.FullName)" }
        $relative = $file.FullName.Substring($root.Length).TrimStart([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar).Replace('\', '/')
        if ([string]::IsNullOrEmpty($relative)) { throw "Plugin package file path is invalid: $($file.FullName)" }
        $paths.Add($relative)
    }
    $paths.Sort([System.Comparison[string]] { param($left, $right) Compare-Utf8Ordinal $left $right })
    $hash = [Security.Cryptography.IncrementalHash]::CreateHash([Security.Cryptography.HashAlgorithmName]::SHA256)
    try {
        foreach ($path in $paths) {
            $full = Join-Path $root $path
            $bytes = [IO.File]::ReadAllBytes($full)
            $pathBytes = [Text.Encoding]::UTF8.GetBytes($path)
            $hash.AppendData((ConvertTo-UInt64LittleEndian ([long]$pathBytes.Length)))
            $hash.AppendData($pathBytes)
            $hash.AppendData((ConvertTo-UInt64LittleEndian ([long]$bytes.Length)))
            $hash.AppendData($bytes)
        }
        return [Convert]::ToHexString($hash.GetHashAndReset()).ToLowerInvariant()
    } finally {
        $hash.Dispose()
    }
}

function Assert-PluginListPluginCopy {
    # The report must point at the copy actually executed in this run inside the output root; all copy files are read-only, and PS
    # recomputes the whole-file digest from the same path to match the report, so the original fixture digest or a same-size swap cannot pose as executed bytes.
    # @author kongweiguang
    param($Report, [string]$OutputDirectory, [string]$SourcePlugin)
    $copyPath = [IO.Path]::GetFullPath((Join-Path $OutputDirectory 'plugin'))
    $copyResolved = ConvertTo-NormalListPath (Resolve-Path -LiteralPath $copyPath).Path
    $outputRoot = (ConvertTo-NormalListPath $OutputDirectory).TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
    if (-not $copyResolved.StartsWith($outputRoot + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) { throw 'Plugin acceptance copy is outside the output root.' }
    $reportedCopy = ConvertTo-NormalListPath (Get-RequiredString $Report 'pluginCopyPath')
    if (-not $reportedCopy.Equals($copyResolved, [StringComparison]::OrdinalIgnoreCase)) { throw 'Plugin report copy path is not the acceptance copy verified by the runner.' }
    $reportedSource = ConvertTo-NormalListPath (Get-RequiredString $Report 'pluginSourcePath')
    if (-not $reportedSource.Equals((ConvertTo-NormalListPath $SourcePlugin), [StringComparison]::OrdinalIgnoreCase)) { throw 'Plugin report source path is not the requested fixture path.' }
    if ((Get-RequiredString $Report 'immutableMode') -cne 'all acceptance-copy files set read-only before startup; full-tree digest recomputed after sampling') { throw 'Plugin copy immutable mode is not the expected read-only full-tree rule.' }
    if (!(Get-RequiredBoolean $Report 'pluginCopyStable')) { throw 'Plugin acceptance copy was not proven stable during sampling.' }
    foreach ($file in @(Get-ChildItem -LiteralPath $copyResolved -Recurse -File -Force -ErrorAction Stop)) {
        if (-not $file.IsReadOnly) { throw "Plugin acceptance copy file is writable: $($file.FullName)" }
    }
    $digest = Get-PluginContentDigest $copyPath
    if ((Get-RequiredString $Report 'pluginSha256') -cne $digest) { throw 'Plugin acceptance copy digest does not match the executed bytes.' }
    return [pscustomobject]@{ CopyPath = $copyResolved; Digest = $digest }
}

function Get-RequiredElementNumber {
    # Array elements must also keep numeric types; strings or booleans cannot pose as target indices after coercion.
    # @author kongweiguang
    param($Array, [int]$Index, [string]$Name)
    if ($null -eq $Array -or $Index -lt 0 -or $Index -ge @($Array).Count) { throw "Missing numeric element: $Name" }
    $value = @($Array)[$Index]
    if ($null -eq $value -or $value -is [bool] -or $value -is [string] -or $value -isnot [ValueType]) { throw "Invalid numeric element: $Name" }
    $number = [double]$value
    if (![double]::IsFinite($number) -or $number -ne [math]::Floor($number) -or $number -lt 0) { throw "Invalid numeric element: $Name" }
    return $number
}

function Assert-PluginListEvidence {
    # Independently check stage, dynamic step, pre/post-request ranges, real constructed rows, same instance and generation;
    # missing, stale frames, in-place targets and wrong types must all fail closed, and scrolling requests cannot pose as visible results.
    # Also bind source, private desktop, theme, platform, process tree and sampling time window, avoiding passing on list shape alone.
    # @author kongweiguang
    param($Report, $Observations, $Frames, $Samples, $ProcessTree, [string]$CurrentTheme, [string]$ExpectedDesktop, [string]$CandidatePath, [string]$CandidateSha256, [string]$ExpectedSidecarSha256, [string]$PluginCopyPath, [string]$PluginId)

    if ((Get-RequiredNumber $Report 'schemaVersion') -ne 3) { throw 'Plugin list report schema is invalid.' }
    if ((Get-RequiredString $Report 'theme') -cne $CurrentTheme) { throw 'Plugin list report theme does not match this run.' }
    if ((Get-RequiredString $Report 'mode') -cne 'private-desktop-native-list') { throw 'Plugin list report mode is invalid.' }
    if ((Get-RequiredNumber $Report 'totalRows') -ne 100000 -or (Get-RequiredNumber $Report 'continuousTargets') -ne 500 -or (Get-RequiredNumber $Report 'roundtripTargets') -ne 15) { throw 'Plugin list target counts are invalid.' }
    if (!(Get-RequiredBoolean $Report 'shutdownComplete') -or (Get-RequiredBoolean $Report 'physicalInputTested')) { throw 'Plugin list shutdown or input scope is invalid.' }
    if ((Get-RequiredString $Report 'rawFrames') -cne 'raw-frames.json' -or (Get-RequiredString $Report 'rowObservations') -cne 'row-observations.json') { throw 'Plugin list evidence file names are invalid.' }
    if ((Get-RequiredString $Report 'pluginDigestRule') -cne (Get-PluginDigestRule)) { throw 'Plugin list digest rule is not the shared length-prefixed file-tree rule.' }
    $meaning = Get-RequiredString $Report 'observationMeaning'
    if (!$meaning.Contains('not a frame count') -or !$meaning.Contains('physical display') -or !$meaning.Contains('sampled once at sampling start') -or !$meaning.Contains('not OS window visibility')) { throw 'Plugin list observation scope is not explicit.' }
    $inputMode = Get-RequiredString $Report 'inputMode'
    if ($inputMode -cne 'production VirtualListScrollHandle.scroll_to_item') { throw 'Plugin list input mode is invalid.' }

    # The source must bind this run's active external content tab and the real RPC plugin; host list fixture, other plugins or
    # active tab changes cannot pose as the same snapshot shape.
    $source = Get-RequiredObject $Report 'source'
    $contentId = Get-RequiredString $source 'contentId'
    $sourcePlugin = Get-RequiredString $source 'plugin'
    $sourceView = Get-RequiredString $source 'view'
    $sourceRuntime = Get-RequiredString $source 'runtime'
    if ($contentId -ceq 'acceptance.host-list' -or $sourcePlugin -ceq 'fixture.host-list' -or $sourceRuntime -cne 'sidecar' -or $sourcePlugin -ceq 'fixture.host-list') { throw 'Host-list fixture or non-sidecar runtime cannot satisfy the external plugin list gate.' }
    if ($contentId -cne 'test.list-performance/records' -or $sourcePlugin -cne 'test.list-performance' -or $sourceView -cne 'records' -or $sourceRuntime -cne 'sidecar') { throw 'Plugin list report source identity is invalid.' }
    if (!(Get-RequiredBoolean $source 'externalPlugin') -or !(Get-RequiredBoolean $source 'activeBindingVerified')) { throw 'Plugin list source is not a verified active external plugin content.' }
    $sourceTabId = Get-RequiredString $source 'tabId'
    if ((Get-RequiredString $source 'activeTabId') -cne $sourceTabId) { throw 'Plugin list source active tab is not the opened content tab.' }

    # Isolation and geometry evidence must come from actual runs; a hardware inventory is not a GPU pass.
    $metadata = Get-RequiredObject $Report 'metadata'
    $nativeIsolation = Get-RequiredObject $metadata 'nativeIsolation'
    if (!(Get-RequiredBoolean $nativeIsolation 'platformSupported')) { throw 'Plugin list native isolation platform is not supported.' }
    if (!(Get-RequiredBoolean $nativeIsolation 'isolationProven')) { throw 'Plugin list native isolation is not proven.' }
    # The private desktop name must be exactly the name created in this run; the input desktop must no longer be the same desktop.
    if ((Get-RequiredString $nativeIsolation 'uiThreadDesktopName') -ine $ExpectedDesktop) { throw 'Plugin list UI thread is not on this run private desktop.' }
    if ((Get-RequiredString $nativeIsolation 'inputDesktopName') -ieq $ExpectedDesktop) { throw 'Plugin list private desktop is still the input desktop.' }
    if ((Get-RequiredNumber $nativeIsolation 'processId') -ne (Get-RequiredNumber $Report 'processId')) { throw 'Plugin list native isolation process does not match the report process.' }
    # OS window visibility only represents the physical window state at sampling start; list content visible is checked separately in each observation.
    if (!(Get-RequiredBoolean $metadata 'visible')) { throw 'Plugin list window is not visible at sampling start.' }
    if ((Get-RequiredString $metadata 'visibleScope') -cne 'OS window visibility sampled once at sampling start; list.visible is renderer content visibility, not OS window visibility' -or (Get-RequiredString $metadata 'visibleSampledAt') -cne 'sampling-start') { throw 'Plugin list window visibility scope is not explicit.' }
    # active only records the window state at sampling start, not required to be true, and cannot claim the whole sampling window stayed focused.
    [void](Get-RequiredBoolean $metadata 'active')
    if ((Get-RequiredString $metadata 'activeScope') -cne 'OS window active state sampled once at sampling start in a private desktop; not proof the window remained focused or received user input') { throw 'Plugin list window active scope is not explicit.' }
    if ((Get-RequiredBoolean $metadata 'debugAssertions')) { throw 'Plugin list sampling must not run with debug assertions.' }
    if ((Get-RequiredString $metadata 'targetOs') -cne (Get-ListTargetOs) -or (Get-RequiredString $metadata 'targetArch') -cne (Get-ListTargetArch)) { throw 'Plugin list target OS or architecture does not match this run.' }
    [void](Get-RequiredString $metadata 'fontFamily')
    if ($null -eq $metadata.PSObject.Properties['viewport']) { throw 'Plugin list viewport metadata is missing.' }
    $viewport = @($metadata.PSObject.Properties['viewport'].Value)
    if ($viewport.Count -ne 2) { throw 'Plugin list viewport metadata is invalid.' }
    foreach ($coordinate in $viewport) {
        if ($null -eq $coordinate -or $coordinate -is [bool] -or $coordinate -is [string] -or $coordinate -isnot [ValueType] -or ![double]::IsFinite([double]$coordinate) -or [double]$coordinate -le 0) { throw 'Plugin list viewport metadata is invalid.' }
    }
    if ([double]$viewport[0] -lt 800 -or [double]$viewport[1] -lt 600) { throw 'Plugin list viewport is smaller than 800x600.' }
    if ((Get-RequiredFiniteNumber $metadata 'scaleFactor') -le 0 -or (Get-RequiredFiniteNumber $metadata 'fontSize') -le 0) { throw 'Plugin list DPI or font size metadata is invalid.' }
    # The actual UI dark value comes from the runtime Theme; light/dark must match the request, system only records the actual value,
    # because with system-following the host cannot guarantee a specific lightness without reading system appearance.
    $darkMode = Get-RequiredBoolean $metadata 'darkMode'
    if ((Get-RequiredString $metadata 'themeScope') -cne 'darkMode read from the live GPUI Theme at sampling start; system mode is not forced to a specific appearance') { throw 'Plugin list theme scope is not explicit.' }
    if ($CurrentTheme -ceq 'light' -and $darkMode) { throw 'Plugin list light theme run observed dark UI.' }
    if ($CurrentTheme -ceq 'dark' -and !$darkMode) { throw 'Plugin list dark theme run observed light UI.' }
    $fontSizeValue = Get-RequiredFiniteNumber $metadata 'fontSize'
    $minimumObservedSpan = [int][math]::Max(8, [math]::Floor(([double]$viewport[1] / ($fontSizeValue * 2.5)) / 2))

    # Wall-clock and monotonic clock lengths only cross-check sampling window completeness; they do not derive physical display times or frame rate.
    $started = Get-RequiredNumber $Report 'samplingStartedUnixMs'
    $finished = Get-RequiredNumber $Report 'samplingFinishedUnixMs'
    $elapsed = Get-RequiredNumber $Report 'samplingElapsedMs'
    if ($finished -le $started -or [math]::Abs(($finished - $started) - $elapsed) -gt 10) { throw 'Plugin list sampling interval is invalid.' }
    if ((Get-RequiredNumber $Report 'minimumObservedSpan') -ne $minimumObservedSpan) { throw 'Plugin list minimum observed span does not match viewport and font metadata.' }

    # Pagination counts prove target rows come from this run's new successful pages; clearing error text on success must not erase accumulated errors.
    $fetchWindow = Get-RequiredObject $Report 'fetchWindow'
    $fetchStart = Get-RequiredObject $fetchWindow 'start'
    $fetchEnd = Get-RequiredObject $fetchWindow 'end'
    $startSuccesses = Get-RequiredNumber $fetchStart 'successes'
    $endSuccesses = Get-RequiredNumber $fetchEnd 'successes'
    if ((Get-RequiredNumber $fetchStart 'errors') -ne 0 -or (Get-RequiredNumber $fetchEnd 'errors') -ne 0) { throw 'Plugin list observed pagination errors during sampling.' }
    if ($endSuccesses -le $startSuccesses -or $endSuccesses -le 0) { throw 'Plugin list sampling window did not add new successful fetches.' }
    if ((Get-RequiredNumber $fetchEnd 'requests') -lt $endSuccesses -or (Get-RequiredNumber $fetchStart 'requests') -lt $startSuccesses) { throw 'Plugin list fetch counters are inconsistent.' }

    $assertReady = {
        # Real failure states carry a Failed(...) diagnostic, which must be recognized by prefix and kept verbatim; plain not-ready is reported separately.
        # Even when the state is Ready, async errors on the renderer or collection must fail immediately and keep the original text.
        # @author kongweiguang
        param($List, [string]$Context)
        $status = Get-RequiredString $List 'status'
        if ($status -cne 'Ready') {
            if ($status.StartsWith('Failed', [StringComparison]::Ordinal)) { throw "Plugin list renderer entered $status for $Context." }
            throw "Plugin list renderer is not ready and visible: $Context."
        }
        if (!(Get-RequiredBoolean $List 'visible')) { throw "Plugin list renderer is not ready and visible: $Context." }
        $listError = $List.PSObject.Properties['error']
        if ($null -ne $listError -and $null -ne $listError.Value) {
            if ($listError.Value -isnot [string] -or [string]::IsNullOrWhiteSpace($listError.Value)) { throw "Plugin list renderer error is invalid for $Context." }
            throw "Plugin list renderer error for $Context`: $($listError.Value)"
        }
        if ((Get-RequiredString $List 'plugin') -cne 'test.list-performance' -or (Get-RequiredString $List 'view') -cne 'records' -or (Get-RequiredString $List 'runtime') -cne 'sidecar' -or !(Get-RequiredBoolean $List 'external')) { throw "Plugin list renderer source identity is invalid for $Context." }
    }

    $assertCollectionError = {
        # Pagination errors enter the snapshot gate; missing fields, non-strings or empty strings must not count as error-free.
        # The accumulated error count must stay zero even if a successful page cleared the visible text, and successes must not exceed requests.
        # @author kongweiguang
        param($Collection, [string]$Context)
        if ($null -eq $Collection.PSObject.Properties['error']) { throw "Plugin list collection error field is missing for $Context." }
        $requests = Get-RequiredNumber $Collection 'fetch_requests'
        $successes = Get-RequiredNumber $Collection 'fetch_successes'
        $errors = Get-RequiredNumber $Collection 'fetch_errors'
        if ($errors -ne 0) { throw "Plugin list collection recorded $errors pagination errors for $Context." }
        if ($successes -gt $requests) { throw "Plugin list collection success counter exceeds requests for $Context." }
        $collectionError = $Collection.PSObject.Properties['error'].Value
        if ($null -eq $collectionError) { return }
        if ($collectionError -isnot [string] -or [string]::IsNullOrWhiteSpace($collectionError)) { throw "Plugin list collection error is invalid for $Context." }
        throw "Plugin list collection error for $Context`: $collectionError"
    }

    # The first-screen range anchors the whole observation chain: it must start from the real row-0 range and must not be an empty range.
    $first = Get-RequiredObject $Report 'firstScreen'
    $firstList = Get-RequiredObject $first 'list'
    & $assertReady $firstList 'first screen'
    $firstCollection = Get-RequiredObject $firstList 'collection'
    & $assertCollectionError $firstCollection 'first screen'
    if ((Get-RequiredNumber $firstCollection 'total') -ne 100000) { throw 'Plugin list first screen collection is invalid.' }
    $firstStart = Get-RequiredNumber $firstCollection 'visible_start'
    $firstEnd = Get-RequiredNumber $firstCollection 'visible_end'
    if ($firstStart -gt 0 -or $firstEnd -le 0 -or $firstEnd -gt 100000) { throw 'Plugin list first screen visible range does not anchor row 0.' }
    $firstRows = Get-RequiredArray $firstCollection 'visible_rows'
    if (@($firstRows | Where-Object { (Get-RequiredNumber $_ 'index') -eq 0 -and (Get-RequiredString $_ 'key') -ceq 'record-0' }).Count -eq 0) { throw 'Plugin list first screen did not construct row 0.' }
    $instance = Get-RequiredString $firstList 'instance'
    $generation = Get-RequiredNumber $firstList 'generation'

    # Prewarm must be item-by-item real observations, not verbal target claims in the report; each also joins the range chain.
    $warmup = Get-RequiredArray $Report 'warmupTargets'
    if ($warmup.Count -ne 2 -or (Get-RequiredElementNumber $warmup 0 'warmupTargets[0]') -ne 50000 -or (Get-RequiredElementNumber $warmup 1 'warmupTargets[1]') -ne 20000) { throw 'Plugin list warmup targets are invalid.' }
    $warmupObservations = Get-RequiredArray $Report 'warmupObservations'
    if ($warmupObservations.Count -ne $warmup.Count) { throw 'Plugin list warmup observations are incomplete.' }
    $previousStart = $firstStart
    $previousEnd = $firstEnd
    for ($i = 0; $i -lt $warmupObservations.Count; $i++) {
        $warmupObservation = $warmupObservations[$i]
        $warmupTarget = Get-RequiredElementNumber $warmup $i "warmupTargets[$i]"
        if ((Get-RequiredString $warmupObservation 'phase') -cne 'warmup' -or (Get-RequiredNumber $warmupObservation 'step') -ne $i) { throw 'Plugin list warmup observation phase or step is invalid.' }
        if ((Get-RequiredString $warmupObservation 'inputMode') -cne 'production VirtualListScrollHandle.scroll_to_item') { throw 'Plugin list warmup input mode is invalid.' }
        $warmupIndex = Get-RequiredNumber $warmupObservation 'index'
        if ($warmupIndex -ne $warmupTarget) { throw 'Plugin list warmup observation target does not match warmupTargets.' }
        $warmupBaselineStart = Get-RequiredNumber $warmupObservation 'baselineVisibleStart'
        $warmupBaselineEnd = Get-RequiredNumber $warmupObservation 'baselineVisibleEnd'
        if ($warmupBaselineStart -ne $previousStart -or $warmupBaselineEnd -ne $previousEnd) { throw 'Plugin list warmup baseline is not the visible range observed by the previous step.' }
        if ($warmupBaselineEnd -le $warmupBaselineStart -or $warmupBaselineEnd -gt 100000) { throw 'Plugin list warmup baseline visible range is invalid.' }
        if ($warmupIndex -ge $warmupBaselineStart -and $warmupIndex -lt $warmupBaselineEnd) { throw 'Plugin list warmup target was already visible before the scroll request.' }
        $warmupList = Get-RequiredObject $warmupObservation 'list'
        & $assertReady $warmupList 'warmup'
        if ((Get-RequiredString $warmupList 'instance') -cne $instance -or (Get-RequiredNumber $warmupList 'generation') -ne $generation) { throw 'Plugin list warmup observation is not from the same open instance and generation.' }
        $warmupCollection = Get-RequiredObject $warmupList 'collection'
        & $assertCollectionError $warmupCollection 'warmup'
        if ((Get-RequiredNumber $warmupCollection 'total') -ne 100000) { throw 'Plugin list warmup collection identity is invalid.' }
        $warmupVisibleStart = Get-RequiredNumber $warmupCollection 'visible_start'
        $warmupVisibleEnd = Get-RequiredNumber $warmupCollection 'visible_end'
        if ($warmupVisibleEnd -le $warmupVisibleStart -or $warmupVisibleEnd -gt 100000) { throw 'Plugin list warmup observed visible range is invalid.' }
        if ((Get-RequiredNumber $warmupObservation 'visibleStart') -ne $warmupVisibleStart -or (Get-RequiredNumber $warmupObservation 'visibleEnd') -ne $warmupVisibleEnd) { throw 'Plugin list warmup recorded range does not match the renderer snapshot.' }
        if ($warmupVisibleStart -eq $warmupBaselineStart -and $warmupVisibleEnd -eq $warmupBaselineEnd) { throw 'Plugin list warmup target was observed without a new visible range after the scroll request.' }
        if ($warmupIndex -lt $warmupVisibleStart -or $warmupIndex -ge $warmupVisibleEnd) { throw 'Plugin list warmup observed visible range does not contain the target row.' }
        $warmupRows = Get-RequiredArray $warmupCollection 'visible_rows'
        if (@($warmupRows | Where-Object { (Get-RequiredNumber $_ 'index') -eq $warmupIndex -and (Get-RequiredString $_ 'key') -ceq "record-$warmupIndex" }).Count -eq 0) { throw 'Plugin list warmup target business row was not constructed in the observed range.' }
        $previousStart = $warmupVisibleStart
        $previousEnd = $warmupVisibleEnd
    }

    $rows = @($Observations)
    if ($rows.Count -ne 515) { throw 'Plugin list business row observations are incomplete.' }
    $expectedRoundtrip = @(0,49999,99999,49999,0,49999,0,99999,0,49999,0,99999,49999,0,49999)
    $previousTarget = 20000
    $previousObserved = 0
    for ($i = 0; $i -lt $rows.Count; $i++) {
        $observation = $rows[$i]
        $expectedPhase = if ($i -lt 500) { 'continuous' } else { 'roundtrip' }
        if ((Get-RequiredString $observation 'phase') -cne $expectedPhase) { throw 'Plugin list observation phase is invalid.' }
        $expectedStep = if ($i -lt 500) { $i } else { $i - 500 }
        if ((Get-RequiredNumber $observation 'step') -ne $expectedStep) { throw 'Plugin list observation step is invalid.' }
        if ((Get-RequiredString $observation 'inputMode') -cne 'production VirtualListScrollHandle.scroll_to_item') { throw 'Plugin list observation input mode is invalid.' }
        $index = Get-RequiredNumber $observation 'index'
        $baselineStart = Get-RequiredNumber $observation 'baselineVisibleStart'
        $baselineEnd = Get-RequiredNumber $observation 'baselineVisibleEnd'
        # The pre-request range of step i must equal the actually observed range of step i-1; the first step inherits the prewarm end range, and the first screen anchors the whole chain.
        if ($baselineStart -ne $previousStart -or $baselineEnd -ne $previousEnd) { throw 'Plugin list observation baseline is not the visible range observed by the previous step.' }
        if ($baselineEnd -le $baselineStart -or $baselineEnd -gt 100000) { throw 'Plugin list baseline visible range is invalid.' }
        if ($i -lt 500) {
            # Explainable dynamic step for the continuous stage: target = visible end before request + current visible span, at least one full page ahead.
            $span = $baselineEnd - $baselineStart
            $expected = $baselineEnd + $span
            if ($index -ne $expected -or $index -le $previousTarget -or $index -ge 100000) { throw 'Plugin list continuous target does not follow the declared one-page forward step.' }
        } else {
            if ($index -ne $expectedRoundtrip[$i - 500] -or $index -eq $previousTarget) { throw 'Plugin list roundtrip target sequence is invalid.' }
        }
        if ($index -ge $baselineStart -and $index -lt $baselineEnd) { throw 'Plugin list target was already visible before the scroll request.' }
        $requested = Get-RequiredNumber $observation 'requestedNs'
        $observed = Get-RequiredNumber $observation 'observedNs'
        if ($requested -lt $previousObserved -or $observed -lt $requested -or $observed -gt ($elapsed + 1) * 1000000) { throw 'Plugin list observation timing or order is invalid.' }
        $previousObserved = $observed
        $list = Get-RequiredObject $observation 'list'
        & $assertReady $list 'observation'
        if ((Get-RequiredString $list 'instance') -cne $instance -or (Get-RequiredNumber $list 'generation') -ne $generation) { throw 'Plugin list observation is not from the same open instance and generation.' }
        $collection = Get-RequiredObject $list 'collection'
        & $assertCollectionError $collection 'observation'
        if ((Get-RequiredNumber $collection 'total') -ne 100000) { throw 'Plugin list collection identity is invalid.' }
        $visibleStart = Get-RequiredNumber $collection 'visible_start'
        $visibleEnd = Get-RequiredNumber $collection 'visible_end'
        if ($visibleEnd -le $visibleStart -or $visibleEnd -gt 100000) { throw 'Plugin list observed visible range is invalid.' }
        if ((Get-RequiredNumber $observation 'visibleStart') -ne $visibleStart -or (Get-RequiredNumber $observation 'visibleEnd') -ne $visibleEnd) { throw 'Plugin list recorded range does not match the renderer snapshot.' }
        if ($visibleStart -eq $baselineStart -and $visibleEnd -eq $baselineEnd) { throw 'Plugin list target was observed without a new visible range after the scroll request.' }
        # Both continuous and round-trip stages require a full viewport span; a two-row fragment cannot prove the target page.
        $observedSpan = $visibleEnd - $visibleStart
        if ($observedSpan -lt $minimumObservedSpan) { throw 'Plugin list observation span is smaller than the viewport-derived minimum.' }
        if ($i -lt 500) {
            # The continuous stage only accepts real forward movement: returning to the pre-request range or row 0, lagging the target by more than two rows,
            # or a span difference over two rows are not the same page advance, even if the target row happens to fall in the new range.
            $baselineSpan = $baselineEnd - $baselineStart
            if ($visibleStart -lt $baselineEnd) { throw 'Plugin list continuous observation did not advance past the baseline range.' }
            # The target may fall within one page after the new viewport start; only require the start to pass the pre-request range and the target to be in the new range.
            if ([math]::Abs($observedSpan - $baselineSpan) -gt 2) { throw 'Plugin list continuous observation span drifted from the baseline range.' }
        }
        if ($index -lt $visibleStart -or $index -ge $visibleEnd) { throw 'Plugin list observed visible range does not contain the target row.' }
        $visibleRows = Get-RequiredArray $collection 'visible_rows'
        if (@($visibleRows | Where-Object { (Get-RequiredNumber $_ 'index') -eq $index -and (Get-RequiredString $_ 'key') -ceq "record-$index" }).Count -eq 0) { throw 'Plugin list target business row was not constructed in the observed range.' }
        $previousStart = $visibleStart
        $previousEnd = $visibleEnd
        $previousTarget = $index
    }

    # Raw frames only prove real draw/present samples exist; they do not claim fixed frame counts, system composition or physical display pass.
    $frameRows = @($Frames)
    if ($frameRows.Count -lt 1) { throw 'Plugin list raw frames are missing.' }
    $draw = 0
    $present = 0
    $drawFirst = 0; $drawSecond = 0; $presentFirst = 0; $presentSecond = 0
    $halfLimit = ($elapsed * 1000000) / 2
    foreach ($frame in $frameRows) {
        $kind = Get-RequiredString $frame 'kind'
        $frameStart = Get-RequiredNumber $frame 'startNs'
        $frameEnd = Get-RequiredNumber $frame 'endNs'
        if ($frameEnd -lt $frameStart) { throw 'Plugin list raw frame timestamps are invalid.' }
        if ($frameStart -gt ($elapsed + 1) * 1000000 -or $frameEnd -gt ($elapsed + 1) * 1000000) { throw 'Plugin list raw frame falls outside the sampling window.' }
        $firstHalf = $frameStart -lt $halfLimit
        if ($kind -ceq 'draw') { $draw++; if ($firstHalf) { $drawFirst++ } else { $drawSecond++ } } elseif ($kind -ceq 'present') { $present++; if ($firstHalf) { $presentFirst++ } else { $presentSecond++ } } else { throw 'Plugin list raw frame kind is invalid.' }
    }
    # Align with the Rust-driven MIN_FRAME_SAMPLES=100; each of the two halves needs 50 draw/present samples.
    if ($draw -lt 100 -or $present -lt 100) { throw 'Plugin list has fewer than one hundred real draw and present samples.' }
    if ($drawFirst -lt 50 -or $drawSecond -lt 50 -or $presentFirst -lt 50 -or $presentSecond -lt 50) { throw 'Plugin list draw or present samples are missing from one half of the sampling window.' }
    if ($null -eq $Samples -or @($Samples).Count -lt 2) { throw 'Plugin list process samples are incomplete.' }
    # Process tree evidence binds the real desktop and this run's Sidecar; missing processes, images outside the read-only copy or digest mismatches cannot pass.
    if ([string]::IsNullOrWhiteSpace($CandidatePath) -or [string]::IsNullOrWhiteSpace($CandidateSha256)) { throw 'Plugin list candidate identity is missing.' }
    $processEvidence = Assert-PluginListProcessTree $ProcessTree $CandidatePath $CandidateSha256 ([int](Get-RequiredNumber $Report 'processId')) $ExpectedSidecarSha256 $PluginCopyPath $PluginId

    return [pscustomobject]@{
        Observations = $rows.Count
        Continuous = 500
        Roundtrip = 15
        Instance = $instance
        Generation = $generation
        ContentId = $contentId
        SourcePlugin = $sourcePlugin
        SourceView = $sourceView
        SourceRuntime = $sourceRuntime
        SourceTabId = $sourceTabId
        ProcessTree = $processEvidence
        ActiveAtSamplingStart = (Get-RequiredBoolean $metadata 'active')
        DarkMode = $darkMode
        MinimumObservedSpan = $minimumObservedSpan
        FetchWindow = $fetchWindow
        TargetSequence = (($rows | ForEach-Object { "$($_.phase):$($_.index)" }) -join ',')
        StartedUnixMs = $started
        FinishedUnixMs = $finished
        ElapsedMs = $elapsed
        DrawFrames = $draw
        PresentFrames = $present
        PhysicalDisplayMeasured = $false
        FrameCountClaimed = $false
    }
}

$executable=(Resolve-Path -LiteralPath $ExecutablePath).Path
$repositoryRoot=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
if(-not $PluginPath){$PluginPath=Join-Path $repositoryRoot 'tests/fixtures/plugins/list-performance'}
$plugin=(Resolve-Path -LiteralPath $PluginPath).Path
if(-not $PluginCliPath){$PluginCliPath=Join-Path (Split-Path $executable) 'kerminal-plugin.exe'}
if(Test-Path -LiteralPath (Join-Path $plugin 'Cargo.toml') -PathType Leaf){
    # The source fixture must first be built with the same CLI; the host only loads verified packages and cannot run main.rs directly.
    $cli=(Resolve-Path -LiteralPath $PluginCliPath).Path
    & $cli build --project $plugin --platform windows-x86_64
    if($LASTEXITCODE -ne 0){throw 'Plugin list fixture build failed.'}
    $plugin=(Resolve-Path -LiteralPath (Join-Path $plugin '.kerminal/build')).Path
}
$base=[IO.Path]::GetFullPath($OutputDirectory)
if(Test-Path -LiteralPath $base){throw 'The output root must not exist.'}
[void][IO.Directory]::CreateDirectory($base)
$candidate=(Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash.ToLowerInvariant()
if(-not [string]::IsNullOrWhiteSpace($ExpectedSidecarSha256)){
    $ExpectedSidecarSha256=$ExpectedSidecarSha256.ToLowerInvariant()
    if($ExpectedSidecarSha256 -notmatch '^[0-9a-f]{64}$'){throw 'ExpectedSidecarSha256 must be a lowercase or uppercase SHA256 hex digest.'}
}
$copyDigest=$null
Get-ListHardwareMetadata | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $base 'hardware.json') -Encoding utf8
$previous=[Environment]::GetEnvironmentVariable('KERMINAL_PLUGIN_LIST_DEV_PLUGIN','Process')
$previousTheme=[Environment]::GetEnvironmentVariable('KERMINAL_ACCEPTANCE_THEME','Process')
$process=$null
$receipts=@()
$primaryFailure=$null
try {
    [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_LIST_DEV_PLUGIN',$plugin,'Process')
    Initialize-PluginListLauncher
    foreach($currentTheme in $(if($Theme -ceq 'all'){@('light','dark','system')}else{@($Theme)})) {
        $output=Join-Path $base $currentTheme
        [Environment]::SetEnvironmentVariable('KERMINAL_ACCEPTANCE_THEME',$currentTheme,'Process')
        $desktop='KerminalRail-settings-'+[Guid]::NewGuid().ToString('N')
        $process=[Kerminal.PluginListPerformance.NativeDesktopLauncher]::Start($executable,$repositoryRoot,$output,(Join-Path $base "$currentTheme.stdout.log"),(Join-Path $base "$currentTheme.stderr.log"),$desktop,1024,720)
        $samples=[Collections.Generic.List[object]]::new()
        # Process tree sampling is independent of memory sampling and runs at a lower rate; the host's short-lived restarts are still caught by any valid sample.
        $treeSamples=[Collections.Generic.List[object]]::new()
        $imageHashes=@{}
        $nextTreeAt=0
        $timer=[Diagnostics.Stopwatch]::StartNew()
        $deadline=[DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
        while(-not $process.WaitForExit(100)) {
            if([DateTime]::UtcNow -ge $deadline){throw 'Native list sampling timed out.'}
            $sample=Get-ListProcessSample -OwnedProcessId $process.ProcessId -ElapsedMilliseconds $timer.ElapsedMilliseconds
            if($null -ne $sample){$samples.Add($sample)}
            if($timer.ElapsedMilliseconds -ge $nextTreeAt){
                $treeSamples.Add((Get-ListProcessTreeSample -RootProcessId $process.ProcessId -ElapsedMilliseconds $timer.ElapsedMilliseconds -ImageHashes $imageHashes))
                $nextTreeAt=$timer.ElapsedMilliseconds+500
            }
        }
        $samples | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $base "$currentTheme.memory-samples.json") -Encoding utf8
        $treeSamples | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $base "$currentTheme.process-tree.json") -Encoding utf8
        $exitCode=$process.GetExitCode()
        if($exitCode -ne 0){
            $stderrPath=Join-Path $base "$currentTheme.stderr.log"
            $stderr=$(if(Test-Path -LiteralPath $stderrPath){(Get-Content -LiteralPath $stderrPath -Tail 20) -join "`n"}else{'stderr log unavailable'})
            throw "Native list sampling failed: $currentTheme; exitCode=$exitCode; stderr=$stderrPath`n$stderr"
        }
        $report=Get-Content -LiteralPath (Join-Path $output 'report.json') -Raw | ConvertFrom-Json
        $frames=@(Get-Content -LiteralPath (Join-Path $output 'raw-frames.json') -Raw | ConvertFrom-Json)
        $rows=@(Get-Content -LiteralPath (Join-Path $output 'row-observations.json') -Raw | ConvertFrom-Json)
        # Complete all evidence checks while the candidate can still be reclaimed; any ambiguity goes to the unified cleanup in finally.
        $copyPath=[IO.Path]::GetFullPath((Join-Path $output 'plugin'))
        # The host actually reads the read-only copy inside the output root; both digest and path are recomputed by the same function from that copy.
        $summary=Assert-PluginListEvidence $report $rows $frames $samples $treeSamples $currentTheme $desktop $executable $candidate $ExpectedSidecarSha256 $copyPath 'test.list-performance'
        $copyEvidence=Assert-PluginListPluginCopy $report $output $plugin
        $copyDigest=$copyEvidence.Digest
        if((Get-RequiredNumber $report 'processId') -ne $process.ProcessId -or (Get-RequiredString $report 'candidateSha256') -cne $candidate){throw 'Native list candidate or process identity mismatch.'}
        $deadline=[DateTime]::UtcNow.AddSeconds(10)
        while($process.GetJobSnapshot().ActiveProcesses -gt 0 -and [DateTime]::UtcNow -lt $deadline){Start-Sleep -Milliseconds 100}
        $job=$process.GetJobSnapshot()
        if($job.ActiveProcesses -ne 0){throw 'Native list sampling left running descendants.'}
        $processId=$process.ProcessId
        # On Dispose failure keep $process so finally can keep reclaiming; on success clear the reference first, avoiding a second query on a released handle in finally.
        $owned=$process
        $owned.Dispose()
        $process=$null
        if(-not $owned.DesktopClosed){throw 'The private desktop did not close.'}
        $receipts+=[pscustomobject]@{Theme=$currentTheme;ProcessId=$processId;Report="$currentTheme/report.json";MemorySamples="$currentTheme/memory-samples.json";ProcessTree="$currentTheme.process-tree.json";Observations=$summary.Observations;TargetSequence=$summary.TargetSequence;Instance=$summary.Instance;Generation=$summary.Generation;ContentId=$summary.ContentId;SourcePlugin=$summary.SourcePlugin;SourceView=$summary.SourceView;SourceRuntime=$summary.SourceRuntime;SourceTabId=$summary.SourceTabId;PluginCopyPath=$copyEvidence.CopyPath;PluginSha256=$copyDigest;ExpectedSidecarSha256=$ExpectedSidecarSha256;CandidateImagePath=$summary.ProcessTree.RootImagePath;CandidateImageSha256=$summary.ProcessTree.RootImageSha256;SidecarProcesses=$summary.ProcessTree.SidecarProcesses;ProcessTreeSha256=$summary.ProcessTree.ProcessTreeSha256;ProcessTreeSamples=$summary.ProcessTree.SampleCount;ActiveAtSamplingStart=$summary.ActiveAtSamplingStart;DarkMode=$summary.DarkMode;MinimumObservedSpan=$summary.MinimumObservedSpan;FetchWindow=$summary.FetchWindow;ContinuousStepRule=(Get-RequiredString $report 'continuousStepRule');NormalExitJob=$job;DesktopHandleClosed=$true}
    }
    if((Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash.ToLowerInvariant() -cne $candidate){throw 'Candidate changed during sampling.'}
    [pscustomobject]@{SchemaVersion=3;CandidateSha256=$candidate;PluginSha256=$copyDigest;PluginDigestRule=(Get-PluginDigestRule);Runs=$receipts;Mode='private-desktop-native-list';PhysicalInputTested=$false;DisplayLatencyMeasured=$false;FrameCountClaimed=$false;PhysicalDisplayMeasured=$false;EvidenceScope='production native renderer row construction and visible-range changes; active state sampled once at start; not system compositing, physical display, focus continuity or input-to-display latency';MemoryScope='candidate desktop process; excludes child process memory';Hardware='hardware.json';PluginCopyScope='each run executes the immutable copy under its output root and the runner recomputes the same full-file digest'}| ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $base 'acceptance-report.json') -Encoding utf8
} catch {
    # The original failure must be saved first; cleanup diagnostics in finally must not overwrite it as a cleanup failure.
    $primaryFailure=$_
} finally {
    # Cleanup failures are only aggregated as additional diagnostics and later steps still run; environment variable restoration always executes.
    $cleanupErrors=Complete-OwnedProcessCleanup $process
    try { [Environment]::SetEnvironmentVariable('KERMINAL_PLUGIN_LIST_DEV_PLUGIN',$previous,'Process') } catch { $cleanupErrors.Add("Restore KERMINAL_PLUGIN_LIST_DEV_PLUGIN failed: $($_.Exception.Message)") }
    try { [Environment]::SetEnvironmentVariable('KERMINAL_ACCEPTANCE_THEME',$previousTheme,'Process') } catch { $cleanupErrors.Add("Restore KERMINAL_ACCEPTANCE_THEME failed: $($_.Exception.Message)") }
    $failure=Get-CleanupFailureMessage $primaryFailure $cleanupErrors
    if($null -ne $failure){throw $failure}
}
