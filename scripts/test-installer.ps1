param([Parameter(Mandatory)][string]$Installer)
$ErrorActionPreference = 'Stop'
$Installer = (Resolve-Path -LiteralPath $Installer).Path
$config = Get-Content src-tauri/tauri.conf.json -Raw | ConvertFrom-Json
$version = $config.version
$product = 'Everglow Installer Test'
$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$product"
$productKey = "HKCU:\Software\$product\$product"
$installDir = Join-Path $env:LOCALAPPDATA $product
$dataDir = Join-Path $env:LOCALAPPDATA 'com.everglow.installer-test'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) "$product.lnk"
if ((Test-Path $uninstallKey) -or (Test-Path $installDir) -or (Test-Path $dataDir)) {
  throw 'Installer test fixture already exists; refusing to overwrite it.'
}
if ([Diagnostics.FileVersionInfo]::GetVersionInfo($Installer).ProductName -ne $product) {
  throw 'Only the isolated installer-test.json build can run in this test.'
}
function Assert($condition, $message) {
  if (-not $condition) { throw $message }
  Write-Output "PASS: $message"
}
function RunInstaller([string]$arguments, [int]$expected = 0) {
  $process = Start-Process -FilePath $Installer -ArgumentList $arguments -WindowStyle Hidden -PassThru
  if (-not $process.WaitForExit(120000)) { $process.Kill(); throw 'Installer timed out' }
  Assert ($process.ExitCode -eq $expected) "Installer $arguments exits $expected (actual $($process.ExitCode))"
}
try {
  RunInstaller '/S'
  Assert ((Get-ItemProperty $uninstallKey).DisplayVersion -eq $version) 'Fresh installation registers the version'
  Assert (Test-Path (Join-Path $installDir 'everglow-desktop.exe')) 'Fresh installation copies the app'
  Assert (Test-Path $shortcut) 'Fresh installation creates the Start menu shortcut'
  # Audit follow-up F1: the installed resource tree, not just the exe. The
  # release binary loads the extension from resource_dir()/ubol — the path
  # the debug/E2E suite never exercises — so assert the tree the installer
  # actually placed matches the vendored tree (excluding the
  # runtime-generated `_metadata/` cache, which regenerates on first run).
  $installedUbol = Join-Path $installDir 'ubol'
  Assert (Test-Path (Join-Path $installedUbol 'manifest.json')) 'Fresh installation ships the bundled extension manifest'
  # FullName comparisons are exact on the CI runner (case included, via
  # .NET string equality), so both sides go through the same normalization:
  # path made relative to its root, separators unified, lowercased.
  $toRelative = {
    param([string]$full, [string]$root)
    $prefix = $root.TrimEnd('\') + '\'
    if ($full.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
      $full.Substring($prefix.Length).Replace('\', '/').ToLowerInvariant()
    } else {
      $full.Replace('\', '/').ToLowerInvariant()
    }
  }
  # Resolve-Path first (review D2): Join-Path keeps a literal ..\ segment
  # whose length does not match Get-ChildItem's normalized FullNames, which
  # garbled the old Substring arithmetic and defeated the _metadata
  # exclusion. Expected = shipped set, not every vendor file: LICENSE.txt
  # and README.md at the vendored root have no tauri.conf.json resources
  # entry and never ship, and _metadata/ is runtime-generated.
  $vendorUbol = (Resolve-Path (Join-Path $PSScriptRoot '..\vendor\ubol')).Path
  $installedRoot = (Resolve-Path $installedUbol).Path
  $expected = @(Get-ChildItem -LiteralPath $vendorUbol -Recurse -File |
    Where-Object { $_.FullName -notmatch [regex]::Escape((Join-Path $vendorUbol '_metadata')) } |
    Where-Object { $_.FullName -notin @((Join-Path $vendorUbol 'LICENSE.txt'), (Join-Path $vendorUbol 'README.md')) } |
    ForEach-Object { & $toRelative $_.FullName $vendorUbol })
  $shippedSet = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
  Get-ChildItem -LiteralPath $installedRoot -Recurse -File |
    ForEach-Object { [void]$shippedSet.Add((& $toRelative $_.FullName $installedRoot)) }
  $missing = @($expected | Where-Object { -not $shippedSet.Contains($_) })
  Assert ($missing.Count -eq 0) "Fresh installation ships the complete bundled extension tree (missing: $($missing -join ', '))"
  $shortcutHash = (Get-FileHash -LiteralPath $shortcut).Hash
  New-Item -ItemType Directory -Path $dataDir | Out-Null
  $marker = Join-Path $dataDir 'fake-session.txt'
  Set-Content -LiteralPath $marker -Value 'fake session only'
  $markerHash = (Get-FileHash -LiteralPath $marker).Hash

  # An invalid old uninstaller command makes uninstall-before-install fail.
  Set-ItemProperty $uninstallKey -Name DisplayVersion -Value '0.3.0'
  Set-ItemProperty $uninstallKey -Name UninstallString -Value ('"' + (Join-Path $installDir 'must-not-run.exe') + '"')
  RunInstaller '/P'
  Assert ((Get-ItemProperty $uninstallKey).DisplayVersion -eq $version) 'Passive upgrade replaces the registered older version'
  Assert ((Get-FileHash -LiteralPath $marker).Hash -eq $markerHash) 'Upgrade preserves fake session data'
  Assert ((Get-FileHash -LiteralPath $shortcut).Hash -eq $shortcutHash) 'Upgrade preserves the existing shortcut'
  Assert ((Get-ItemProperty $productKey).'(default)' -eq $installDir) 'Upgrade preserves the installation directory'

  Set-ItemProperty $uninstallKey -Name UninstallString -Value ('"' + (Join-Path $installDir 'must-not-run.exe') + '"')
  RunInstaller '/S /UPDATE'
  Assert ((Get-FileHash -LiteralPath $marker).Hash -eq $markerHash) 'Same-version repair preserves fake session data without an old uninstaller'

  $exeHash = (Get-FileHash -LiteralPath (Join-Path $installDir 'everglow-desktop.exe')).Hash
  Set-ItemProperty $uninstallKey -Name DisplayVersion -Value '99.0.0'
  RunInstaller '/S /UPDATE' 1638
  Assert ((Get-ItemProperty $uninstallKey).DisplayVersion -eq '99.0.0') 'Downgrade is refused before changing registration'
  Assert ((Get-FileHash -LiteralPath (Join-Path $installDir 'everglow-desktop.exe')).Hash -eq $exeHash) 'Downgrade leaves installed files intact'

  # Audit R-3: seed the runtime-generated extension cache tree the way a
  # real first run would (WebView2 writes ubol/_metadata/generated_*),
  # then uninstall for real and assert the install dir is fully gone —
  # before the installer fix, the non-recursive ancestor RMDir failed on
  # the non-empty dirs and left ubol/_metadata/… behind, which the old
  # fixture masked by recursively removing the install dir itself.
  $seededMetadata = Join-Path $installDir 'ubol\_metadata\generated_indexed_rulesets'
  New-Item -ItemType Directory -Path $seededMetadata -Force | Out-Null
  Set-Content -LiteralPath (Join-Path $seededMetadata 'seeded-cache.bin') -Value 'runtime cache'
  # Route through the registered UninstallString via cmd — quoting
  # preserved, so the path splits correctly even with spaces.
  # Launching $INSTDIR\uninstall.exe directly runs the uninstaller
  # from its own install dir (CI 49177609324: exit 0, whole tree left);
  # the first routing attempt (49179298862) still left everything
  # because it dropped the quotes around the exe path and Start-Process
  # split on the space in "Everglow Installer Test".
  #
  # CI 49185892035: even quoted through cmd /c, the uninstall exited 0
  # in <1 s with the whole tree intact and an EMPTY uninstall log —
  # the launcher process returned before the uninstaller body ran
  # (Start-Process/cmd returned cmd's exit, the real uninstaller is a
  # grandchild still working or already exited via the temp-copy
  # self-delete dance). Wait for the uninstall REGISTRY KEY to vanish
  # (the section removes it at the end) before asserting the tree —
  # that is the completion signal, not the launcher's exit code.
  $uninstallString = (Get-ItemProperty $uninstallKey).UninstallString
  Assert ($uninstallString -match 'uninstall\.exe') "Registered uninstall string points at the uninstaller: $uninstallString"
  $uninstallLog = Join-Path $env:TEMP 'everglow-uninstall.log'
  Remove-Item -LiteralPath $uninstallLog -Force -ErrorAction SilentlyContinue
  $u = Start-Process -FilePath 'cmd.exe' -ArgumentList "/c $uninstallString /S" -WindowStyle Hidden -RedirectStandardOutput $uninstallLog -PassThru
  if (-not $u.WaitForExit(120000)) { $u.Kill(); throw 'Production-path uninstall timed out' }
  if (Test-Path -LiteralPath $uninstallLog) { Write-Output "UNINSTALL LOG:`n$(Get-Content -LiteralPath $uninstallLog -Raw)" }
  $uninstallDeadline = (Get-Date).AddSeconds(60)
  while ((Test-Path $uninstallKey) -and (Get-Date) -lt $uninstallDeadline) { Start-Sleep -Milliseconds 500 }
  Assert (-not (Test-Path $uninstallKey)) 'Production-path uninstall removed the registration key'
  Assert ($u.ExitCode -eq 0) "Production-path uninstall exits 0 (actual $($u.ExitCode))"
  # CI failures 49172588090 + 49175397051 (intermittent): the uninstall
  # exits 0 but the install dir still exists on the immediate read —
  # RMDir /REBOOTOK and AV/indexing lag can leave the (now empty) dir
  # momentarily visible after WaitForExit. Poll briefly; a genuinely
  # leftover NON-EMPTY tree (the R-3 bug) still fails: only an empty
  # dir may linger, and only for the settle window.
  $deadline = (Get-Date).AddSeconds(15)
  while ((Test-Path -LiteralPath $installDir) -and (Get-Date) -lt $deadline) {
    $remaining = @(Get-ChildItem -LiteralPath $installDir -Recurse -Force -ErrorAction SilentlyContinue)
    if ($remaining.Count -gt 0) { break }
    Start-Sleep -Milliseconds 250
  }
  $leftovers = @()
  if (Test-Path -LiteralPath $installDir) { $leftovers = @(Get-ChildItem -LiteralPath $installDir -Recurse -Force -ErrorAction SilentlyContinue) }
  Assert ($leftovers.Count -eq 0) "Uninstall removes the whole install dir including runtime-generated ubol/_metadata (left: $($leftovers.FullName -join ', '))"
} finally {
  # Every fixture path is fixed above; never touch the real Everglow installation.
  # Cleanup failure must warn, not throw: a throw here would mask the real
  # assertion failure (same pattern test-desktop.mjs/verify-live.mjs guard).
  try {
    if (Test-Path (Join-Path $installDir 'uninstall.exe')) {
      $cleanup = Start-Process -FilePath (Join-Path $installDir 'uninstall.exe') -ArgumentList '/S' -WindowStyle Hidden -PassThru
      if (-not $cleanup.WaitForExit(30000)) { $cleanup.Kill(); Write-Warning 'Test uninstaller cleanup timed out' }
      elseif ($cleanup.ExitCode -ne 0) { Write-Warning "Test uninstaller cleanup failed: $($cleanup.ExitCode)" }
    }
    foreach ($path in @($installDir, $dataDir)) {
      $resolved = [IO.Path]::GetFullPath($path)
      if ($resolved -notin @((Join-Path $env:LOCALAPPDATA $product), (Join-Path $env:LOCALAPPDATA 'com.everglow.installer-test'))) {
        Write-Warning "Unexpected fixture cleanup path: $resolved"
        continue
      }
      if (Test-Path -LiteralPath $resolved) { Remove-Item -LiteralPath $resolved -Recurse -Force }
    }
    if (Test-Path $productKey) { Remove-Item -LiteralPath $productKey -Recurse -Force }
  } catch {
    Write-Warning "Installer test cleanup failed: $_"
  }
  # The uninstaller normally removes this key; if it was missing/failed, remove
  # it here so the fixture never blocks reruns at the guard above (B6/D3).
  # Audit L-1: this ran outside the try/catch above — a throw here (locked
  # key) replaced the real assertion failure. Warn, never throw.
  try {
    if (Test-Path $uninstallKey) { Remove-Item -LiteralPath $uninstallKey -Recurse -Force }
  } catch {
    Write-Warning "Installer test fixture uninstall-key cleanup failed: $_"
  }
}
