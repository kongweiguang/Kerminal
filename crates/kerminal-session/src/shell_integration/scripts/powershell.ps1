# @author kongweiguang
# Preserve the user profile and prompt; only publish shell integration when the default Enter handler can be safely wrapped.

if ($global:__kerminal_shell_integration_active) {
    return
}

# PSReadLine 2.0.0 does not have a “Chord” parameter for querying; queries are performed based on actual capabilities, and errors related to parameter binding are not hidden.
$getKeyHandler = Get-Command Get-PSReadLineKeyHandler -ErrorAction SilentlyContinue
if (-not $getKeyHandler) {
    return
}
$handler = @(if ($getKeyHandler.Parameters.ContainsKey('Chord')) {
    & $getKeyHandler -Chord Enter
} else {
    & $getKeyHandler | Where-Object { $_.Key -eq 'Enter' }
})
if ($handler.Count -ne 1 -or $handler[0].Function -ne 'AcceptLine') {
    return
}

$global:__kerminal_shell_integration_active = $true
$global:__kerminal_prompt_ready = $false
$global:__kerminal_command_active = $false
$global:__kerminal_original_prompt = ${function:prompt}

# .The.NET Framework still adheres to the five punctuation marks specified in RFC2396. These punctuation marks are standardized as a subset of RFC3986, which is accepted by most protocols.
# @author kongweiguang
function global:ConvertTo-KerminalEditingField([string]$Value) {
    return [Uri]::EscapeDataString($Value).Replace('!', '%21').Replace("'", '%27').Replace('(', '%28').Replace(')', '%29').Replace('*', '%2A')
}

# The custom combination keys are only installed when not associated with any functions. The actual text is read by PSReadLine, and no changes are made to the cursor position, text content, or other settings.
# @author kongweiguang
$global:__kerminal_edit_nonce = '__KERMINAL_EDIT_NONCE__'
$global:__kerminal_edit_pid = $PID
$editingChord = 'Ctrl+Alt+Shift+F12'
$editingHandler = @(if ($getKeyHandler.Parameters.ContainsKey('Chord')) {
    & $getKeyHandler -Chord $editingChord
} else {
    & $getKeyHandler | Where-Object { $_.Key -match 'Ctrl' -and $_.Key -match 'Alt' -and $_.Key -match 'Shift' -and $_.Key -match 'F12$' }
})
$editingInstalled = 0
if ($editingHandler.Count -eq 0) {
    Set-PSReadLineKeyHandler -Chord $editingChord -ScriptBlock {
        if ($PID -ne $global:__kerminal_edit_pid -or -not $global:__kerminal_prompt_ready) { return }
        $line = ''
        $cursor = 0
        [Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref]$line, [ref]$cursor)
        if ($line.Length -gt 4000) {
            $tooLong = $line.Length -gt 8000
            if (-not $tooLong) {
                # The Length of PSReadLine is UTF-16. Each corresponding proxy item occupies one Unicode scalar.
                $pairs = [regex]::Matches($line, '[\uD800-\uDBFF][\uDC00-\uDFFF]').Count
                $tooLong = ($line.Length - $pairs) -gt 4000
            }
            if ($tooLong) {
                [Console]::Write("$([char]27)]6977;Kerminal;1;R;$global:__kerminal_edit_nonce;powershell;input_too_long;$(ConvertTo-KerminalEditingField $PSVersionTable.PSVersion.ToString())`a")
                return
            }
        }
        $directory = '-'
        if ($PWD.Provider.Name -eq 'FileSystem') { $directory = ConvertTo-KerminalEditingField $PWD.ProviderPath }
        $prediction = '?'
        $readLineOptions = Get-PSReadLineOption
        if (-not $readLineOptions.PSObject.Properties['PredictionSource'] -or [string]$readLineOptions.PredictionSource -eq 'None') { $prediction = '0' }
        [Console]::Write("$([char]27)]6977;Kerminal;1;S;$global:__kerminal_edit_nonce;powershell;utf16;$cursor;$(ConvertTo-KerminalEditingField $PSVersionTable.PSVersion.ToString());$directory;$(ConvertTo-KerminalEditingField $line);$prediction`a")
    } -BriefDescription 'KerminalReadEditingSnapshot' -LongDescription 'Read the current line without editing or executing it'
    $editingInstalled = 1
}
[Console]::Write("$([char]27)]6977;Kerminal;1;H;$global:__kerminal_edit_nonce;powershell;$editingInstalled;$(ConvertTo-KerminalEditingField $PSVersionTable.PSVersion.ToString())`a")

# Enter only wraps the confirmed default binding; the explicit ESC character keeps compatibility with Windows PowerShell 5.1 which lacks support for `e.
# @author kongweiguang
Set-PSReadLineKeyHandler -Chord Enter -ScriptBlock {
    if ($global:__kerminal_prompt_ready -and -not $global:__kerminal_command_active) {
        [Console]::Write("$([char]27)]133;C`a")
        $global:__kerminal_prompt_ready = $false
        $global:__kerminal_command_active = $true
    }
    [Microsoft.PowerShell.PSConsoleReadLine]::AcceptLine()
} -BriefDescription 'KerminalAcceptLine' -LongDescription 'Emit OSC 133 before accepting an interactive command'

# Freeze the previous command state first; the directory uses .NET URI encoding and only accepts the FileSystem provider, executing no extra commands.
# On failure LASTEXITCODE may belong to an earlier native command; unattributable exit codes stay Unknown without rewriting user global state.
# @author kongweiguang
function global:prompt {
    $commandSucceeded = $?
    $promptText = [string](& $global:__kerminal_original_prompt)
    $prefix = ''

    if ($global:__kerminal_command_active) {
        if ($commandSucceeded) {
            $prefix = "$([char]27)]133;D;0`a"
        } else {
            $prefix = "$([char]27)]133;D`a"
        }
        $global:__kerminal_command_active = $false
    }

    if ($PWD.Provider.Name -eq 'FileSystem') {
        $directory = $PWD.ProviderPath.Replace('\', '/')
        if ($directory -match '^[A-Za-z]:/') {
            $directory = '/' + $directory
        }
        $encodedDirectory = [Uri]::EscapeDataString($directory).Replace('%2F', '/')
        $prefix += "$([char]27)]7;file://$encodedDirectory`a"
    }

    $global:__kerminal_prompt_ready = $true
    return $prefix + "$([char]27)]133;A`a" + $promptText + "$([char]27)]133;B`a"
}
