# Only verifies the list acceptance's pure evidence gates, starting no candidate process and writing no user directory.
# @author kongweiguang
#Requires -Version 7.0
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-True {
    # Use explicit boolean assertions, avoiding nulls or wrong types counting as success.
    # @author kongweiguang
    param([bool]$Value, [string]$Message)
    if (!$Value) { throw $Message }
}

function Assert-Throws {
    # Also check the failure reason, preventing other exceptions from accidentally covering the target gate.
    # @author kongweiguang
    param([scriptblock]$Action, [string]$Expected)
    $failure = $null
    try { & $Action } catch { $failure = $_.Exception.Message }
    Assert-True ($null -ne $failure -and $failure.Contains($Expected)) "Expected '$Expected'; actual: $failure"
}

class FailingCleanupProcess {
    # Simulate Job query, wait and Dispose all failing, verifying cleanup continues and aggregates subsequent errors.
    # @author kongweiguang
    [int] $SnapshotCalls = 0
    [int] $DisposeAttempts = 0
    [bool] $Terminated = $false
    [object] GetJobSnapshot() {
        $this.SnapshotCalls++
        throw 'snapshot unavailable'
    }
    [void] TerminateJob([int] $Code) {
        $this.Terminated = $true
    }
    [bool] WaitForExit([int] $Milliseconds) {
        throw 'wait unavailable'
    }
    [void] Dispose() {
        $this.DisposeAttempts++
        throw 'dispose unavailable'
    }
}

$tokens = $null
$errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'plugin-list-performance.ps1'), [ref]$tokens, [ref]$errors)
Assert-True ($errors.Count -eq 0) "Acceptance script syntax errors: $($errors -join '; ')"
foreach ($name in @('Get-RequiredNumber', 'Get-RequiredBoolean', 'Get-RequiredFiniteNumber', 'Get-RequiredString', 'Get-RequiredObject', 'Get-RequiredArray', 'Get-RequiredElementNumber', 'Get-PluginDigestRule', 'ConvertTo-UInt64LittleEndian', 'Compare-Utf8Ordinal', 'Get-PluginContentDigest', 'Complete-OwnedProcessCleanup', 'Get-CleanupFailureMessage', 'Get-ListTargetOs', 'Get-ListTargetArch', 'ConvertTo-NormalListPath', 'Assert-PluginListPluginCopy', 'Assert-PluginListProcessTree', 'Assert-PluginListEvidence')) {
    $matches = @($ast.FindAll({ param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $name }, $true))
    Assert-True ($matches.Count -eq 1) "Expected one production function: $name"
    . ([scriptblock]::Create($matches[0].Extent.Text))
}

# Synthetic process trees need real files to verify image paths and SHA; only temp files are created, no processes started.
$script:CandidateRoot = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-list-process-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($script:CandidateRoot)
$script:CandidatePath = Join-Path $script:CandidateRoot 'kerminal-desktop.exe'
$script:PluginCopyPath = Join-Path $script:CandidateRoot 'output/plugin'
[void][IO.Directory]::CreateDirectory((Join-Path $script:PluginCopyPath 'bin'))
$script:SidecarPath = Join-Path $script:PluginCopyPath 'bin/sidecar.exe'
[IO.File]::WriteAllText($script:CandidatePath, 'synthetic desktop image')
[IO.File]::WriteAllText($script:SidecarPath, 'synthetic plugin sidecar image')
$script:CandidateSha256 = (Get-FileHash -LiteralPath $script:CandidatePath -Algorithm SHA256).Hash.ToLowerInvariant()
$script:SidecarSha256 = (Get-FileHash -LiteralPath $script:SidecarPath -Algorithm SHA256).Hash.ToLowerInvariant()
$script:DesktopName = 'KerminalRail-settings-test'
$script:TestTheme = 'light'
$script:InputMode = 'production VirtualListScrollHandle.scroll_to_item'
$script:PluginId = 'test.list-performance'
$script:ExpectedSidecarSha256 = $script:SidecarSha256
$script:ImmutableMode = 'all acceptance-copy files set read-only before startup; full-tree digest recomputed after sampling'
$script:ThemeScope = 'darkMode read from the live GPUI Theme at sampling start; system mode is not forced to a specific appearance'
$script:Source = [pscustomobject]@{
    tabId = 'fixture-tab'; activeTabId = 'fixture-tab'; contentId = 'test.list-performance/records'
    plugin = 'test.list-performance'; view = 'records'; runtime = 'sidecar'
    externalPlugin = $true; activeBindingVerified = $true
}

function New-ListCollection {
    # The collection error field must exist and be null; missing is handled as fail-closed by the gate.
    # @author kongweiguang
    param($Total, $Start, $End, $Rows, $Requests = 2, $Successes = 1, $Errors = 0)
    return [pscustomobject]@{
        total = $Total; visible_start = $Start; visible_end = $End; visible_rows = @($Rows); error = $null
        fetch_requests = $Requests; fetch_successes = $Successes; fetch_errors = $Errors
    }
}

function New-ListSnapshot {
    # Each list snapshot carries a fixed external plugin source and an overridable renderer error, so positive and negative cases share a shape.
    # @author kongweiguang
    param($Collection, $ErrorMessage = $null)
    return [pscustomobject]@{
        instance = 'fixture-instance'; generation = 1; status = 'Ready'; visible = $true
        error = $ErrorMessage; plugin = 'test.list-performance'; view = 'records'; runtime = 'sidecar'; external = $true
        collection = $Collection
    }
}

