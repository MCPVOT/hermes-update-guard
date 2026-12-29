# Install hermes-update-guard on Windows (x86_64) from GitHub releases.
#
#   irm https://raw.githubusercontent.com/MCPVOT/hermes-update-guard/master/scripts/install.ps1 | iex
#   .\install.ps1 1.0.0            # pin a version
#   .\install.ps1 -Version 1.0.0 -DestDir C:\tools
#
# Verifies the downloaded binary against the release's SHA256SUMS and installs
# hermes-update-guard.exe (default: %LOCALAPPDATA%\hermes\bin).
[CmdletBinding()]
param(
  [Parameter(Position = 0)][string]$Version = "latest",
  [string]$DestDir = (Join-Path $env:LOCALAPPDATA "hermes\bin")
)

$ErrorActionPreference = "Stop"
$repo = "MCPVOT/hermes-update-guard"

if ($Version -eq "latest") {
  $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$repo/releases/latest" -UseBasicParsing
  $Version = $rel.tag_name.TrimStart("v")
}
$Version = $Version.TrimStart("v")

$asset = "hermes-update-guard-$Version-x86_64-pc-windows-msvc.exe"
$base = "https://github.com/$repo/releases/download/v$Version"
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("hug-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmp | Out-Null

try {
  Write-Host "fetching $asset ..."
  $exePath = Join-Path $tmp $asset
  Invoke-WebRequest -Uri "$base/$asset" -OutFile $exePath -UseBasicParsing

  try {
    $sumsPath = Join-Path $tmp "SHA256SUMS"
    Invoke-WebRequest -Uri "$base/SHA256SUMS" -OutFile $sumsPath -UseBasicParsing
    $line = Select-String -Path $sumsPath -SimpleMatch " $asset" | Select-Object -First 1
    if ($line) {
      $expected = ($line.Line -split "\s+")[0].ToLower()
      $actual = (Get-FileHash -Path $exePath -Algorithm SHA256).Hash.ToLower()
      if ($actual -ne $expected) { throw "checksum mismatch: expected $expected, got $actual" }
      Write-Host "sha256 ok"
    } else {
      Write-Warning "$asset not listed in SHA256SUMS; skipping checksum"
    }
  } catch {
    if ($_.Exception.Message -like "checksum mismatch*") { throw }
    Write-Warning "no SHA256SUMS asset in v$Version; skipping checksum"
  }

  New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
  $dest = Join-Path $DestDir "hermes-update-guard.exe"
  Copy-Item -Path $exePath -Destination $dest -Force
  Write-Host "installed $dest"
  & $dest --version

  $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
  if ($userPath -notlike "*$DestDir*") {
    [Environment]::SetEnvironmentVariable("Path", "$userPath;$DestDir", "User")
    Write-Host "added $DestDir to the user PATH (new shells pick it up)"
  }
} finally {
  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
