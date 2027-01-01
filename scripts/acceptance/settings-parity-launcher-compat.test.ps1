# @author kongweiguang
# Only verifies the shared launcher's Start overload compatibility: extracts the embedded C# source from settings-parity.ps1,
# compiles it in memory and reflects the eight/nine parameter signatures and the eight-parameter false delegation. Starts no native program, private desktop,
# real user config, PTY or network; an invalid desktop name is rejected before CreateDesktop, so the call path
# only reaches argument validation and creates no window or process.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-True {
    # Abort immediately on unit test failure, avoiding later reflection results masking the first failed assertion.
    # @author kongweiguang
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Assert-Throws {
    # Accept only the expected exception type and message fragment, preventing unrelated compile or reflection errors from being misjudged as effective validation.
    # @author kongweiguang
    param([scriptblock]$Action, [type]$ExpectedType, [string]$ExpectedMessage)
    $failure = $null
    try { & $Action } catch { $failure = $_ }
    Assert-True ($null -ne $failure) "Expected failure: $ExpectedMessage"
    $exception = $failure.Exception
    while ($null -ne $exception -and $exception -isnot $ExpectedType) { $exception = $exception.InnerException }
    Assert-True ($null -ne $exception) "Unexpected exception type: $($failure.Exception.GetType().FullName)"
    Assert-True ($exception.Message.Contains($ExpectedMessage)) "Unexpected failure: $($exception.Message)"
}

function Get-LauncherSource {
    # Consistent with the acceptance consumers, take the unique NativeDesktopLauncherSource constant by AST, avoiding text
    # matching that mistakes comments or other here-strings for launcher source.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][string]$Path)
    $tokens = $null
    $errors = $null
    $syntax = [System.Management.Automation.Language.Parser]::ParseFile($Path, [ref]$tokens, [ref]$errors)
    if ($errors.Count -ne 0) { throw "Cannot parse the shared launcher script: $($errors -join '; ')" }
    $assignments = @($syntax.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
            $node.Left.Extent.Text -ceq '$script:NativeDesktopLauncherSource'
    }, $true))
    if ($assignments.Count -ne 1 -or
        $assignments[0].Right.Expression -isnot [System.Management.Automation.Language.StringConstantExpressionAst]) {
        throw 'The shared launcher source is missing or ambiguous.'
    }
    return [string]$assignments[0].Right.Expression.Value
}

function Get-StartOverload {
    # Distinguish overloads by parameter count; there must be exactly one of each in the script, and duplicates or omissions both break the compatibility contract.
    # @author kongweiguang
    param([Parameter(Mandatory = $true)][type]$LauncherType, [Parameter(Mandatory = $true)][int]$Arity)
    $overloads = @($LauncherType.GetMethods() | Where-Object {
        $_.Name -ceq 'Start' -and $_.GetParameters().Count -eq $Arity -and -not $_.IsGenericMethod
    })
    Assert-True ($overloads.Count -eq 1) "Expected exactly one ${Arity}-parameter Start overload; found $($overloads.Count)."
    return $overloads[0]
}

function Get-CallArgumentConstant {
    # Read the last constant argument pushed by the eight-parameter overload before calling the nine-parameter overload. The C# compiler
    # emits ldc.i4.0/1 (false/true) for this simple method body; reading IL directly proves the delegated value instead of trusting source text.
    # @author kongweiguang
    param(
        [Parameter(Mandatory = $true)][System.Reflection.MethodInfo]$Overload,
        [Parameter(Mandatory = $true)][System.Reflection.MethodInfo]$Target
    )
    $body = $Overload.GetMethodBody()
    if ($null -eq $body) { throw 'The 8-parameter Start overload has no IL body.' }
    $il = $body.GetILAsByteArray()
    $module = $Overload.Module
    for ($index = 0; $index -lt $il.Length - 4; $index++) {
        # call is 0x28 followed by a 4-byte metadata token; accept only calls that resolve exactly to the nine-parameter overload.
        if ($il[$index] -ne 0x28) { continue }
        $token = [BitConverter]::ToInt32($il, $index + 1)
        $resolved = $null
        try { $resolved = $module.ResolveMethod($token) } catch { continue }
        if ($null -eq $resolved -or $resolved.MetadataToken -ne $Target.MetadataToken) { continue }
        if ($index -lt 1) { continue }
        switch ($il[$index - 1]) {
            0x16 { return $false }  # ldc.i4.0
            0x17 { return $true }   # ldc.i4.1
        }
    }
    throw 'The 8-parameter Start overload does not call the 9-parameter overload with a literal boolean.'
}