function New-ListProcessTree {
    # The default sample includes the candidate desktop and the Sidecar in this run's plugin copy; negative cases can drop the process or replace the copy path/digest.
    # @author kongweiguang
    param([bool]$IncludeSidecar = $true, [string]$SidecarPath = $script:SidecarPath, [string]$SidecarSha256 = $script:SidecarSha256, [int]$RootProcessId = 100)
    $processes = @([pscustomobject]@{ pid = $RootProcessId; parentPid = 1; name = 'kerminal-desktop.exe'; executablePath = $script:CandidatePath; imageSha256 = $script:CandidateSha256; created = $null })
    if ($IncludeSidecar) {
        $processes += [pscustomobject]@{ pid = $RootProcessId + 1; parentPid = $RootProcessId; name = 'sidecar.exe'; executablePath = $SidecarPath; imageSha256 = $SidecarSha256; created = $null }
    }
    return @([pscustomobject]@{ elapsedMs = 100; unixMs = 1000000; processes = $processes })
}

function New-ListFixture {
    # Build synthetic data shaped like the Rust observations; only pure gates are covered, with no claim of real windows or performance results.
    # @author kongweiguang
    $firstList = New-ListSnapshot (New-ListCollection 100000 0 40 @([pscustomobject]@{ index = 0; key = 'record-0' }))
    $firstScreen = [pscustomobject]@{ workspaceReady = $true; settingsReady = $true; list = $firstList }
    $warmupObservations = @(
        [pscustomobject]@{
            phase = 'warmup'; step = 0; index = 50000; inputMode = $script:InputMode
            baselineVisibleStart = 0; baselineVisibleEnd = 40
            visibleStart = 50000; visibleEnd = 50040
            list = New-ListSnapshot (New-ListCollection 100000 50000 50040 @([pscustomobject]@{ index = 50000; key = 'record-50000' }))
        },
        [pscustomobject]@{
            phase = 'warmup'; step = 1; index = 20000; inputMode = $script:InputMode
            baselineVisibleStart = 50000; baselineVisibleEnd = 50040
            visibleStart = 19980; visibleEnd = 20020
            list = New-ListSnapshot (New-ListCollection 100000 19980 20020 @([pscustomobject]@{ index = 20000; key = 'record-20000' }))
        }
    )
    $observations = [Collections.Generic.List[object]]::new()
    $baselineStart = 19980.0
    $baselineEnd = 20020.0
    $requested = 0.0
    for ($i = 0; $i -lt 500; $i++) {
        $span = $baselineEnd - $baselineStart
        $target = $baselineEnd + $span
        $visibleStart = $target
        $visibleEnd = $target + 40
        $requestedNs = $requested
        $observedNs = $requested + 500000
        $observations.Add([pscustomobject]@{
                phase = 'continuous'; step = $i; index = $target; inputMode = $script:InputMode
                baselineVisibleStart = $baselineStart; baselineVisibleEnd = $baselineEnd
                visibleStart = $visibleStart; visibleEnd = $visibleEnd
                requestedNs = $requestedNs; observedNs = $observedNs
                list = New-ListSnapshot (New-ListCollection 100000 $visibleStart $visibleEnd @([pscustomobject]@{ index = $target; key = "record-$target" }))
            })
        $baselineStart = $visibleStart
        $baselineEnd = $visibleEnd
        $requested += 1000000
    }
    $expectedRoundtrip = @(0, 49999, 99999, 49999, 0, 49999, 0, 99999, 0, 49999, 0, 99999, 49999, 0, 49999)
    for ($i = 0; $i -lt $expectedRoundtrip.Count; $i++) {
        $target = $expectedRoundtrip[$i]
        $visibleStart = [math]::Max(0, $target - 20)
        $visibleEnd = [math]::Min(100000, $target + 20)
        $requestedNs = $requested
        $observedNs = $requested + 500000
        $observations.Add([pscustomobject]@{
                phase = 'roundtrip'; step = $i; index = $target; inputMode = $script:InputMode
                baselineVisibleStart = $baselineStart; baselineVisibleEnd = $baselineEnd
                visibleStart = $visibleStart; visibleEnd = $visibleEnd
                requestedNs = $requestedNs; observedNs = $observedNs
                list = New-ListSnapshot (New-ListCollection 100000 $visibleStart $visibleEnd @([pscustomobject]@{ index = $target; key = "record-$target" }))
            })
        $baselineStart = $visibleStart
        $baselineEnd = $visibleEnd
        $requested += 1000000
    }
    $report = [pscustomobject]@{
        schemaVersion = 3; mode = 'private-desktop-native-list'; totalRows = 100000
        continuousTargets = 500; roundtripTargets = 15; theme = $script:TestTheme; processId = 100
        minimumObservedSpan = 9
        fetchWindow = [pscustomobject]@{
            start = [pscustomobject]@{ requests = 1; successes = 1; errors = 0 }
            end = [pscustomobject]@{ requests = 520; successes = 516; errors = 0 }
        }
        shutdownComplete = $true; physicalInputTested = $false; inputMode = $script:InputMode
        rawFrames = 'raw-frames.json'; rowObservations = 'row-observations.json'
        pluginDigestRule = (Get-PluginDigestRule)
        observationMeaning = 'Each target row was constructed in a visible range that changed; OS window visibility was sampled once at sampling start and list.visible is renderer content visibility, not OS window visibility; this is not a frame count, system compositing proof, physical display timing, or input-to-display latency.'
        samplingStartedUnixMs = 1000000; samplingFinishedUnixMs = 1060000; samplingElapsedMs = 60000
        warmupTargets = @(50000, 20000); warmupObservations = $warmupObservations; firstScreen = $firstScreen
        source = [pscustomobject]@{
            tabId = 'fixture-tab'; activeTabId = 'fixture-tab'; contentId = 'test.list-performance/records'
            plugin = 'test.list-performance'; view = 'records'; runtime = 'sidecar'
            externalPlugin = $true; activeBindingVerified = $true
        }
        metadata = [pscustomobject]@{
            viewport = @(1024, 720); scaleFactor = 1.25; fontFamily = 'Test'; fontSize = 14.5
            visible = $true; active = $true; debugAssertions = $false
            darkMode = $false; themeScope = $script:ThemeScope
            targetOs = (Get-ListTargetOs); targetArch = (Get-ListTargetArch)
            visibleScope = 'OS window visibility sampled once at sampling start; list.visible is renderer content visibility, not OS window visibility'
            visibleSampledAt = 'sampling-start'
            activeScope = 'OS window active state sampled once at sampling start in a private desktop; not proof the window remained focused or received user input'
            nativeIsolation = [pscustomobject]@{ platformSupported = $true; isolationProven = $true; uiThreadDesktopName = $script:DesktopName; inputDesktopName = 'Default'; processId = 100 }
        }
    }
    $frames = @()
    $halfNs = 60000 * 1000000 / 2
    for ($i = 0; $i -lt 60; $i++) {
        $first = $i * 100000000
        $second = $halfNs + $i * 100000000
        $frames += [pscustomobject]@{ kind = 'draw'; startNs = $first; endNs = $first + 100 }
        $frames += [pscustomobject]@{ kind = 'present'; startNs = $first + 50; endNs = $first + 150 }
        $frames += [pscustomobject]@{ kind = 'draw'; startNs = $second; endNs = $second + 100 }
        $frames += [pscustomobject]@{ kind = 'present'; startNs = $second + 50; endNs = $second + 150 }
    }
    $samples = @(
        [pscustomobject]@{ elapsedMs = 100; workingSetBytes = 1; privateBytes = 1 },
        [pscustomobject]@{ elapsedMs = 200; workingSetBytes = 2; privateBytes = 2 }
    )
    return [pscustomobject]@{ Report = $report; Observations = $observations; Frames = $frames; Samples = $samples; ProcessTree = (New-ListProcessTree) }
}

