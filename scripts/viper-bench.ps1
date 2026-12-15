<#
.SYNOPSIS
Measures VIper's frame rate, or which effects take the graphics card's time.

.DESCRIPTION
Starts the launcher, waits while you play, then reads launcher.log. Only the
last -Seconds before you quit count, so end each run in the place to measure.
Turn frame generation off: generated frames hide the real frame rate.

  fps      What you get while playing. Use it to compare settings.
  profile  Milliseconds per effect. The measuring itself costs frame rate.

.EXAMPLE
.\viper-bench.ps1 -Launcher D:\VIper\vodka-launcher.exe -Name "Original look"

.EXAMPLE
.\viper-bench.ps1 -Launcher D:\VIper\vodka-launcher.exe -Mode profile -Name "Original look"
#>
[CmdletBinding()]
param(
    [string]$Launcher = '.\vodka-launcher.exe',
    [ValidateSet('fps', 'profile')][string]$Mode = 'fps',
    [string]$Name = '',
    [ValidateRange(10, 3600)][int]$Seconds = 120,
    # Read an existing log and start nothing.
    [string]$Log = '',
    [string]$OutputDirectory = '.'
)
$ErrorActionPreference = 'Stop'
$culture = [Globalization.CultureInfo]::InvariantCulture
function Number([string]$text) { [double]::Parse($text, $culture) }
function Format([double]$value, [string]$format = '0.0') { $value.ToString($format, $culture) }

$offset = 0L
if (-not $Log) {
    $exe = (Resolve-Path -LiteralPath $Launcher).Path
    if (Get-Process -Name 'vodka-launcher', 'vodka' -ErrorAction SilentlyContinue) {
        throw 'Close the launcher and the game first, then run this again.'
    }
    $folder = Split-Path -Parent $exe
    $portable = (Test-Path (Join-Path $folder 'launcher-config.json')) -or (Test-Path (Join-Path $folder 'vodka-portable.txt'))
    $base = if ($portable) { $folder } else { Join-Path $env:APPDATA 'app.siripy.viper' }
    $Log = Join-Path $base 'logs\launcher.log'
    if (Test-Path -LiteralPath $Log) { $offset = (Get-Item -LiteralPath $Log).Length }

    $before = $env:LARP_CARD_TIMES
    try {
        $env:LARP_CARD_TIMES = if ($Mode -eq 'profile') { '1' } else { $null }
        Start-Process -FilePath $exe -WorkingDirectory $folder
    } finally {
        $env:LARP_CARD_TIMES = $before
    }
    Write-Host "1. Press Play and load your save."
    Write-Host "2. Go to the place to measure and play there for at least $Seconds seconds."
    Write-Host "3. Quit straight from there with Alt+F4. Do not pause first."
    Read-Host 'Then press Enter here' | Out-Null
}
if (-not (Test-Path -LiteralPath $Log)) { throw "No log at $Log. In the launcher, open the logs folder and pass the file with -Log." }

$stream = [IO.File]::Open($Log, 'Open', 'Read', 'ReadWrite')
try {
    if ($stream.Length -lt $offset) { $offset = 0L }
    $null = $stream.Seek($offset, 'Begin')
    $text = (New-Object IO.StreamReader($stream, [Text.Encoding]::UTF8)).ReadToEnd()
} finally { $stream.Dispose() }
$lines = $text -split "`r?`n"

# Walk back from the end until the wanted time is covered.
$frameLine = 'times between presents over (\d+) frames: shortest [\d.]+ ms, median ([\d.]+), 95th percentile ([\d.]+), 99th ([\d.]+), longest ([\d.]+);.*total interval (\d+) us'
$frames = 0.0; $time = 0.0; $median = 0.0; $p99 = 0.0; $longest = 0.0; $first = $lines.Count
for ($i = $lines.Count - 1; $i -ge 0 -and $time -lt $Seconds; $i--) {
    if ($lines[$i] -notmatch $frameLine) { continue }
    $n = Number $Matches[1]
    $frames += $n
    $median += $n * (Number $Matches[2])
    $p99 += $n * (Number $Matches[4])
    $longest = [Math]::Max($longest, (Number $Matches[5]))
    $time += (Number $Matches[6]) / 1e6
    $first = $i
}
if ($frames -eq 0 -or $time -eq 0 -or $median -eq 0 -or $p99 -eq 0) { throw "No frame times in $Log. Did the game start and run for a few seconds?" }

