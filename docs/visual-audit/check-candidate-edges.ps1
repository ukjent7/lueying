param(
    [Parameter(Mandatory)][string]$Reference,
    [Parameter(Mandatory)][string]$Up,
    [Parameter(Mandatory)][string]$Down,
    [int[]]$Frames = @(0, 18, 21, 42, 63, 66, 99)
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

function Open-Frame($dir, $frame) {
    $path = Join-Path $dir ('frame_{0:D4}.png' -f $frame)
    [Drawing.Bitmap]::new((Resolve-Path -LiteralPath $path).Path)
}

foreach ($frame in $Frames) {
    # The ceramic shell, not the glass under test, gives the presented height mid-spring.
    $ref = Open-Frame $Reference $frame
    try {
        $w = $ref.Width
        $h = $ref.Height
        if ($w -ne 480 -or $h -ne 210) { throw 'Use the 1x, default-font motion fixture.' }
        $rows = @(0..($h - 1) | Where-Object { $ref.GetPixel($w / 2, $_).A -ge 240 })
        if ($rows.Count -lt 40 -or $rows[0] -ne 0 -or $rows[-1] -ne $rows.Count - 1) {
            throw "Invalid reference silhouette in frame $frame"
        }
        # Include the fractional coverage of the last antialiased row.
        $height = (0..($h - 1) | ForEach-Object { $ref.GetPixel($w / 2, $_).A } | Measure-Object -Sum).Sum / 255.0
    } finally { $ref.Dispose() }

    $strip = $frame -in 0, 99
    if ($strip -and $height -ne 40) { throw "Expected a 40px strip in frame $frame" }
    if ($frame -eq 42 -and $height -le 180) { throw 'The reference did not expand.' }
    foreach ($direction in 'up', 'down') {
        $dir = if ($direction -eq 'up') { $Up } else { $Down }
        $top = if ($direction -eq 'up') { $h - $height } else { 0 }
        $bottom = $top + $height
        $img = Open-Frame $dir $frame
        try {
            if ($img.Width -ne $w -or $img.Height -ne $h) { throw 'Mismatched frame dimensions.' }
            if ($strip) {
                # Bare capture below a compressed lens has full alpha but shows the raw
                # 18px stripes. On the copper stripe, red is exactly 225 or 65 before optics.
                $refracted = $false
                foreach ($y in ($bottom - 4), ($bottom - 2)) {
                    $raw = if ([math]::Floor($y / 18) % 2 -eq 0) { 225 } else { 65 }
                    if ([math]::Abs([int]$img.GetPixel($w / 2, $y).R - $raw) -gt 6) { $refracted = $true }
                }
                if (-not $refracted) { throw "$direction frame $frame exposes raw capture at the lower rim" }
            }
            for ($y = 0; $y -lt $h; $y++) {
                if ($y -ge $top + 2 -and $y -lt $bottom - 2 -and $img.GetPixel($w / 2, $y).A -lt 240) {
                    throw "$direction frame $frame has missing interior at row $y"
                }
                # Both endpoints of this fixture have 20px radii. Allow one pixel
                # for antialiasing and independent rounding of the moving shells.
                $dy = [math]::Max(0.0, [math]::Max($top + 20 - ($y + 0.5), ($y + 0.5) - ($bottom - 20)))
                if ($dy -gt 21 -or ($strip -and ($y -lt $top -or $y -ge $bottom))) {
                    $margin = $w / 2
                } else {
                    $margin = [math]::Ceiling(20 - [math]::Sqrt(21 * 21 - $dy * $dy) - 0.5)
                }
                for ($x = 0; $x -lt $margin; $x++) {
                    if ($img.GetPixel($x, $y).A -ne 0 -or $img.GetPixel($w - 1 - $x, $y).A -ne 0) {
                        throw "$direction frame $frame has nonzero alpha outside the shell at row $y, inset $x"
                    }
                }
            }
        } finally { $img.Dispose() }
    }
    Write-Output ('frame {0}: up/down edges clear; shell {1:F1}px high' -f $frame, $height)
}