function Assert-ListFixture {
    # Provide this run's theme, desktop, candidate path and digest uniformly; negative cases only change fixture fields.
    # @author kongweiguang
    param($Fixture, [string]$Theme = $script:TestTheme)
    return Assert-PluginListEvidence $Fixture.Report $Fixture.Observations $Fixture.Frames $Fixture.Samples $Fixture.ProcessTree $Theme $script:DesktopName $script:CandidatePath $script:CandidateSha256 $script:ExpectedSidecarSha256 $script:PluginCopyPath $script:PluginId
}

$valid = New-ListFixture
$summary = Assert-ListFixture $valid
Assert-True ($summary.Observations -eq 515 -and $summary.Continuous -eq 500 -and $summary.Roundtrip -eq 15) 'Valid list evidence must cover all declared targets.'
Assert-True ($summary.Instance -ceq 'fixture-instance' -and $summary.Generation -eq 1 -and !$summary.FrameCountClaimed -and !$summary.PhysicalDisplayMeasured) 'Valid evidence must keep instance and reporting scope explicit.'
Assert-True ($summary.TargetSequence.StartsWith('continuous:') -and $summary.TargetSequence.Contains('roundtrip:0')) 'Observed target sequence must be recorded.'

$fixture = New-ListFixture
$fixture.Observations = @($fixture.Observations | Select-Object -First 514)
Assert-Throws { Assert-ListFixture $fixture } 'observations are incomplete'

$fixture = New-ListFixture
$fixture.Observations[10].phase = 'roundtrip'
Assert-Throws { Assert-ListFixture $fixture } 'phase is invalid'

$fixture = New-ListFixture
$fixture.Observations[10].index = 1024
Assert-Throws { Assert-ListFixture $fixture } 'one-page forward step'

$fixture = New-ListFixture
$fixture.Observations[10].visibleStart = $fixture.Observations[10].baselineVisibleStart
$fixture.Observations[10].visibleEnd = $fixture.Observations[10].baselineVisibleEnd
$fixture.Observations[10].list.collection.visible_start = $fixture.Observations[10].baselineVisibleStart
$fixture.Observations[10].list.collection.visible_end = $fixture.Observations[10].baselineVisibleEnd
Assert-Throws { Assert-ListFixture $fixture } 'without a new visible range'

$fixture = New-ListFixture
$fixture.Observations[500].baselineVisibleStart = 0
$fixture.Observations[500].baselineVisibleEnd = 20
Assert-Throws { Assert-ListFixture $fixture } 'baseline is not the visible range observed by the previous step'

$fixture = New-ListFixture
$fixture.Observations[10].visibleStart = $fixture.Observations[10].index + 1
$fixture.Observations[10].visibleEnd = $fixture.Observations[10].index + 41
$fixture.Observations[10].list.collection.visible_start = $fixture.Observations[10].visibleStart
$fixture.Observations[10].list.collection.visible_end = $fixture.Observations[10].visibleEnd
Assert-Throws { Assert-ListFixture $fixture } 'does not contain the target row'

