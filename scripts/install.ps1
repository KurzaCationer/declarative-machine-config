<#
.SYNOPSIS
  Self-hosted, version-aware bootstrap script for Declarative Machine Config (`dmc`) on Windows 11.
  Inspects `dmc --version` before downloading, preserves the installed release channel (stable vs
  nightly) unless overridden, updates User PATH, and never redownloads a matching version.
#>
[CmdletBinding()]
param(
  [string]$ReleaseRepo = $(if ($env:DMC_RELEASE_REPO) { $env:DMC_RELEASE_REPO } else { 'KurzaCationer/declarative-machine-config' }),
  [string]$Version = $(if ($env:DMC_VERSION) { $env:DMC_VERSION } else { 'latest' }),
  [string]$InstallDir = $(if ($env:DMC_INSTALL_DIR) { $env:DMC_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\dmc\bin' }),
  [string]$RepoUrl = $env:DMC_REPO_URL,
  [string]$DownloadBaseUrl = $env:DMC_DOWNLOAD_BASE_URL,
  [switch]$Nightly,
  [switch]$Stable,
  [switch]$NoPathModify,
  [switch]$DryRun
)

$ErrorActionPreference = 'Stop'

function Test-TruthyEnv([string]$Value) {
  if (-not $Value) { return $false }
  return $Value.Trim().ToLowerInvariant() -in @('1', 'true', 'yes')
}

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

function Ensure-DirInUserAndSessionPath([string]$Dir) {
  $normalized = $Dir.Trim().TrimEnd('\')
  if (-not $normalized) { return }

  $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
  $userEntries = @()
  if ($userPath) {
    $userEntries = $userPath -split ';' | Where-Object { $_.Trim() -ne '' }
  }
  $inUser = $false
  foreach ($entry in $userEntries) {
    if ($entry.Trim().TrimEnd('\').Equals($normalized, [System.StringComparison]::OrdinalIgnoreCase)) {
      $inUser = $true
      break
    }
  }
  if (-not $inUser) {
    $updatedUser = if ($userPath) { "$userPath;$normalized" } else { $normalized }
    [Environment]::SetEnvironmentVariable('Path', $updatedUser, 'User')
    Write-Output "Added $normalized to your User PATH."
  }

  $procEntries = @()
  if ($env:Path) {
    $procEntries = $env:Path -split ';' | Where-Object { $_.Trim() -ne '' }
  }
  $inProc = $false
  foreach ($entry in $procEntries) {
    if ($entry.Trim().TrimEnd('\').Equals($normalized, [System.StringComparison]::OrdinalIgnoreCase)) {
      $inProc = $true
      break
    }
  }
  if (-not $inProc) {
    $env:Path = if ($env:Path) { "$env:Path;$normalized" } else { $normalized }
  }
}

$useNightly = $Nightly.IsPresent -or (Test-TruthyEnv $env:DMC_NIGHTLY)
$useStable = $Stable.IsPresent
$skipPath = $NoPathModify.IsPresent -or (Test-TruthyEnv $env:DMC_NO_PATH_MODIFY)

if ($useNightly -and $useStable) {
  throw '-Nightly and -Stable cannot be used together'
}

$asset = Get-DmcAssetName
$targetExe = Join-Path $InstallDir 'dmc.exe'

$existingExe = $null
$installedVer = ''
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
}

# Preserve an existing nightly installation's channel unless explicitly overridden.
$channel = if ($useNightly) {
  'nightly'
} elseif ($useStable) {
  'stable'
} elseif ($installedVer -like '*-nightly*') {
  'nightly'
} else {
  'stable'
}

if ($Version -eq 'latest') {
  if ($DownloadBaseUrl) {
    throw '-Version must be pinned when using -DownloadBaseUrl'
  }
  if ($channel -eq 'nightly') {
    $apiUrl = "https://api.github.com/repos/$ReleaseRepo/releases?per_page=30"
    $releases = Invoke-RestMethod -Uri $apiUrl -Headers @{ 'User-Agent' = 'dmc-bootstrap' }
    $release = $releases | Where-Object { (-not $_.draft) -and $_.prerelease -and ($_.tag_name -like '*-nightly*') } | Select-Object -First 1
    if (-not $release -or -not $release.tag_name) {
      throw "Failed to resolve latest nightly release tag from $apiUrl"
    }
    $targetTag = [string]$release.tag_name
  } else {
    $apiUrl = "https://api.github.com/repos/$ReleaseRepo/releases/latest"
    try {
      $release = Invoke-RestMethod -Uri $apiUrl -Headers @{ 'User-Agent' = 'dmc-bootstrap' }
    } catch {
      throw "Failed to resolve latest stable release from $apiUrl (pass -Nightly or set `$env:DMC_NIGHTLY='1' to install the latest nightly prerelease): $($_.Exception.Message)"
    }
    if (-not $release.tag_name) {
      throw "Failed to resolve latest stable release tag from $apiUrl"
    }
    $targetTag = [string]$release.tag_name
  }
} else {
  if ($Version.StartsWith('v')) {
    $targetTag = $Version
  } else {
    $targetTag = "v$Version"
  }
}

$targetVer = Normalize-DmcVersion $targetTag
$needInstall = $true

if ($existingExe -and ($installedVer -eq $targetVer)) {
  Write-Output "dmc $targetVer is already installed at $existingExe; skipping download."
  $targetExe = $existingExe
  $needInstall = $false
}

$baseUrl = if ($DownloadBaseUrl) {
  $DownloadBaseUrl.TrimEnd('/')
} else {
  "https://github.com/$ReleaseRepo/releases/download/$targetTag"
}

if ($DryRun) {
  if ($needInstall) {
    Write-Output "dry-run: would download $baseUrl/$asset and verify SHA256SUMS.txt"
    Write-Output "dry-run: would install to $targetExe"
  }
  if ($RepoUrl) {
    Write-Output "dry-run: would run $targetExe init $RepoUrl"
  }
  exit 0
}

if ($needInstall) {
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
    $stagedExe = Join-Path $InstallDir 'dmc.exe.new'
    if (Test-Path -LiteralPath $stagedExe) {
      Remove-Item -LiteralPath $stagedExe -Force -ErrorAction SilentlyContinue
    }
    try {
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
    } finally {
      if (Test-Path -LiteralPath $stagedExe) {
        Remove-Item -LiteralPath $stagedExe -Force -ErrorAction SilentlyContinue
      }
    }

    Write-Output "installed dmc $targetVer to $targetExe"
  } finally {
    Remove-Item -Recurse -Force -LiteralPath $tmpDir -ErrorAction SilentlyContinue
  }
}

if (-not $skipPath) {
  Ensure-DirInUserAndSessionPath (Split-Path -Parent $targetExe)
}

if ($RepoUrl) {
  & $targetExe init $RepoUrl
  if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
  }
  Write-Output "Next steps: run 'dmc diff' to review changes, then 'dmc sync' to converge this Machine."
}
