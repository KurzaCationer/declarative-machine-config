$ErrorActionPreference = 'Stop'

cargo build --bin dmc
$dmc = Join-Path $PWD 'target\debug\dmc.exe'
$tmp = New-Item -ItemType Directory -Path (Join-Path $env:TEMP "dmc-smoke-$([guid]::NewGuid())")
try {
  & $dmc --version
  & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke init --yes
  & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') validate --strict
  $json = & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke status --format json
  $parsed = $json | ConvertFrom-Json
  if (-not $parsed.state) { throw "Missing state in SyncStatus JSON" }

  # Milestone 2 smoke: dirs, git repo (clone + preserve on prune), HKCU registry, user env, task, hook.
  $regKey = "HKCU\Software\dmc-ci-smoke-$([guid]::NewGuid())"
  $envName = "DMC_CI_SMOKE_$([guid]::NewGuid().ToString('N').Substring(0,8))"
  $origin = Join-Path $tmp 'origin.git'
  $seed = Join-Path $tmp 'seed'
  $checkout = Join-Path $tmp 'checkout'
  $newDir = Join-Path $tmp 'new-dir'
  $hookLog = Join-Path $tmp 'hook.log'
  git init --bare $origin
  git clone $origin $seed
  git -C $seed config user.email "ci@example.com"
  git -C $seed config user.name "CI"
  Set-Content -Path (Join-Path $seed 'README.md') -Value 'hello'
  git -C $seed add README.md
  git -C $seed commit -m "init"
  git -C $seed push origin HEAD:main
  git -C $origin symbolic-ref HEAD refs/heads/main
  $manifest = @"
id = "win-smoke"
os = "windows"
distro = "windows11"
arch = "x86_64"
features = ["base"]
[[directories]]
path = "$($newDir.Replace('\', '/'))"
[[git_repos]]
url = "$($origin.Replace('\', '/'))"
target = "$($checkout.Replace('\', '/'))"
update = "ff-only"
[os_settings]
[[os_settings.registry]]
key = "$($regKey.Replace('\', '\\'))"
name = "SmokeVal"
value_type = "string"
value = "ok"
[[os_settings.env]]
name = "$envName"
value = "yes"
scope = "user"
[[hooks]]
name = "win-hook"
watch = ["directory:*", "os-registry:*"]
command = "echo fired>>\"$($hookLog.Replace('\', '\\'))\""
"@
  $manifestPath = Join-Path $tmp 'repo\machines\win-smoke.toml'
  Set-Content -Path $manifestPath -Value $manifest
  try {
    & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') validate --strict
    & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke sync --no-pull --yes
    if (-not (Test-Path $newDir)) { throw "Expected managed directory to be created" }
    if (-not (Test-Path (Join-Path $checkout '.git'))) { throw "Expected git repo clone" }
    if (@(Get-Content $hookLog).Count -ne 1) { throw "Expected hook to fire exactly once" }
    reg query $regKey /v SmokeVal | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Expected HKCU registry value to exist" }
    reg query HKCU\Environment /v $envName | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Expected user env var to exist" }

    # Prune removes tool-created dir, HKCU value, user env, and preserves git checkout!
    Set-Content -Path $manifestPath -Value "id = `"win-smoke`"`nos = `"windows`"`ndistro = `"windows11`"`narch = `"x86_64`"`nfeatures = [`"base`"]`n"
    & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke sync --no-pull --yes
    if (Test-Path $newDir) { throw "Expected empty orphan directory to be pruned" }
    if (-not (Test-Path (Join-Path $checkout '.git'))) { throw "Expected git checkout to be preserved" }
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    reg query $regKey /v SmokeVal 2>$null | Out-Null
    $regExit = $LASTEXITCODE
    reg query HKCU\Environment /v $envName 2>$null | Out-Null
    $envExit = $LASTEXITCODE
    $ErrorActionPreference = $prevEap
    if ($regExit -eq 0) { throw "Expected tool-created registry value to be pruned" }
    if ($envExit -eq 0) { throw "Expected tool-created env var to be pruned" }
    & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke doctor | Out-Null

    # Milestone 3 smoke: tray check/pause/resume/render/install --dry-run, tray --once, Tier-2 doctor entries,
    # idempotent scripts/install.ps1 (zero redownloads on matching version), and self-update.
    $winRender = & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke tray render --target windows --interval-minutes 15 | Out-String
    if ($winRender -notmatch 'dmc-tray\.lnk' -or $winRender -notmatch 'SW_SHOWMINNOACTIVE' -or $winRender -match 'LogonTrigger') { throw "Invalid Windows autostart render output: $winRender" }
    $dryInstall = & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke tray install --dry-run | Out-String
    if ($dryInstall -notmatch 'Startup shortcut') { throw "Unexpected tray install dry-run output: $dryInstall" }
    $checkJson = & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke tray check --format json | Out-String
    if (-not ($checkJson | ConvertFrom-Json).state) { throw "Missing state from tray check" }
    if (-not (Test-Path (Join-Path $tmp 'state\status.json'))) { throw "Missing cached status.json" }
    & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke tray pause | Out-Null
    $skipped = & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke tray check --if-unpaused | Out-String
    if ($skipped -notmatch 'paused') { throw "Expected paused check to skip" }
    $trayJson = & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke tray --once | Out-String | ConvertFrom-Json
    if (-not $trayJson.paused) { throw "Expected tray --once to reflect paused state" }
    & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke tray resume | Out-Null
    $doctorOut = & $dmc --repo-dir (Join-Path $tmp 'repo') --state-dir (Join-Path $tmp 'state') --machine win-smoke doctor | Out-String
    foreach ($prov in @('apt', 'dnf', 'flatpak', 'brew')) {
      if ($doctorOut -notmatch "provider $prov`:") { throw "Missing provider $prov in doctor output" }
    }

    $relDir = New-Item -ItemType Directory -Path (Join-Path $tmp 'release')
    $instDir = New-Item -ItemType Directory -Path (Join-Path $tmp 'install-bin')
    $assetName = 'dmc-x86_64-pc-windows-msvc.exe'
    $assetFile = Join-Path $relDir $assetName
    Copy-Item $dmc $assetFile
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $assetFile).Hash.ToLowerInvariant()
    Set-Content -Path (Join-Path $relDir 'SHA256SUMS.txt') -Value "$hash  $assetName"
    $reqLog = Join-Path $tmp 'req.log'
    $portFile = Join-Path $tmp 'port'
    $srvJob = Start-Job -ScriptBlock {
      param($root, $logPath, $portFile)
      $tcp = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
      $tcp.Start()
      $port = $tcp.LocalEndpoint.Port
      $tcp.Stop()
      Set-Content -Path $portFile -Value "$port"
      $listener = [System.Net.HttpListener]::new()
      $listener.Prefixes.Add("http://127.0.0.1:$port/")
      $listener.Start()
      try {
        while ($listener.IsListening) {
          $ctx = $listener.GetContext()
          $path = $ctx.Request.Url.AbsolutePath.TrimStart('/')
          Add-Content -Path $logPath -Value $path
          $full = Join-Path $root $path
          if (Test-Path -LiteralPath $full) {
            $bytes = [System.IO.File]::ReadAllBytes($full)
            $ctx.Response.StatusCode = 200
            $ctx.Response.ContentLength64 = $bytes.Length
            $ctx.Response.OutputStream.Write($bytes, 0, $bytes.Length)
          } else {
            $ctx.Response.StatusCode = 404
          }
          $ctx.Response.Close()
        }
      } finally {
        $listener.Stop()
      }
    } -ArgumentList $relDir.FullName, $reqLog, $portFile
    try {
      while (-not (Test-Path $portFile)) { Start-Sleep -Milliseconds 100 }
      $port = (Get-Content $portFile).Trim()
      & .\scripts\install.ps1 -Version '0.1.0' -InstallDir $instDir.FullName -DownloadBaseUrl "http://127.0.0.1:$port" -NoPathModify
      $verOut = & (Join-Path $instDir 'dmc.exe') --version | Out-String
      if ($verOut -notmatch '0\.1\.0') { throw "Installed dmc version mismatch: $verOut" }
      $firstCount = @(Get-Content $reqLog).Count
      if ($firstCount -ne 2) { throw "Expected 2 downloads on first install, got $firstCount" }
      $secondOut = & .\scripts\install.ps1 -Version '0.1.0' -InstallDir $instDir.FullName -DownloadBaseUrl "http://127.0.0.1:$port" -NoPathModify | Out-String
      if ($secondOut -notmatch 'skipping download') { throw "Expected second install to skip download" }
      $secondCount = @(Get-Content $reqLog).Count
      if ($secondCount -ne $firstCount) { throw "Expected zero extra downloads on matching version" }
      $reinitOut = & .\scripts\install.ps1 -Version '0.1.0' -InstallDir $instDir.FullName -DownloadBaseUrl "http://127.0.0.1:$port" -RepoUrl 'https://example.invalid/dmc-state' -DryRun -NoPathModify | Out-String
      if ($reinitOut -notmatch 'skipping download' -or $reinitOut -notmatch 'would run .* init https://example\.invalid/dmc-state') { throw "Expected dry-run re-init on existing version: $reinitOut" }
      $selfExe = Join-Path $tmp 'self-updated-dmc.exe'
      $updOut = & $dmc self-update --version 0.2.0 --base-url "http://127.0.0.1:$port" --target-exe $selfExe | Out-String
      if ($updOut -notmatch '0\.1\.0 -> 0\.2\.0') { throw "Unexpected self-update output: $updOut" }
      if (-not (Test-Path $selfExe)) { throw "Expected self-updated binary to exist" }

      # Destroy smoke: sync a managed directory, destroy (removing resources, repo, and local state), and re-init fresh.
      $destroyRepo = Join-Path $tmp 'destroy-repo'
      $destroyState = Join-Path $tmp 'destroy-state'
      $destroyDir = Join-Path $tmp 'destroy-dir'
      & $dmc --repo-dir $destroyRepo --state-dir $destroyState --machine win-destroy init --yes
      $destroyManifest = @"
id = "win-destroy"
os = "windows"
distro = "windows11"
arch = "x86_64"
features = ["base"]
[[directories]]
path = "$($destroyDir.Replace('\', '/'))"
"@
      Set-Content -Path (Join-Path $destroyRepo 'machines\win-destroy.toml') -Value $destroyManifest
      & $dmc --repo-dir $destroyRepo --state-dir $destroyState --machine win-destroy sync --no-pull --yes
      if (-not (Test-Path $destroyDir)) { throw "Expected managed directory before destroy" }
      $dryDestroy = & $dmc --repo-dir $destroyRepo --state-dir $destroyState destroy --dry-run | Out-String
      if ($dryDestroy -notmatch 'delete local State Repository') { throw "Unexpected destroy dry-run output: $dryDestroy" }
      if (-not (Test-Path $destroyDir)) { throw "Expected dry-run destroy not to remove directory" }
      & $dmc --repo-dir $destroyRepo --state-dir $destroyState destroy --yes
      if (Test-Path $destroyDir) { throw "Expected managed directory to be removed by destroy" }
      if (Test-Path $destroyRepo) { throw "Expected local State Repository to be deleted by destroy" }
      if (Test-Path $destroyState) { throw "Expected empty local state directory to be removed by destroy" }
      & $dmc --repo-dir $destroyRepo --state-dir $destroyState --machine win-destroy init --yes
      if (-not (Test-Path (Join-Path $destroyRepo 'machines\win-destroy.toml'))) { throw "Expected fresh init after destroy to succeed" }
    } finally {
      Stop-Job $srvJob -ErrorAction SilentlyContinue
      Remove-Job $srvJob -Force -ErrorAction SilentlyContinue
    }
  } finally {
    $ErrorActionPreference = 'Continue'
    reg delete $regKey /f 2>$null | Out-Null
    reg delete HKCU\Environment /v $envName /f 2>$null | Out-Null
    $global:LASTEXITCODE = 0
  }
} finally {
  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