$fixture = New-ListFixture
$fixture.Observations[10].list.collection.visible_rows = @()
Assert-Throws { Assert-ListFixture $fixture } 'not constructed in the observed range'

$fixture = New-ListFixture
$fixture.Observations[10].list.collection.visible_rows[0].key = 'record-wrong'
Assert-Throws { Assert-ListFixture $fixture } 'not constructed in the observed range'

$fixture = New-ListFixture
$fixture.Observations[10].list.instance = 'other-instance'
Assert-Throws { Assert-ListFixture $fixture } 'same open instance and generation'

$fixture = New-ListFixture
$fixture.Observations[10].list.generation = 2
Assert-Throws { Assert-ListFixture $fixture } 'same open instance and generation'

$fixture = New-ListFixture
$fixture.Observations[501].index = 0
Assert-Throws { Assert-ListFixture $fixture } 'roundtrip target sequence'

$fixture = New-ListFixture
$fixture.Observations[10].index = '100'
Assert-Throws { Assert-ListFixture $fixture } 'Invalid numeric field'

$fixture = New-ListFixture
$fixture.Observations[10].PSObject.Properties.Remove('list')
Assert-Throws { Assert-ListFixture $fixture } 'Missing object field'

$fixture = New-ListFixture
$fixture.Observations[10].observedNs = 1
$fixture.Observations[10].requestedNs = 2
Assert-Throws { Assert-ListFixture $fixture } 'timing or order'

$fixture = New-ListFixture
$fixture.Report.metadata.nativeIsolation.isolationProven = $false
Assert-Throws { Assert-ListFixture $fixture } 'native isolation'

$fixture = New-ListFixture
$fixture.Report.metadata.visible = $false
Assert-Throws { Assert-ListFixture $fixture } 'not visible at sampling start'

$fixture = New-ListFixture
$fixture.Report.metadata.visibleScope = 'content visible means OS visible'
Assert-Throws { Assert-ListFixture $fixture } 'window visibility scope is not explicit'

$fixture = New-ListFixture
$fixture.Report.physicalInputTested = $true
Assert-Throws { Assert-ListFixture $fixture } 'shutdown or input scope'

$fixture = New-ListFixture
$fixture.Frames = @($fixture.Frames | Select-Object -First 19)
Assert-Throws { Assert-ListFixture $fixture } 'fewer than one hundred real draw and present'

$fixture = New-ListFixture
$fixture.Samples = @($fixture.Samples[0])
Assert-Throws { Assert-ListFixture $fixture } 'process samples are incomplete'

$fixture = New-ListFixture
$fixture.Report.warmupTargets = @(50000, $fixture.Observations[0].index)
Assert-Throws { Assert-ListFixture $fixture } 'warmup targets'

$fixture = New-ListFixture
$fixture.Report.schemaVersion = 1
Assert-Throws { Assert-ListFixture $fixture } 'schema is invalid'

# The first screen must be a real visible range starting at row 0, and content visible cannot be omitted.
$fixture = New-ListFixture
$fixture.Report.firstScreen.list.collection.visible_start = 1
Assert-Throws { Assert-ListFixture $fixture } 'first screen visible range does not anchor row 0'
$fixture = New-ListFixture
$fixture.Report.firstScreen.list.collection.visible_start = 0
$fixture.Report.firstScreen.list.collection.visible_end = 0
Assert-Throws { Assert-ListFixture $fixture } 'first screen visible range does not anchor row 0'
$fixture = New-ListFixture
$fixture.Report.firstScreen.list.visible = $false
Assert-Throws { Assert-ListFixture $fixture } 'not ready and visible: first screen'

# Prewarm is no longer just a target array: each item must be a real observation and join the same range chain, with the first anchoring the first-screen range.
$fixture = New-ListFixture
$fixture.Report.warmupObservations[0].baselineVisibleEnd = 41
Assert-Throws { Assert-ListFixture $fixture } 'warmup baseline is not the visible range observed by the previous step'
$fixture = New-ListFixture
$fixture.Report.warmupObservations[1].baselineVisibleStart = 0
Assert-Throws { Assert-ListFixture $fixture } 'warmup baseline is not the visible range observed by the previous step'
$fixture = New-ListFixture
$fixture.Report.warmupObservations[1].list.collection.visible_rows = @()
Assert-Throws { Assert-ListFixture $fixture } 'warmup target business row was not constructed'
$fixture = New-ListFixture
$fixture.Report.warmupObservations[1].list.status = 'Failed("warmup boom")'
Assert-Throws { Assert-ListFixture $fixture } 'Failed("warmup boom")'
$fixture = New-ListFixture
$fixture.Report.warmupObservations = 'not-an-array'
Assert-Throws { Assert-ListFixture $fixture } 'Invalid array field'

# Each step's baseline must equal the previous observation's visible; any skipped step or missing value fails with a dedicated diagnostic.
$fixture = New-ListFixture
$fixture.Observations[10].baselineVisibleStart = $fixture.Observations[10].baselineVisibleStart + 1
Assert-Throws { Assert-ListFixture $fixture } 'baseline is not the visible range observed by the previous step'
$fixture = New-ListFixture
$fixture.Observations[10].PSObject.Properties.Remove('baselineVisibleEnd')
Assert-Throws { Assert-ListFixture $fixture } 'Missing numeric field'

