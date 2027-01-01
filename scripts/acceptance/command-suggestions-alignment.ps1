# @author kongweiguang
param(
    [Parameter(Mandatory = $true)]
    [string]$ReportDirectory
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

# Compares the real PNG ink of the same letter r; normalization removes light/dark and ghost color differences, without modifying screenshots or using control borders instead of glyphs.
function Get-GlyphInk {
    param(
        [System.Drawing.Bitmap]$Bitmap,
        [double]$Left,
        [double]$Top,
        [double]$Width,
        [double]$Height
    )
    $x0 = [int][Math]::Ceiling($Left)
    $x1 = [int][Math]::Floor($Left + $Width) - 1
    $y0 = [int][Math]::Floor($Top)
    $y1 = [int][Math]::Ceiling($Top + $Height) - 1
    if ($x0 -lt 0 -or $y0 -lt 0 -or $x1 -ge $Bitmap.Width -or $y1 -ge $Bitmap.Height) {
        throw 'Glyph measurement is outside the native screenshot.'
    }
    $background = $Bitmap.GetPixel($x0, $y0)
    $rows = [Collections.Generic.List[double]]::new()
    for ($y = $y0; $y -le $y1; $y++) {
        $strength = 0.0
        for ($x = $x0; $x -le $x1; $x++) {
            $pixel = $Bitmap.GetPixel($x, $y)
            $strength += [Math]::Max(
                [Math]::Abs([double]$pixel.R - $background.R),
                [Math]::Max([Math]::Abs([double]$pixel.G - $background.G), [Math]::Abs([double]$pixel.B - $background.B))
            )
        }
        $rows.Add($strength)
    }
    $peak = ($rows | Measure-Object -Maximum).Maximum
    if ($peak -lt 50) { throw 'Expected glyph ink is absent or too faint to measure.' }
    $sum = 0.0
    $moment = 0.0
    $inkRows = [Collections.Generic.List[int]]::new()
    for ($index = 0; $index -lt $rows.Count; $index++) {
        $normalized = $rows[$index] / $peak
        $sum += $normalized
        $moment += ($y0 + $index) * $normalized
        if ($normalized -ge 0.1) { $inkRows.Add($y0 + $index) }
    }
    [pscustomobject]@{
        top = $inkRows[0]
        bottom = $inkRows[$inkRows.Count - 1]
        centroid = $moment / $sum
    }
}

$directory = (Resolve-Path -LiteralPath $ReportDirectory).Path
$samples = foreach ($theme in @('light', 'dark', 'system')) {
    $geometry = Get-Content -Raw -LiteralPath (Join-Path $directory "suggestions-ghost-$theme-geometry.json") | ConvertFrom-Json
    if ($geometry.prefix -cne 'zqkmr' -or $geometry.suffix -cne 'suggestionfixture') {
        throw 'Glyph comparison requires the known non-executed native fixture.'
    }
    $scale = [double]$geometry.scaleFactor
    $width = [double]$geometry.cellWidth
    # The r at the end of the typed prefix and the 16th letter r in the suffix both avoid the cursor block; full visibility on the right is a precondition for measurement.
    $typedX = ([double]$geometry.cursorX - $width) * $scale
    $ghostX = ([double]$geometry.cursorX + 15 * $width) * $scale
    if ($ghostX + $width * $scale -gt [double]$geometry.paneRight * $scale) {
        throw 'The comparison glyph is clipped; use a wider native acceptance window.'
    }
    $bitmap = [System.Drawing.Bitmap]::new((Join-Path $directory "suggestions-ghost-$theme.png"))
    try {
        $typed = Get-GlyphInk $bitmap $typedX ($geometry.cursorY * $scale) ($width * $scale) ($geometry.lineHeight * $scale)
        $ghost = Get-GlyphInk $bitmap $ghostX ($geometry.cursorY * $scale) ($width * $scale) ($geometry.lineHeight * $scale)
        $delta = [Math]::Abs($typed.centroid - $ghost.centroid)
        [pscustomobject]@{
            theme = $theme
            scaleFactor = $scale
            typed = $typed
            ghost = $ghost
            centroidDeltaPhysicalPixels = $delta
            passed = ($typed.top -eq $ghost.top -and $typed.bottom -eq $ghost.bottom -and $delta -le 0.35)
        }
    }
    finally { $bitmap.Dispose() }
}
$report = [pscustomobject]@{
    boundary = 'Identical r glyph ink in unmodified hidden-native PNGs; not monitor scanout'
    maximumCentroidDeltaPhysicalPixels = 0.35
    samples = @($samples)
    passed = (@($samples | Where-Object { -not $_.passed }).Count -eq 0)
}
$report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $directory 'glyph-alignment-report.json') -Encoding utf8
$report | ConvertTo-Json -Depth 8
if (-not $report.passed) { throw 'Terminal and inline suggestion glyph baselines differ.' }
