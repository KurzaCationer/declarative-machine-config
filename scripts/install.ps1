<#
.SYNOPSIS
  Self-hosted, version-aware bootstrap script for Declarative Machine Config (`dmc`) on Windows 11.
  Inspects `dmc --version` before downloading and never redownloads an already-installed matching version.
#>
[CmdletBinding()]
param(
  [string]$ReleaseRepo = $(if ($env:DMC_RELEASE_REPO) { $env:DMC_RELEASE_REPO } else { 'KurzaCationer/declarative-machine-config' }),
  [string]$Version = $(if ($env:DMC_VERSION) { $env:DMC_VERSION } else { 'latest' }),
  [string]$InstallDir = $(if ($env:DMC_INSTALL_DIR) { $env:DMC_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\dmc\bin' }),
  [string]$RepoUrl = $env:DMC_REPO_URL,
  [string]$DownloadBaseUrl = $env:DMC_DOWNLOAD_BASE_URL,
  [switch]$DryRun
)

$ErrorActionPreference = 'Stop'

function Normalize-DmcVersion([string]$Raw) {
  return ($Raw.Trim() -replace '^dmc\s+', '' -replace '^v', '').Trim()
}

function Get-DmcAssetName {
  $arch = $env:PROCESSOR_ARCHITECTURE
  switch -Regex ($arch) {
    'ARM64' { return 'dmc-aarch64-pc-windows-msvc.exe' }
    default { return 'dmc-x86_64-pc-windows-msvc.exe' }
  }
}

$asset = Get-DmcAssetName

if ($Version -eq 'latest') {
  if ($DownloadBaseUrl) {
    throw '-Version must be pinned when using -DownloadBaseUrl'
  }
  $apiUrl = "https://api.github.com/repos/$ReleaseRepo/releases/latest"
  $release = Invoke-RestMethod -Uri $apiUrl -Headers @{ 'User-Agent' = 'dmc-bootstrap' }
  if (-not $release.tag_name) {
    throw "Failed to resolve latest release tag from $apiUrl"
  }
  $targetTag = [string]$release.tag_name
} else {
  if ($Version.StartsWith('v')) {
    $targetTag = $Version
  } else {
    $targetTag = "v$Version"
  }
}

$targetVer = Normalize-DmcVersion $targetTag
$targetExe = Join-Path $InstallDir 'dmc.exe'

$existingExe = $null
if (Test-Path -LiteralPath $targetExe) {
  $existingExe = $targetExe
} else {
  $cmd = Get-Command dmc -ErrorAction SilentlyContinue
  if ($cmd) {
    $existingExe = $cmd.Source
  }
}

if ($existingExe) {
  $installedRaw = ''
  try {
    $installedRaw = (& $existingExe --version 2>$null | Out-String)
  } catch {
    $installedRaw = ''
  }
  $installedVer = Normalize-DmcVersion $installedRaw
  if ($installedVer -eq $targetVer) {
    Write-Output "dmc $targetVer is already installed at $existingExe; skipping download."
    exit 0
  }
}

$baseUrl = if ($DownloadBaseUrl) {
  $DownloadBaseUrl.TrimEnd('/')
} else {
  "https://github.com/$ReleaseRepo/releases/download/$targetTag"
}

if ($DryRun) {
  Write-Output "dry-run: would download $baseUrl/$asset and verify SHA256SUMS.txt"
  Write-Output "dry-run: would install to $targetExe"
  if ($RepoUrl) {
    Write-Output "dry-run: would run $targetExe init $RepoUrl"
  }
  exit 0
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("dmc-install-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
try {
  $sumsPath = Join-Path $tmpDir 'SHA256SUMS.txt'
  $assetPath = Join-Path $tmpDir $asset
  Write-Output "downloading $asset ($targetTag)..."
  Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsPath -UseBasicParsing
  Invoke-WebRequest -Uri "$baseUrl/$asset" -OutFile $assetPath -UseBasicParsing

  $expectedHash = $null
  foreach ($line in Get-Content -LiteralPath $sumsPath) {
    $trimmed = $line.Trim()
    if (-not $trimmed) { continue }
    $parts = $trimmed -split '\s+', 2
    if ($parts.Length -lt 2) { continue }
    $name = $parts[1].TrimStart('*')
    if ($name.StartsWith('./')) { $name = $name.Substring(2) }
    if ($name -eq $asset) {
      $expectedHash = $parts[0].ToLowerInvariant()
      break
    }
  }
  if (-not $expectedHash) {
    throw "Checksum entry for $asset not found in SHA256SUMS.txt"
  }

  $actualHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $assetPath).Hash.ToLowerInvariant()
  if ($actualHash -ne $expectedHash) {
    throw "SHA-256 mismatch for $asset (expected $expectedHash, got $actualHash)"
  }

  New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
  $oldExe = "$targetExe.old"
  if (Test-Path -LiteralPath $oldExe) {
    Remove-Item -LiteralPath $oldExe -Force -ErrorAction SilentlyContinue
  }
  $stagedExe = Join-Path $InstallDir (".dmc.tmp." + [guid]::NewGuid().ToString('N') + '.exe')
  Copy-Item -LiteralPath $assetPath -Destination $stagedExe -Force

  if (Test-Path -LiteralPath $targetExe) {
    try {
      Move-Item -LiteralPath $stagedExe -Destination $targetExe -Force
    } catch {
      # Rename-and-replace fallback when existing dmc.exe is locked/running on Windows.
      Move-Item -LiteralPath $targetExe -Destination $oldExe -Force
      try {
        Move-Item -LiteralPath $stagedExe -Destination $targetExe -Force
      } catch {
        Move-Item -LiteralPath $oldExe -Destination $targetExe -Force -ErrorAction SilentlyContinue
        throw
      }
      Remove-Item -LiteralPath $oldExe -Force -ErrorAction SilentlyContinue
    }
  } else {
    Move-Item -LiteralPath $stagedExe -Destination $targetExe -Force
  }

  Write-Output "installed dmc $targetVer to $targetExe"
} finally {
  Remove-Item -Recurse -Force -LiteralPath $tmpDir -ErrorAction SilentlyContinue
}

if ($RepoUrl) {
  & $targetExe init $RepoUrl
}