# The renderer's Failed(...) diagnostic must be recognized by prefix and keep its content, not be treated as plain not-ready.
$fixture = New-ListFixture
$fixture.Observations[10].list.status = 'Failed("rpc timeout")'
Assert-Throws { Assert-ListFixture $fixture } 'Failed("rpc timeout")'

# Nested objects only accept PSCustomObject; strings, arrays and hashtables cannot pose as report objects.
$fixture = New-ListFixture
$fixture.Report.metadata = 'not-an-object'
Assert-Throws { Assert-ListFixture $fixture } 'Invalid object field'
$fixture = New-ListFixture
$fixture.Report.metadata.nativeIsolation = @([pscustomobject]@{ isolationProven = $true })
Assert-Throws { Assert-ListFixture $fixture } 'Invalid object field'
$fixture = New-ListFixture
$fixture.Report.warmupTargets = 50000
Assert-Throws { Assert-ListFixture $fixture } 'Invalid array field'

# Async errors on the collection or renderer must fail immediately and keep the original text, not continue sampling because the state is still Ready.
$fixture = New-ListFixture
$fixture.Observations[10].list.collection.error = 'rpc timeout'
Assert-Throws { Assert-ListFixture $fixture } 'rpc timeout'
$fixture = New-ListFixture
$fixture.Observations[10].list.error = 'visibility notify failed'
Assert-Throws { Assert-ListFixture $fixture } 'visibility notify failed'
$fixture = New-ListFixture
$fixture.Report.warmupObservations[0].list.collection.error = 'warmup rpc timeout'
Assert-Throws { Assert-ListFixture $fixture } 'warmup rpc timeout'

# Source forgery: host list fixture, other plugins, wrong active tab and wrong runtime must all be rejected.
$fixture = New-ListFixture
$fixture.Report.source.contentId = 'acceptance.host-list'
$fixture.Report.source.plugin = 'fixture.host-list'
$fixture.Report.source.runtime = 'none'
Assert-Throws { Assert-ListFixture $fixture } 'Host-list fixture'
$fixture = New-ListFixture
$fixture.Observations[10].list.plugin = 'fixture.host-list'
Assert-Throws { Assert-ListFixture $fixture } 'source identity'
$fixture = New-ListFixture
$fixture.Report.source.activeTabId = 'other-tab'
Assert-Throws { Assert-ListFixture $fixture } 'active tab'
$fixture = New-ListFixture
$fixture.Observations[10].list.runtime = 'none'
Assert-Throws { Assert-ListFixture $fixture } 'source identity'

# Each observation's step and inputMode must match the stage/production scroll channel.
$fixture = New-ListFixture
$fixture.Observations[10].step = 99
Assert-Throws { Assert-ListFixture $fixture } 'observation step'
$fixture = New-ListFixture
$fixture.Observations[10].inputMode = 'synthetic scroll'
Assert-Throws { Assert-ListFixture $fixture } 'observation input mode'
$fixture = New-ListFixture
$fixture.Report.warmupObservations[0].inputMode = 'synthetic scroll'
Assert-Throws { Assert-ListFixture $fixture } 'warmup input mode'

# The continuous stage must be real forward movement: falling back to the pre-request range or span drift must fail.
# The target row may fall after the new viewport start; a real virtual list does not require the target near the start, and that overly strict rule has been removed.
$fixture = New-ListFixture
$fixture.Observations[10].visibleStart = $fixture.Observations[10].baselineVisibleStart
$fixture.Observations[10].visibleEnd = $fixture.Observations[10].index + 10
$fixture.Observations[10].list.collection.visible_start = $fixture.Observations[10].visibleStart
$fixture.Observations[10].list.collection.visible_end = $fixture.Observations[10].visibleEnd
Assert-Throws { Assert-ListFixture $fixture } 'did not advance past the baseline range'
$fixture = New-ListFixture
$fixture.Observations[10].visibleStart = $fixture.Observations[10].index
$fixture.Observations[10].visibleEnd = $fixture.Observations[10].index + 10
$fixture.Observations[10].list.collection.visible_start = $fixture.Observations[10].visibleStart
$fixture.Observations[10].list.collection.visible_end = $fixture.Observations[10].visibleEnd
Assert-Throws { Assert-ListFixture $fixture } 'span drifted'

# Private desktop, theme, build mode, platform and geometry must match this run's actual environment.
$fixture = New-ListFixture
$fixture.Report.metadata.nativeIsolation.platformSupported = $false
Assert-Throws { Assert-ListFixture $fixture } 'platform is not supported'
$fixture = New-ListFixture
$fixture.Report.metadata.nativeIsolation.uiThreadDesktopName = 'KerminalRail-settings-other'
Assert-Throws { Assert-ListFixture $fixture } 'UI thread'
$fixture = New-ListFixture
$fixture.Report.metadata.nativeIsolation.inputDesktopName = $script:DesktopName
Assert-Throws { Assert-ListFixture $fixture } 'still the input desktop'
$fixture = New-ListFixture
$fixture.Report.metadata.nativeIsolation.processId = 101
Assert-Throws { Assert-ListFixture $fixture } 'isolation process'
$fixture = New-ListFixture
$fixture.Report.theme = 'dark'
Assert-Throws { Assert-ListFixture $fixture } 'report theme'
$fixture = New-ListFixture
$fixture.Report.metadata.debugAssertions = $true
Assert-Throws { Assert-ListFixture $fixture } 'debug assertions'
$fixture = New-ListFixture
$fixture.Report.metadata.targetOs = 'linux'
Assert-Throws { Assert-ListFixture $fixture } 'target OS'
$fixture = New-ListFixture
$fixture.Report.metadata.viewport = @(799, 600)
Assert-Throws { Assert-ListFixture $fixture } 'smaller than 800x600'
$fixture = New-ListFixture
$fixture.Report.metadata.activeScope = 'window remained focused for the whole run'
Assert-Throws { Assert-ListFixture $fixture } 'active scope'
# active only records the sampling start and is not required to be true; a background window in a private desktop may be false.
$fixture = New-ListFixture
$fixture.Report.metadata.active = $false
$summary = Assert-ListFixture $fixture
Assert-True (!$summary.ActiveAtSamplingStart) 'Active state must be recorded without being forced true.'

