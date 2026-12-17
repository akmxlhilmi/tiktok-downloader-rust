# Builds the release exe and installs/updates the portable app folder
# (default: the TikTokDownloader folder next to this project):
#   <Dest>\{tiktok-downloader.exe, config.toml, bin\, licenses\}
# Only the exe, tools and licenses are replaced; config.toml, videos and history are kept.
# Tool binaries are taken from -BinDir if given, otherwise from PATH.
param([string]$BinDir = "", [string]$Dest = "")

$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
$ErrorActionPreference = "Stop"

$dist = if ($Dest) { $Dest } else { Join-Path (Split-Path $PSScriptRoot -Parent) "TikTokDownloader" }
New-Item -ItemType Directory -Force "$dist\bin", "$dist\licenses" | Out-Null
Copy-Item "$PSScriptRoot\target\release\tiktok-downloader.exe" $dist -Force
if (-not (Test-Path "$dist\config.toml")) { Copy-Item "$PSScriptRoot\config.toml" $dist }

foreach ($tool in "yt-dlp.exe", "ffmpeg.exe", "ffprobe.exe") {
    $src = if ($BinDir) { Join-Path $BinDir $tool } else { (Get-Command $tool -ErrorAction Stop).Source }
    # Resolve winget's symlinks to the real binary.
    $real = (Get-Item $src).Target
    if ($real) { $src = @($real)[0] }
    Copy-Item $src "$dist\bin\$tool" -Force
}
Copy-Item "$PSScriptRoot\licenses\*" "$dist\licenses" -Force
Write-Host "App folder updated: $dist"