$sourcePath = Join-Path $PSScriptRoot 'settings-parity.ps1'
$launcherSource = Get-LauncherSource -Path $sourcePath
# Compile only, without calling the success path: type loading only registers P/Invoke declarations and creates no desktop, process or file.
if (-not ('Kerminal.SettingsParity.NativeDesktopLauncher' -as [type])) {
    Add-Type -TypeDefinition $launcherSource -Language CSharp -ErrorAction Stop
}
$launcherType = [Kerminal.SettingsParity.NativeDesktopLauncher]

# The eight-parameter signature must match HEAD: six string plus two uint, for existing derived consumers to call positionally.
$eight = Get-StartOverload -LauncherType $launcherType -Arity 8
$eightTypes = @($eight.GetParameters() | ForEach-Object { $_.ParameterType.FullName })
$expectedPrefix = @(
    'System.String', 'System.String', 'System.String',
    'System.String', 'System.String', 'System.String',
    'System.UInt32', 'System.UInt32'
)
Assert-True (($eightTypes -join ',') -ceq ($expectedPrefix -join ',')) 'The 8-parameter Start overload signature changed.'

# The nine-parameter signature must append bool useJobObject after the eight parameters; agent-continuity relies on it to enable the Job.
$nine = Get-StartOverload -LauncherType $launcherType -Arity 9
$nineTypes = @($nine.GetParameters() | ForEach-Object { $_.ParameterType.FullName })
$nineNames = @($nine.GetParameters() | ForEach-Object { $_.Name })
Assert-True (($nineTypes -join ',') -ceq (($expectedPrefix + 'System.Boolean') -join ',')) 'The 9-parameter Start overload signature changed.'
Assert-True ($nineNames[8] -ceq 'useJobObject') 'The ninth Start parameter must remain useJobObject.'

# Delegation behavior: the eight-parameter overload must pass false to the nine-parameter overload, keeping HEAD's no-Job-Object semantics.
$delegated = Get-CallArgumentConstant -Overload $eight -Target $nine
Assert-True ($delegated -eq $false) 'The 8-parameter Start overload must delegate with useJobObject=false.'

# Call path proof: both eight and nine parameters must reject an invalid desktop name before creating a desktop. Here a nonexistent executable
# file and a mismatched desktop name ensure only argument validation is reached, creating no private desktop or launching any process.
$invalidDesktop = 'NotAPrivateDesktop'
Assert-Throws {
    $eight.Invoke($null, @(
        'C:\kerminal-compat-test-missing.exe', 'C:\', 'C:\kerminal-compat-test-output',
        'C:\kerminal-compat-test.stdout', 'C:\kerminal-compat-test.stderr',
        $invalidDesktop, [uint32]800, [uint32]600
    ))
} ([ArgumentException]) 'desktop name is outside the settings acceptance namespace'
Assert-Throws {
    $nine.Invoke($null, @(
        'C:\kerminal-compat-test-missing.exe', 'C:\', 'C:\kerminal-compat-test-output',
        'C:\kerminal-compat-test.stdout', 'C:\kerminal-compat-test.stderr',
        $invalidDesktop, [uint32]800, [uint32]600, $true
    ))
} ([ArgumentException]) 'desktop name is outside the settings acceptance namespace'

# Regression guard: if the eight-parameter overload is changed to enable Job by default or bypass the nine-parameter entry, the IL assertions above fail;
# if the nine-parameter overload is deleted, the eight-parameter overload itself cannot be found by parameter count.
Write-Host 'settings-parity.ps1 launcher compatibility tests passed.'