# Frames must fall inside the sampling time window; stale samples outside it must not count for this run.
$fixture = New-ListFixture
$fixture.Frames[0].endNs = ($fixture.Report.samplingElapsedMs + 2) * 1000000
Assert-Throws { Assert-ListFixture $fixture } 'outside the sampling window'

# Sidecar identity: missing process, path outside the copy, digest mismatch or replaced candidate image path must all fail.
$fixture = New-ListFixture
$fixture.ProcessTree = New-ListProcessTree -IncludeSidecar $false
Assert-Throws { Assert-ListFixture $fixture } 'Plugin sidecar process was not observed'
$script:OutsideRoot = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-list-outside-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($script:OutsideRoot)
$outsideHost = Join-Path $script:OutsideRoot 'sidecar.exe'
[IO.File]::WriteAllBytes($outsideHost, [IO.File]::ReadAllBytes($script:SidecarPath))
$fixture = New-ListFixture
$fixture.ProcessTree = New-ListProcessTree -SidecarPath $outsideHost -SidecarSha256 ((Get-FileHash -LiteralPath $outsideHost -Algorithm SHA256).Hash.ToLowerInvariant())
Assert-Throws { Assert-ListFixture $fixture } 'outside this run plugin copy'
$fixture = New-ListFixture
$fixture.ProcessTree = New-ListProcessTree -SidecarSha256 ([string]::new([char]'0', 64))
Assert-Throws { Assert-ListFixture $fixture } 'expected build identity'
$fixture = New-ListFixture
$fixture.ProcessTree[0].processes[0].executablePath = $script:SidecarPath
Assert-Throws { Assert-ListFixture $fixture } 'Candidate desktop image path does not match'

# The plugin digest must be independently recomputed by PS from the real directory per shared rules, sharing the same known vector with Rust unit tests.
$digestRoot = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-plugin-digest-' + [Guid]::NewGuid().ToString('N'))
try {
    [void][IO.Directory]::CreateDirectory((Join-Path $digestRoot 'views'))
    [IO.File]::WriteAllText((Join-Path $digestRoot 'a.js'), 'abc')
    [IO.File]::WriteAllText((Join-Path $digestRoot 'views/v.json'), '{}')
    Assert-True ((Get-PluginContentDigest $digestRoot) -ceq 'b58ce47fdb58840d6acd856e0607cadbb6e5cb26d4542cb5a18de43c5c2cdd5f') 'Plugin digest must match the shared Rust known vector.'
    [IO.File]::WriteAllText((Join-Path $digestRoot 'main.js'), '')
    Assert-True ((Get-PluginContentDigest $digestRoot) -ceq '3a5353342fad7f85b81165915f1fd68216a1a3d833fda0f6cf08564a40064fde') 'Empty runtime entry file must still participate in the plugin digest.'
    [IO.File]::WriteAllText((Join-Path $digestRoot 'a.js'), 'abd')
    Assert-True ((Get-PluginContentDigest $digestRoot) -cne '3a5353342fad7f85b81165915f1fd68216a1a3d833fda0f6cf08564a40064fde') 'Changing executed script bytes must change the plugin digest.'
} finally {
    Remove-Item -LiteralPath $digestRoot -Recurse -Force -ErrorAction SilentlyContinue
}

# The cleanup function must still run all steps and aggregate errors, instead of stopping at the first failure or overwriting the original error.
$failing = [FailingCleanupProcess]::new()
$cleanupErrors = Complete-OwnedProcessCleanup $failing
$cleanupText = $cleanupErrors -join '; '
Assert-True ($cleanupErrors.Count -eq 4 -and $failing.Terminated -and $failing.DisposeAttempts -eq 1 -and $failing.SnapshotCalls -eq 2) 'Cleanup must attempt every step after failures.'
Assert-True ($cleanupText.Contains('GetJobSnapshot failed') -and $cleanupText.Contains('WaitForExit failed') -and $cleanupText.Contains('Dispose failed')) 'Cleanup must aggregate later failures.'

