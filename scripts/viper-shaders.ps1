#requires -Version 5.1
<#
.SYNOPSIS
Downloads the replacement shaders VODKA published, for a byte-identical pack.
.DESCRIPTION
VODKA compiles them with a DXC build that is not publicly packaged. Another
version gives different bytes, which PC Setup reports as a damaged pack.
VIper changes none of shaders/replace, so it ships the published files.
Update the release and hash together when merging a newer VODKA. If you edit a
replacement shader, stop using this script and update the fingerprints in
launcher/src-tauri/src/pcsetup.rs and v072_cache_compat.rs.
#>
param([Parameter(Mandatory)][string]$Destination)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$release = 'v0.7.4'
$sha256 = '68840b0ab0dfd82e68d96279dc5f6e663bf672932fbd152afbe37ad07d847e4b'

$work = Join-Path ([IO.Path]::GetTempPath()) ('viper-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $work | Out-Null
try {
    $zip = Join-Path $work 'vodka.zip'
    Invoke-WebRequest -UseBasicParsing "https://github.com/skuza-oss/vodka/releases/download/$release/vodka-win64.zip" -OutFile $zip
    if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $sha256) { throw 'The VODKA package does not match its pinned SHA-256.' }
    Expand-Archive -LiteralPath $zip -DestinationPath $work
    $pack = Get-ChildItem -LiteralPath $work -Directory -Recurse -Filter 'shader-replace' | Select-Object -First 1
    if (-not $pack) { throw 'The VODKA package has no shader-replace folder.' }
    New-Item -ItemType Directory -Force $Destination | Out-Null
    Copy-Item -Path (Join-Path $pack.FullName '*') -Destination $Destination -Recurse -Force
    # The packager rejects outputs older than their sources.
    Get-ChildItem -LiteralPath $Destination -File -Recurse | ForEach-Object { $_.LastWriteTimeUtc = [DateTime]::UtcNow }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