$report = New-Object Collections.Generic.List[string]
$report.Add("VIper $Mode run: $(if ($Name) { $Name } else { 'unnamed' })")
try {
    $cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name.Trim()
    $ram = [Math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB)
    $gpus = Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) (driver $($_.DriverVersion))" }
    $report.Add("PC: $cpu, $ram GB RAM, $($gpus -join ', ')")
} catch { $report.Add('PC: could not be read') }
$report.Add("Measured: last $(Format $time '0') s, $(Format $frames '0') frames")
$report.Add("Average FPS: $(Format ($frames / $time))")
$report.Add("Typical FPS: $(Format (1000 * $frames / $median)) (median frame $(Format ($median / $frames)) ms)")
$report.Add("Slowest 1% FPS: $(Format (1000 * $frames / $p99)) (average of each few seconds' 99th percentile)")
$report.Add("Longest frame: $(Format $longest) ms")

# Frames that missed the cap, and what each mostly waited for.
$long = 0; $why = @{}
for ($i = $first; $i -lt $lines.Count; $i++) {
    if ($lines[$i] -notmatch 'long frames: (\d+) of \d+: (.+)$') { continue }
    $long += [int]$Matches[1]
    foreach ($item in $Matches[2] -split ', ') {
        if ($item -match '^(.+) (\d+)$') { $why[$Matches[1]] += [int]$Matches[2] }
    }
}
$report.Add("Long frames: $long$(if ($long) { ' (' + (($why.GetEnumerator() | Sort-Object Value -Descending | ForEach-Object { "$($_.Key) $($_.Value)" }) -join ', ') + ')' })")
$steady = $lines | Select-String '(steady frame rate: the screen|frame rate held: ).*' | Select-Object -Last 3
foreach ($line in $steady) { $report.Add("Steady: $($line.Matches[0].Value)") }
$halves = $lines | Select-String 'compute shaders run as two halves: .*' | Select-Object -Last 1
if ($halves) { $report.Add("Shaders: $($halves.Matches[0].Value)") }

# One line every few seconds, each an average per frame: weigh them by frames.
$cardLine = "the card's time by what ran \(LARP_CARD_TIMES\), per frame over (\d+) frames: graphics queue ([\d.]+) ms in \d+ kinds, compute queue ([\d.]+) ms in \d+ kinds.*?longest stretch in ms\): (.*?); the draws of all pipelines"
$weight = 0.0; $graphics = 0.0; $compute = 0.0; $work = @{}
for ($i = $first; $i -lt $lines.Count; $i++) {
    if ($lines[$i] -notmatch $cardLine) { continue }
    $n = Number $Matches[1]; $list = $Matches[4]
    $weight += $n
    $graphics += $n * (Number $Matches[2])
    $compute += $n * (Number $Matches[3])
    foreach ($item in [regex]::Matches($list, '(.+?) (\d+\.\d+) \(\d+\.\d+, \d+\.\d+\)(?:; |$)')) {
        $work[$item.Groups[1].Value] += $n * (Number $item.Groups[2].Value)
    }
}
if ($weight -gt 0) {
    $report.Add('')
    $report.Add("Graphics card per frame: graphics queue $(Format ($graphics / $weight) '0.00') ms, compute queue $(Format ($compute / $weight) '0.00') ms")
    $report.Add('Heaviest work (ms per frame):')
    $work.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First 40 | ForEach-Object {
        $report.Add("  $((Format ($_.Value / $weight) '0.000').PadLeft(7))  $($_.Key)")
    }
} elseif ($Mode -eq 'profile') {
    $report.Add('No graphics card times in the log. Start the launcher through this script with -Mode profile.')
}

$null = New-Item -ItemType Directory -Force -Path $OutputDirectory
$file = Join-Path (Resolve-Path -LiteralPath $OutputDirectory).Path "viper-$Mode-$(Get-Date -Format 'yyyyMMdd-HHmmss').txt"
$report | Set-Content -LiteralPath $file -Encoding UTF8
$report | Write-Host
Write-Host "`nSaved to $file"