# The first sampling error must be kept with subsequent cleanup diagnostics attached; only without a primary error is a cleanup failure reported separately.
$primary = $null
try { throw 'primary sampling failed' } catch { $primary = $_ }
$combined = Get-CleanupFailureMessage $primary @('GetJobSnapshot failed: snapshot unavailable', 'Dispose failed: dispose unavailable')
Assert-True ($combined.Contains('primary sampling failed') -and $combined.Contains('GetJobSnapshot failed') -and $combined.Contains('Dispose failed')) 'Primary failure must survive cleanup diagnostics.'
$primaryOnly = Get-CleanupFailureMessage $primary @()
Assert-True ($primaryOnly -eq $primary -and $primaryOnly.Exception.Message -ceq 'primary sampling failed') 'Primary failure must be rethrown unchanged when cleanup succeeds.'
$cleanupOnly = Get-CleanupFailureMessage $null @('Dispose failed: dispose unavailable')
Assert-True ($cleanupOnly -ceq 'Owned process cleanup failed: Dispose failed: dispose unavailable') 'Cleanup-only failure must keep its diagnostic.'
Assert-True ($null -eq (Get-CleanupFailureMessage $null @())) 'Successful cleanup must not produce an error.'

# The driver implementation must keep dynamic step, pre/post-request ranges, prewarm observations, digest rules and same instance/generation contracts; script gates must not drift independently.
$repository = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$acceptance = Get-Content -Raw -LiteralPath (Join-Path $repository 'crates/kerminal-desktop/tests/acceptance/plugin_list_performance_acceptance.rs')
Assert-True ($acceptance.Contains('const CONTINUOUS_TARGETS: usize = 500') -and $acceptance.Contains('const ROUNDTRIP_TARGETS: [usize; 15]')) 'Acceptance driver must declare the counted target stages.'
Assert-True ($acceptance.Contains('baselineVisibleStart') -and $acceptance.Contains('target_observed') -and $acceptance.Contains('same_instance') -and $acceptance.Contains('samplingFinishedUnixMs')) 'Acceptance driver must record new ranges, real rows, identity and sampling window.'
Assert-True ($acceptance.Contains((Get-PluginDigestRule)) -and $acceptance.Contains('warmupObservations') -and $acceptance.Contains('require_contiguous_baseline') -and $acceptance.Contains('MIN_FRAME_SAMPLES: usize = 100')) 'Acceptance driver must share the digest rule, warmup chain and frame floor.'
Assert-True ($acceptance.Contains('OS window visibility sampled once at sampling start; list.visible is renderer content visibility, not OS window visibility')) 'Acceptance driver must declare the OS visibility sampling boundary.'
Assert-True ($acceptance.Contains('inspect_source') -and $acceptance.Contains('validate_continuous_forward') -and $acceptance.Contains('total == 0 && rendered.is_empty()') -and $acceptance.Contains('列表集合分页错误')) 'Acceptance driver must bind source, zero-total waiting, collection errors and continuous forward checks.'
Assert-True ($acceptance.Contains('copy_plugin_tree') -and $acceptance.Contains('pluginCopyPath') -and $acceptance.Contains('pluginCopyStable') -and $acceptance.Contains('INPUT_MODE')) 'Acceptance driver must execute the output-root copy and record source/input evidence.'
Assert-True ($acceptance.Contains('mark_copy_read_only') -and $acceptance.Contains('immutableMode') -and $acceptance.Contains('fetchWindow') -and $acceptance.Contains('minimum_observed_span') -and $acceptance.Contains('darkMode')) 'Acceptance driver must enforce immutable copy, fetch counters, span floor and observed theme.'

# Production gates must be declared from the same source as the driver; the script must not check only list shape and miss copy digest, process tree and platform gates.
$gateScript = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'plugin-list-performance.ps1')
Assert-True ($gateScript.Contains('#Requires -Version 7.0') -and $gateScript.Contains('pluginCopyPath') -and $gateScript.Contains('pluginCopyStable') -and $gateScript.Contains('Assert-PluginListProcessTree') -and $gateScript.Contains('Assert-PluginListPluginCopy') -and $gateScript.Contains('ExpectedSidecarSha256') -and $gateScript.Contains('Get-ListTargetArch')) 'Acceptance runner must enforce the copy, process-tree and platform gates.'

# The Sidecar expected digest is provided by the candidate build receipt; both sampling and file digest must equal it, not merely be self-consistent.
$savedExpectedSidecarSha = $script:ExpectedSidecarSha256
$fixture = New-ListFixture
$script:ExpectedSidecarSha256 = [string]::new([char]'0', 64)
Assert-Throws { Assert-ListFixture $fixture } 'expected build identity'
$script:ExpectedSidecarSha256 = $savedExpectedSidecarSha
$fixture = New-ListFixture
$fixture.ProcessTree = New-ListProcessTree -IncludeSidecar $false
Assert-Throws { Assert-ListFixture $fixture } 'Plugin sidecar process was not observed'

# Frames must cover both halves of the sampling window; frames concentrated in one half cannot prove whole-window activity.
$fixture = New-ListFixture
$fixture.Frames = @($fixture.Frames | Where-Object { $_.startNs -lt 34500000000 })
Assert-Throws { Assert-ListFixture $fixture } 'missing from one half of the sampling window'

# The actual dark value matches the requested theme; system only requires recording, without forcing a specific lightness.
$fixture = New-ListFixture
$fixture.Report.metadata.darkMode = $true
Assert-Throws { Assert-ListFixture $fixture } 'light theme run observed dark UI'
$fixture = New-ListFixture
$fixture.Report.theme = 'system'
$fixture.Report.metadata.darkMode = $true
$summary = Assert-ListFixture $fixture 'system'
Assert-True ($summary.DarkMode) 'System theme run must record the observed dark mode without forcing it.'
$fixture = New-ListFixture
$fixture.Report.theme = 'dark'
$fixture.Report.metadata.darkMode = $false
Assert-Throws { Assert-ListFixture $fixture 'dark' } 'dark theme run observed light UI'

