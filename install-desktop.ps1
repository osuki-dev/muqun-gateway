#!/usr/bin/env pwsh
# Single, source-free Windows installer for published Muqun Desktop packages.
#
#   powershell -c "irm https://muqun.dev/desktop.ps1 | iex"
#
# Also bundled inside installed Desktop packages (`share\muqun-desktop\installers\`)
# for `--gateway-only` first-launch Gateway provisioning and `--tag desktop-vX.Y.Z`
# in-app Desktop self-updates.

$ErrorActionPreference = "Stop"
try {
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {}
$script:InstallerFilePath = $PSCommandPath

function Exit-DesktopInstaller([int]$Code, [string]$ErrMsg = "") {
  $global:LASTEXITCODE = $Code
  if (-not [string]::IsNullOrEmpty($script:InstallerFilePath)) {
    exit $Code
  }
  if ($Code -ne 0) {
    throw $(if ($ErrMsg) { $ErrMsg } else { "Muqun Desktop installer exited with code $Code." })
  }
}

function Write-Die([string]$Message) {
  [Console]::Error.WriteLine("Muqun installer: $Message")
  Exit-DesktopInstaller 1 $Message
}

function Write-GuiProgress([string]$EventText) {
  if ($env:MUQUN_INSTALL_PROGRESS -eq "1") {
    [Console]::Error.WriteLine("MUQUN_PROGRESS $EventText")
  }
}

& {
if ($args.Count -ge 1 -and ($args[0] -eq "--help" -or $args[0] -eq "-h" -or $args[0] -eq "-Help")) {
  Write-Output @"
Usage: pwsh install-desktop.ps1 [--channel stable|preview] [--tag desktop-vVERSION]
       pwsh C:\path\to\packaged\install-desktop.ps1 --gateway-only

Install a released Windows x86_64 Muqun Desktop package (Windows 10 1809+ / Windows 11).
The default channel is stable. Gateway provisioning uses the packaged PowerShell installer.
"@
  $global:LASTEXITCODE = 0
  return
}

if ($args.Count -ge 1 -and $args[0] -eq "--gateway-only") {
  if ($args.Count -ne 1) {
    [Console]::Error.WriteLine("--gateway-only takes no other arguments")
    Exit-DesktopInstaller 2 "--gateway-only takes no other arguments"
    return
  }

  function Test-GatewayStateDir([string]$DirPath) {
    if (-not $DirPath) { return $false }
    foreach ($item in @("config.json", "local-client.json", "pairing.json", "gateway.lock")) {
      if (Test-Path -LiteralPath (Join-Path $DirPath $item)) { return $true }
    }
    return $false
  }

  function Test-ExistingGateway {
    if ($env:MUQUN_LOCAL_GATEWAY -and (Test-Path -LiteralPath $env:MUQUN_LOCAL_GATEWAY -PathType Leaf)) {
      return $true
    }
    foreach ($dir in @($env:MUQUN_GATEWAY_CONFIG_DIR, $env:MUQUN_GATEWAY_STATE_DIR, $env:HERDR_PLUGIN_CONFIG_DIR, $env:HERDR_PLUGIN_STATE_DIR)) {
      if (Test-GatewayStateDir $dir) { return $true }
    }
    foreach ($bin in @("muqun-gateway.exe", "herdr-gateway.exe", "muqun-gateway", "herdr-gateway")) {
      if (Get-Command $bin -ErrorAction SilentlyContinue) { return $true }
    }
    $defaultInstallDir = if ($env:MUQUN_GATEWAY_INSTALL_DIR) {
      $env:MUQUN_GATEWAY_INSTALL_DIR
    } elseif ($env:LOCALAPPDATA) {
      Join-Path $env:LOCALAPPDATA "Programs\muqun-gateway\bin"
    } else {
      Join-Path $HOME ".local\bin"
    }
    foreach ($exe in @("muqun-gateway.exe", "herdr-gateway.exe")) {
      if (Test-Path -LiteralPath (Join-Path $defaultInstallDir $exe) -PathType Leaf) { return $true }
    }
    foreach ($base in @($env:APPDATA, $env:LOCALAPPDATA)) {
      if (-not $base) { continue }
      foreach ($name in @("muqun-gateway", "herdr-gateway")) {
        if (Test-GatewayStateDir (Join-Path $base $name)) { return $true }
      }
    }
    if (Get-Process -Name "muqun-gateway", "herdr-gateway" -ErrorAction SilentlyContinue) {
      return $true
    }
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
      & schtasks.exe /Query /TN "dev.osuki.muqun-gateway" 2>$null | Out-Null
      if ($LASTEXITCODE -eq 0) { return $true }
    } catch {} finally {
      $ErrorActionPreference = $prevEap
    }
    return $false
  }

  if (Test-ExistingGateway) {
    Write-Output "Existing Gateway installation or service detected. Keeping its manager and configuration."
    $global:LASTEXITCODE = 0
    return
  }

  $ScriptPath = $script:InstallerFilePath
  if (-not $ScriptPath -or -not (Test-Path -LiteralPath $ScriptPath -PathType Leaf)) {
    Write-Die "Run --gateway-only from the installed Desktop package."
  }
  $HelperDir = Split-Path -Parent $ScriptPath
  $Helper = Join-Path $HelperDir "install.ps1"
  if (-not (Test-Path -LiteralPath $Helper -PathType Leaf)) {
    Write-Die "Gateway installer missing; use powershell -c `"irm https://muqun.dev/gateway.ps1 | iex`""
  }
  $GatewayChannel = "stable"
  $VersionFile = Join-Path $HelperDir "VERSION"
  if (Test-Path -LiteralPath $VersionFile -PathType Leaf) {
    $pkgVer = (Get-Content -LiteralPath $VersionFile -TotalCount 1).Trim()
    if ($pkgVer -like "*-preview.*") { $GatewayChannel = "preview" }
  }
  if ($env:MUQUN_GATEWAY_CHANNEL) {
    if ($env:MUQUN_GATEWAY_CHANNEL -ne "stable" -and $env:MUQUN_GATEWAY_CHANNEL -ne "preview") {
      [Console]::Error.WriteLine("MUQUN_GATEWAY_CHANNEL must be stable or preview")
      Exit-DesktopInstaller 2 "MUQUN_GATEWAY_CHANNEL must be stable or preview"
      return
    }
    $GatewayChannel = $env:MUQUN_GATEWAY_CHANNEL
  }
  Write-Output "Installing $GatewayChannel Gateway using its official Windows installer."
  & $Helper --channel $GatewayChannel
  Exit-DesktopInstaller $LASTEXITCODE
  return
}

$Channel = ""
$Tag = ""
$NoPathUpdate = $false
$NoShortcuts = $false
$NoRegisterInstallation = $false
$DownloadWithoutCurl = $false

for ($i = 0; $i -lt $args.Count; $i++) {
  $arg = [string]$args[$i]
  switch -Regex ($arg) {
    '^(-Channel|--channel)$' {
      if ($i + 1 -ge $args.Count) { Write-Die "Expected a channel" }
      $i++
      $Channel = [string]$args[$i]
      if ($Channel -ne "stable" -and $Channel -ne "preview") { Write-Die "Expected stable or preview" }
    }
    '^(-Tag|--tag)$' {
      if ($i + 1 -ge $args.Count) { Write-Die "Expected a Desktop tag" }
      $i++
      $Tag = [string]$args[$i]
      if (-not $Tag) { Write-Die "Expected a Desktop tag" }
    }
    '^--without-gateway$' {
      # Compatibility flag; Desktop installation never installs Gateway eagerly until first launch.
    }
    '^(-NoPathUpdate|--no-path-update)$' { $NoPathUpdate = $true }
    '^(-NoShortcuts|--no-shortcuts)$' { $NoShortcuts = $true }
    '^(-NoRegisterInstallation|--no-register)$' { $NoRegisterInstallation = $true }
    '^(-DownloadWithoutCurl|--no-curl)$' { $DownloadWithoutCurl = $true }
    default { Write-Die "Unknown argument: $arg" }
  }
}

$Arch = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment' -ErrorAction SilentlyContinue).PROCESSOR_ARCHITECTURE
if (-not $Arch) { $Arch = $env:PROCESSOR_ARCHITECTURE }
if ($Arch -ne "AMD64" -and $Arch -ne "ARM64") {
  Write-Die "Unsupported Desktop platform: Windows $Arch (requires 64-bit Windows)"
}
$MinBuild = 17763
$WinVer = [System.Environment]::OSVersion.Version
if ($WinVer.Major -lt 10 -or ($WinVer.Major -eq 10 -and $WinVer.Build -lt $MinBuild)) {
  Write-Die "Muqun Desktop requires Windows 10 1809 (build $MinBuild) or newer."
}

$Dest = if ($env:PREFIX) {
  $env:PREFIX
} elseif ($env:MUQUN_DESKTOP_INSTALL_DIR) {
  $env:MUQUN_DESKTOP_INSTALL_DIR
} elseif ($env:LOCALAPPDATA) {
  Join-Path $env:LOCALAPPDATA "Programs\muqun-desktop"
} else {
  Join-Path $HOME ".muqun-desktop"
}

function Publish-Env {
  try {
    if (-not ("MuqunDesktopWin32.NativeMethods" -as [Type])) {
      Add-Type -Namespace MuqunDesktopWin32 -Name NativeMethods -MemberDefinition @"
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(
    IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
    uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
"@
    }
    $result = [UIntPtr]::Zero
    [MuqunDesktopWin32.NativeMethods]::SendMessageTimeout(
      [IntPtr]0xffff, 0x1a, [UIntPtr]::Zero, "Environment", 2, 5000, [ref]$result
    ) | Out-Null
  } catch {}
}

function Get-UserEnvRaw([string]$Key) {
  $reg = Get-Item -Path 'HKCU:'
  $envKey = $reg.OpenSubKey('Environment')
  if ($null -eq $envKey) { return $null }
  try {
    return $envKey.GetValue($Key, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
  } finally {
    $envKey.Close()
  }
}

function Set-UserEnvRaw([string]$Key, [string]$Value) {
  $reg = Get-Item -Path 'HKCU:'
  $envKey = $reg.OpenSubKey('Environment', $true)
  if ($null -eq $envKey) { $envKey = $reg.CreateSubKey('Environment') }
  try {
    $kind = if ($Value.Contains('%')) {
      [Microsoft.Win32.RegistryValueKind]::ExpandString
    } elseif ($null -ne $envKey.GetValue($Key)) {
      $envKey.GetValueKind($Key)
    } else {
      [Microsoft.Win32.RegistryValueKind]::String
    }
    $envKey.SetValue($Key, $Value, $kind)
  } finally {
    $envKey.Close()
  }
  Publish-Env
}

function Invoke-CheckedDownload([string[]]$Urls, [string]$OutFile, [int64]$MaxBytes, [bool]$ReportPackage = $false, [bool]$Quiet = $false) {
  foreach ($url in $Urls) {
    Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
    $ok = $false
    if (-not $DownloadWithoutCurl -and (Get-Command curl.exe -ErrorAction SilentlyContinue)) {
      if ($ReportPackage) { Write-GuiProgress "download 0 $MaxBytes" }
      $proto = if ($url -match '^http://(127\.0\.0\.1|localhost|\[::1\])[:/]') { "=http,https" } else { "=https" }
      $curlArgs = @("-fsL", "--proto", $proto, "--proto-redir", $proto, "--retry", "2", "--connect-timeout", "15", "--max-time", "300", "--max-filesize", "$MaxBytes", "-o", $OutFile, $url)
      $prevEap = $ErrorActionPreference
      $ErrorActionPreference = 'Continue'
      try {
        & curl.exe @curlArgs 2>$null
        $curlExit = $LASTEXITCODE
      } finally {
        $ErrorActionPreference = $prevEap
      }
      if ($curlExit -eq 0 -and (Test-Path -LiteralPath $OutFile)) { $ok = $true }
    }
    if (-not $ok) {
      try {
        $prev = $global:ProgressPreference
        $global:ProgressPreference = 'SilentlyContinue'
        Invoke-RestMethod -Uri $url -OutFile $OutFile -TimeoutSec 300
        $global:ProgressPreference = $prev
        if (Test-Path -LiteralPath $OutFile) { $ok = $true }
      } catch {
        $ok = $false
      }
    }
    if ($ok) {
      $size = (Get-Item -LiteralPath $OutFile).Length
      if ($size -gt 0 -and $size -le $MaxBytes) {
        if ($ReportPackage) { Write-GuiProgress "download $size $MaxBytes" }
        return
      }
      Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
    }
  }
  if ($Quiet) {
    throw "Optional download unavailable: $($Urls[0])"
  }
  Write-Die "Cannot download $($Urls[0])"
}

$Api = if ($env:MUQUN_DESKTOP_RELEASE_API) {
  $env:MUQUN_DESKTOP_RELEASE_API.TrimEnd('/')
} else {
  "https://muqun.dev/api/releases/desktop"
}
$Repo = "osuki-dev/muqun-desktop"
$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("muqun-desktop." + [guid]::NewGuid().ToString("N").Substring(0, 12))
New-Item -ItemType Directory -Path $Tmp -Force | Out-Null

try {
  if (-not $Tag) {
    $effChannel = if ($Channel) { $Channel } else { "stable" }
    $verFile = Join-Path $Tmp "version"
    Invoke-CheckedDownload -Urls @("$Api/$effChannel/version") -OutFile $verFile -MaxBytes 256
    $Tag = "desktop-v" + (Get-Content -LiteralPath $verFile -Raw).Trim()
    $Channel = $effChannel
  }
  if ($Tag -notmatch '^desktop-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-preview\.[1-9][0-9]*)?$') {
    Write-Die "Invalid Desktop version"
  }
  $Lane = if ($Tag -like "*-preview.*") { "preview" } else { "stable" }
  if ($Channel -and $Channel -ne $Lane) {
    Write-Die "Tag and channel disagree"
  }
  $Version = $Tag.Substring("desktop-v".Length)
  $Archive = "muqun-desktop-windows-x86_64.zip"
  $Base = "$Api/$Tag"
  $GhBase = "https://github.com/$Repo/releases/download/$Tag"

  $ExpectedBytes = [int64]536870912
  $ExpectedDigest = $null
  $MetaFile = Join-Path $Tmp "metadata"
  try {
    Invoke-CheckedDownload -Urls @("$Base/$Archive.metadata") -OutFile $MetaFile -MaxBytes 512 -Quiet $true
    $metaParts = ((Get-Content -LiteralPath $MetaFile -Raw).Trim() -split '\s+')
    if ($metaParts.Count -ne 4 -or
        $metaParts[0] -notmatch '^[1-9][0-9]*$' -or [int64]$metaParts[0] -gt 536870912 -or
        $metaParts[2] -notmatch '^[1-9][0-9]*$' -or [int64]$metaParts[2] -gt 1024 -or
        $metaParts[1] -notmatch '^[0-9a-f]{64}$' -or
        $metaParts[3] -notmatch '^[0-9a-f]{64}$') {
      Write-Die "Invalid Desktop release metadata"
    }
    $ExpectedBytes = [int64]$metaParts[0]
    $ExpectedDigest = $metaParts[1]
    $ExpectedChecksumBytes = [int64]$metaParts[2]
    $ExpectedChecksumDigest = $metaParts[3]
  } catch {
    $ExpectedChecksumBytes = 1024
    $ExpectedChecksumDigest = $null
  }

  $ChecksumFile = Join-Path $Tmp "checksum"
  Invoke-CheckedDownload -Urls @("$Base/$Archive.sha256", "$GhBase/$Archive.sha256") -OutFile $ChecksumFile -MaxBytes $ExpectedChecksumBytes
  if ($ExpectedChecksumDigest) {
    $csLen = (Get-Item -LiteralPath $ChecksumFile).Length
    $csHash = (Get-FileHash -LiteralPath $ChecksumFile -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($csLen -ne $ExpectedChecksumBytes -or $csHash -ne $ExpectedChecksumDigest) {
      Write-Die "Checksum or size verification failed for $Archive.sha256"
    }
  }
  $csLine = (Get-Content -LiteralPath $ChecksumFile -Raw).Trim()
  if ($csLine -notmatch '^([0-9a-fA-F]{64})\s+\*?(\S+)$' -or $Matches[2] -ne $Archive) {
    Write-Die "Checksum verification failed for $Archive"
  }
  $SidecarDigest = $Matches[1].ToLowerInvariant()
  if ($ExpectedDigest -and $SidecarDigest -ne $ExpectedDigest) {
    Write-Die "Checksum verification failed for $Archive"
  }
  $ExpectedDigest = $SidecarDigest

  Write-Output "Downloading $Archive"
  $ArchivePath = Join-Path $Tmp $Archive
  Invoke-CheckedDownload -Urls @("$Base/$Archive", "$GhBase/$Archive") -OutFile $ArchivePath -MaxBytes $ExpectedBytes -ReportPackage $true
  Write-GuiProgress "verify"
  $ActualSize = (Get-Item -LiteralPath $ArchivePath).Length
  $ActualDigest = (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
  if (($ExpectedBytes -lt 536870912 -and $ActualSize -ne $ExpectedBytes) -or $ActualDigest -ne $ExpectedDigest) {
    Write-Die "Checksum or size verification failed for $Archive"
  }
  Write-Output "$Tag  $Archive  SHA-256 verified: $ActualDigest"

  Write-GuiProgress "install"
  if ($env:MUQUN_DESKTOP_REPLACE_VERSION) {
    $existingVerFile = Join-Path $Dest "share\muqun-desktop\installers\VERSION"
    if (-not (Test-Path -LiteralPath $existingVerFile -PathType Leaf)) {
      Write-Die "Desktop installation changed before replacement"
    }
    $currentOnDisk = (Get-Content -LiteralPath $existingVerFile -TotalCount 1).Trim()
    if ($currentOnDisk -ne $env:MUQUN_DESKTOP_REPLACE_VERSION) {
      Write-Die "Desktop installation changed ($currentOnDisk != $($env:MUQUN_DESKTOP_REPLACE_VERSION))"
    }
  }

  $ExtractDir = Join-Path $Tmp "extracted"
  $prevProgress = $global:ProgressPreference
  $global:ProgressPreference = 'SilentlyContinue'
  Expand-Archive -LiteralPath $ArchivePath -DestinationPath $ExtractDir -Force
  $global:ProgressPreference = $prevProgress

  $PkgRoot = Join-Path $ExtractDir "muqun-desktop-windows-x86_64"
  if (-not (Test-Path -LiteralPath $PkgRoot -PathType Container)) {
    $PkgRoot = $ExtractDir
  }
  $StagedVerFile = Join-Path $PkgRoot "share\muqun-desktop\installers\VERSION"
  $StagedExe = Join-Path $PkgRoot "bin\muqun-desktop.exe"
  if (-not (Test-Path -LiteralPath $StagedVerFile -PathType Leaf) -or -not (Test-Path -LiteralPath $StagedExe -PathType Leaf)) {
    Write-Die "Invalid Windows Desktop archive layout"
  }
  $StagedVer = (Get-Content -LiteralPath $StagedVerFile -TotalCount 1).Trim()
  if ($StagedVer -ne $Version) {
    Write-Die "staged Desktop version differs ($StagedVer != $Version)"
  }

  New-Item -ItemType Directory -Path (Join-Path $Dest "bin") -Force | Out-Null
  New-Item -ItemType Directory -Path (Join-Path $Dest "share\muqun-desktop\installers") -Force | Out-Null
  New-Item -ItemType Directory -Path (Join-Path $Dest "share\muqun-desktop\bundled-plugins\review-center") -Force | Out-Null

  $TargetExe = Join-Path $Dest "bin\muqun-desktop.exe"
  $OldExe = Join-Path $Dest "bin\.muqun-desktop.exe.old"
  Remove-Item -LiteralPath $OldExe -Force -ErrorAction SilentlyContinue
  if (Test-Path -LiteralPath $TargetExe -PathType Leaf) {
    try {
      Remove-Item -LiteralPath $TargetExe -Force -ErrorAction Stop
    } catch {
      # A live self-updating Desktop process locks its mapped .exe on Windows,
      # but Windows allows renaming a running executable in place.
      Move-Item -LiteralPath $TargetExe -Destination $OldExe -Force
    }
  }
  Copy-Item -LiteralPath $StagedExe -Destination $TargetExe -Force

  foreach ($rel in @(
    "share\muqun-desktop\installers\install-desktop.ps1",
    "share\muqun-desktop\installers\install.ps1",
    "share\muqun-desktop\installers\VERSION",
    "share\muqun-desktop\bundled-plugins\review-center\plugin.json",
    "share\muqun-desktop\bundled-plugins\review-center\review.ts",
    "share\muqun-desktop\bundled-plugins\review-center\README.md",
    "LICENSE",
    "LICENSE-MIT",
    "LICENSE-octicons",
    "README.md",
    "SOURCE"
  )) {
    $src = Join-Path $PkgRoot $rel
    if (Test-Path -LiteralPath $src -PathType Leaf) {
      $dst = Join-Path $Dest $rel
      New-Item -ItemType Directory -Path (Split-Path -Parent $dst) -Force | Out-Null
      Copy-Item -LiteralPath $src -Destination $dst -Force
    }
  }
  $StagedBundledPlugins = Join-Path $PkgRoot "share\muqun-desktop\bundled-plugins"
  if (Test-Path -LiteralPath $StagedBundledPlugins -PathType Container) {
    Get-ChildItem -LiteralPath $StagedBundledPlugins -Directory | Where-Object {
      $_.Name -ne "review-center" -and $_.Name -ne "node_modules"
    } | ForEach-Object {
      $DstPluginDir = Join-Path $Dest ("share\muqun-desktop\bundled-plugins\" + $_.Name)
      if (Test-Path -LiteralPath $DstPluginDir) {
        Remove-Item -LiteralPath $DstPluginDir -Recurse -Force
      }
      Copy-Item -LiteralPath $_.FullName -Destination $DstPluginDir -Recurse -Force
    }
  }

  $BinDir = Join-Path $Dest "bin"
  if (-not $NoPathUpdate -and -not $env:MUQUN_DESKTOP_REPLACE_VERSION) {
    $rawPath = Get-UserEnvRaw "Path"
    $parts = if ($rawPath) { $rawPath -split ';' | Where-Object { $_ -ne '' } } else { @() }
    $already = $false
    foreach ($p in $parts) {
      if ($p.TrimEnd('\') -ieq $BinDir.TrimEnd('\')) { $already = $true; break }
    }
    if (-not $already) {
      Set-UserEnvRaw -Key "Path" -Value (($parts + $BinDir) -join ';')
      $env:PATH = "$BinDir;$env:PATH"
    }
  }

  if (-not $NoShortcuts -and -not $env:MUQUN_DESKTOP_REPLACE_VERSION) {
    try {
      $ws = New-Object -ComObject WScript.Shell
      $shortcutPaths = @()
      if ($env:APPDATA) {
        $startMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
        if (Test-Path -LiteralPath $startMenuDir) {
          $shortcutPaths += (Join-Path $startMenuDir "Muqun.lnk")
        }
      }
      $desktopDir = [Environment]::GetFolderPath("Desktop")
      if ($desktopDir -and (Test-Path -LiteralPath $desktopDir)) {
        $shortcutPaths += (Join-Path $desktopDir "Muqun.lnk")
      }
      foreach ($lnk in $shortcutPaths) {
        $sc = $ws.CreateShortcut($lnk)
        $sc.TargetPath = $TargetExe
        $sc.WorkingDirectory = $BinDir
        $sc.IconLocation = "$TargetExe,0"
        $sc.Description = "Muqun Desktop"
        $sc.Save()
      }
    } catch {}
  }

  if (-not $NoRegisterInstallation) {
    try {
      $UninstallScript = Join-Path $Dest "uninstall.ps1"
      Set-Content -LiteralPath $UninstallScript -Encoding UTF8 -Value @"
`$ErrorActionPreference = 'Continue'
Get-Process -Name 'muqun-desktop' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
if (`$env:APPDATA) {
  Remove-Item -LiteralPath (Join-Path `$env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Muqun.lnk') -Force -ErrorAction SilentlyContinue
}
`$dt = [Environment]::GetFolderPath('Desktop')
if (`$dt) {
  Remove-Item -LiteralPath (Join-Path `$dt 'Muqun.lnk') -Force -ErrorAction SilentlyContinue
}
Remove-Item -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\MuqunDesktop' -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath '$Dest' -Recurse -Force -ErrorAction SilentlyContinue
Write-Output 'Muqun Desktop uninstalled (user settings in %APPDATA%\muqun-desktop were preserved).'
"@
      $RegKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\MuqunDesktop"
      New-Item -Path $RegKey -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "DisplayName" -Value "Muqun Desktop" -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "DisplayVersion" -Value $Version -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "Publisher" -Value "Osuki" -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "InstallLocation" -Value $Dest -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "DisplayIcon" -Value $TargetExe -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "NoModify" -Value 1 -PropertyType DWord -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "NoRepair" -Value 1 -PropertyType DWord -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "UninstallString" -Value "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$UninstallScript`"" -PropertyType String -Force | Out-Null
    } catch {}
  }

  Write-Output "Installed Muqun Desktop $Tag under $Dest."
  $global:LASTEXITCODE = 0
} finally {
  Remove-Item -LiteralPath $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
} @args