# A two-row fragment cannot pass the full viewport span lower bound.
$fixture = New-ListFixture
$fixture.Observations[10].visibleStart = $fixture.Observations[10].index
$fixture.Observations[10].visibleEnd = $fixture.Observations[10].index + 2
$fixture.Observations[10].list.collection.visible_start = $fixture.Observations[10].visibleStart
$fixture.Observations[10].list.collection.visible_end = $fixture.Observations[10].visibleEnd
Assert-Throws { Assert-ListFixture $fixture } 'smaller than the viewport-derived minimum'

# Pagination counts: successes must grow net, accumulated errors must be zero, and successes must not exceed requests.
$fixture = New-ListFixture
$fixture.Report.fetchWindow.start.errors = 1
Assert-Throws { Assert-ListFixture $fixture } 'pagination errors during sampling'
$fixture = New-ListFixture
$fixture.Report.fetchWindow.end.successes = $fixture.Report.fetchWindow.start.successes
Assert-Throws { Assert-ListFixture $fixture } 'did not add new successful fetches'
$fixture = New-ListFixture
$fixture.Observations[10].list.collection.fetch_errors = 1
Assert-Throws { Assert-ListFixture $fixture } 'recorded 1 pagination errors'
$fixture = New-ListFixture
$fixture.Observations[10].list.collection.fetch_requests = 2
$fixture.Observations[10].list.collection.fetch_successes = 10
Assert-Throws { Assert-ListFixture $fixture } 'success counter exceeds requests'
$fixture = New-ListFixture
$fixture.Report.minimumObservedSpan = 8
Assert-Throws { Assert-ListFixture $fixture } 'minimum observed span does not match'

# The copy must live inside the output root, stay read-only and be digested whole-file from the same path; a same-size swap must fail.
$script:CopyOutput = Join-Path ([IO.Path]::GetTempPath()) ('kerminal-list-copy-' + [Guid]::NewGuid().ToString('N'))
$copyPlugin = Join-Path $script:CopyOutput 'plugin'
[void][IO.Directory]::CreateDirectory((Join-Path $copyPlugin 'views'))
[IO.File]::WriteAllText((Join-Path $copyPlugin 'main.js'), 'render()')
[IO.File]::WriteAllText((Join-Path $copyPlugin 'views/records.json'), '{}')
foreach ($file in @(Get-ChildItem -LiteralPath $copyPlugin -Recurse -File -Force)) { $file.IsReadOnly = $true }
$copyDigest = Get-PluginContentDigest $copyPlugin
$copyReport = [pscustomobject]@{
    pluginCopyPath = $copyPlugin; pluginSourcePath = $script:CandidateRoot
    pluginSha256 = $copyDigest; pluginCopyStable = $true; immutableMode = $script:ImmutableMode
}
$copyEvidence = Assert-PluginListPluginCopy $copyReport $script:CopyOutput $script:CandidateRoot
Assert-True ($copyEvidence.Digest -ceq $copyDigest) 'Read-only acceptance copy must pass the copy gate.'
$mainFile = Join-Path $copyPlugin 'main.js'
$mainFileInfo = [IO.FileInfo]::new($mainFile)
$mainFileInfo.IsReadOnly = $false
Assert-Throws { Assert-PluginListPluginCopy $copyReport $script:CopyOutput $script:CandidateRoot } 'is writable'
# After a same-size replacement restores the read-only bit, the digest must still fail.
[IO.File]::WriteAllText($mainFile, 'render[]')
Set-ItemProperty -LiteralPath $mainFile -Name IsReadOnly -Value $true
Assert-True ((Get-Item -LiteralPath $mainFile).IsReadOnly) 'Synthetic same-size replacement must be restored to read-only.'
Assert-Throws { Assert-PluginListPluginCopy $copyReport $script:CopyOutput $script:CandidateRoot } 'digest does not match'
$copyReport.pluginSha256 = [string]::new([char]'0', 64)
Assert-Throws { Assert-PluginListPluginCopy $copyReport $script:CopyOutput $script:CandidateRoot } 'digest does not match'
$copyReport.pluginCopyPath = Join-Path $script:CandidateRoot 'plugin'
Assert-Throws { Assert-PluginListPluginCopy $copyReport $script:CopyOutput $script:CandidateRoot } 'not the acceptance copy'
$copyReport.pluginCopyPath = $copyPlugin
$copyReport.immutableMode = 'writable'
Assert-Throws { Assert-PluginListPluginCopy $copyReport $script:CopyOutput $script:CandidateRoot } 'immutable mode'

# Clean up the synthetic process tree files; gate conclusions are already made above, and cleanup failure does not affect assertion results.
Remove-Item -LiteralPath $script:CandidateRoot -Recurse -Force -ErrorAction SilentlyContinue
if ($null -ne $script:OutsideRoot) { Remove-Item -LiteralPath $script:OutsideRoot -Recurse -Force -ErrorAction SilentlyContinue }
if ($null -ne $script:CopyOutput) {
    foreach ($file in @(Get-ChildItem -LiteralPath $script:CopyOutput -Recurse -File -Force -ErrorAction SilentlyContinue)) { $file.IsReadOnly = $false }
    Remove-Item -LiteralPath $script:CopyOutput -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Output 'plugin-list-performance synthetic tests passed'
