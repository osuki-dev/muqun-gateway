#!/usr/bin/env pwsh
# One-command install, update, and first-run setup for Muqun Gateway on Windows.
#
#   powershell -c "irm https://muqun.dev/gateway.ps1 | iex"
#
# Minimum supported Windows version matches Bun and Win32 ConPTY:
# Windows 10 1809 / Windows Server 2019 (Build 17763) or Windows 11, 64-bit.

$ErrorActionPreference = "Stop"
try {
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {}
$script:InstallerFilePath = $PSCommandPath

function Exit-Installer([int]$Code) {
  $global:LASTEXITCODE = $Code
  if (-not [string]::IsNullOrEmpty($script:InstallerFilePath)) {
    exit $Code
  }
  if ($Code -ne 0) {
    throw "Muqun Gateway installer exited with code $Code."
  }
}

& {
$Channel = "stable"
$NoPathUpdate = $false
$NoRegisterInstallation = $false
$DownloadWithoutCurl = $false

for ($i = 0; $i -lt $args.Count; $i++) {
  $arg = [string]$args[$i]
  switch -Regex ($arg) {
    '^(-Channel|--channel)$' {
      if ($i + 1 -ge $args.Count) {
        [Console]::Error.WriteLine("Error: Missing channel after $arg.")
        [Console]::Error.WriteLine("Summary: stopped at stage 0.")
        Exit-Installer 1
        return
      }
      $i++
      $Channel = [string]$args[$i]
    }
    '^(--desktop-terminal)$' {
      # Accepted for compatibility with older callers.
    }
    '^(-NoPathUpdate|--no-path-update)$' {
      $NoPathUpdate = $true
    }
    '^(-NoRegisterInstallation|--no-register)$' {
      $NoRegisterInstallation = $true
    }
    '^(-DownloadWithoutCurl|--no-curl)$' {
      $DownloadWithoutCurl = $true
    }
    '^(-Help|--help|-h)$' {
      Write-Output "Usage: install.ps1 [--channel stable|preview] [-NoPathUpdate] [-NoRegisterInstallation]"
      $global:LASTEXITCODE = 0
      return
    }
    default {
      [Console]::Error.WriteLine("Error: Usage: install.ps1 [--channel stable|preview]")
      [Console]::Error.WriteLine("Summary: stopped at stage 0.")
      Exit-Installer 1
      return
    }
  }
}

if ($Channel -ne "stable" -and $Channel -ne "preview") {
  [Console]::Error.WriteLine("Error: Channel must be stable or preview.")
  [Console]::Error.WriteLine("Summary: stopped at stage 0.")
  Exit-Installer 1
  return
}

$script:StageNumber = 0
function Enter-Stage([string]$Title) {
  $script:StageNumber++
  Write-Output "`n[$($script:StageNumber)] $Title"
}
function Complete-Stage {
  Write-Output "[$($script:StageNumber)] OK"
}
function Fail-Stage([string]$Message) {
  [Console]::Error.WriteLine("[$($script:StageNumber)] FAILED")
  [Console]::Error.WriteLine("Error: $Message")
  [Console]::Error.WriteLine("Summary: stopped at stage $($script:StageNumber).")
  Exit-Installer 1
}
function Write-GuiProgress([string]$EventText) {
  if ($env:MUQUN_INSTALL_PROGRESS -eq "1") {
    [Console]::Error.WriteLine("MUQUN_PROGRESS $EventText")
  }
}

function Publish-Env {
  try {
    if (-not ("MuqunWin32.NativeMethods" -as [Type])) {
      Add-Type -Namespace MuqunWin32 -Name NativeMethods -MemberDefinition @"
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(
    IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
    uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
"@
    }
    $result = [UIntPtr]::Zero
    [MuqunWin32.NativeMethods]::SendMessageTimeout(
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
  if ($null -eq $envKey) {
    $envKey = $reg.CreateSubKey('Environment')
  }
  try {
    if ($null -eq $Value) {
      $envKey.DeleteValue($Key, $false)
    } else {
      $kind = if ($Value.Contains('%')) {
        [Microsoft.Win32.RegistryValueKind]::ExpandString
      } elseif ($null -ne $envKey.GetValue($Key)) {
        $envKey.GetValueKind($Key)
      } else {
        [Microsoft.Win32.RegistryValueKind]::String
      }
      $envKey.SetValue($Key, $Value, $kind)
    }
  } finally {
    $envKey.Close()
  }
  Publish-Env
}

function Parse-ReleaseOrder([string]$Ver) {
  $clean = $Ver.Trim().TrimStart('v')
  if ($clean -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-preview\.([1-9][0-9]*))?$') {
    return $null
  }
  $maj = [uint64]$Matches[1]
  $min = [uint64]$Matches[2]
  $pat = [uint64]$Matches[3]
  $isStable = if ($Matches[4]) { 0 } else { 1 }
  $pre = if ($Matches[4]) { [uint64]$Matches[4] } else { [uint64]0 }
  return @($maj, $min, $pat, $isStable, $pre)
}

function Compare-ReleaseOrder($A, $B) {
  for ($idx = 0; $idx -lt 5; $idx++) {
    if ($A[$idx] -lt $B[$idx]) { return -1 }
    if ($A[$idx] -gt $B[$idx]) { return 1 }
  }
  return 0
}

function Invoke-VerifiedDownload([string[]]$Urls, [string]$OutFile, [int64]$MaxBytes, [bool]$ReportProgress = $false) {
  foreach ($url in $Urls) {
    Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
    $ok = $false
    if (-not $DownloadWithoutCurl -and (Get-Command curl.exe -ErrorAction SilentlyContinue)) {
      if ($ReportProgress) { Write-GuiProgress "download 0 0" }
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
      if ($curlExit -eq 0 -and (Test-Path -LiteralPath $OutFile)) {
        $ok = $true
      }
    }
    if (-not $ok) {
      try {
        $prev = $global:ProgressPreference
        $global:ProgressPreference = 'SilentlyContinue'
        Invoke-RestMethod -Uri $url -OutFile $OutFile -TimeoutSec 300
        $global:ProgressPreference = $prev
        if (Test-Path -LiteralPath $OutFile) {
          $ok = $true
        }
      } catch {
        $ok = $false
      }
    }
    if ($ok) {
      $len = (Get-Item -LiteralPath $OutFile).Length
      if ($len -gt 0 -and $len -le $MaxBytes) {
        if ($ReportProgress) { Write-GuiProgress "download $len $len" }
        return
      }
      Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
    }
  }
  throw "Download failed from $($Urls -join ', ')"
}

function Test-Pe64X64([string]$FilePath) {
  $fs = [System.IO.File]::OpenRead($FilePath)
  try {
    if ($fs.Length -lt 256) { return $false }
    $buf = New-Object byte[] 64
    if ($fs.Read($buf, 0, 64) -ne 64) { return $false }
    # 'MZ'
    if ($buf[0] -ne 0x4D -or $buf[1] -ne 0x5A) { return $false }
    $peOffset = [BitConverter]::ToInt32($buf, 0x3C)
    if ($peOffset -lt 64 -or ($peOffset + 26) -gt $fs.Length) { return $false }
    $fs.Position = $peOffset
    $pe = New-Object byte[] 26
    if ($fs.Read($pe, 0, 26) -ne 26) { return $false }
    # 'PE\0\0', Machine == IMAGE_FILE_MACHINE_AMD64 (0x8664), Magic == PE32+ (0x020B)
    if ($pe[0] -ne 0x50 -or $pe[1] -ne 0x45 -or $pe[2] -ne 0 -or $pe[3] -ne 0) { return $false }
    $machine = [BitConverter]::ToUInt16($pe, 4)
    $magic = [BitConverter]::ToUInt16($pe, 24)
    return ($machine -eq 0x8664 -and $magic -eq 0x020B)
  } finally {
    $fs.Close()
  }
}

# 1. Check platform (matches Bun's Windows 10 1809+ 64-bit floor and Win32 ConPTY)
Enter-Stage "Check platform"
$Arch = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment' -ErrorAction SilentlyContinue).PROCESSOR_ARCHITECTURE
if (-not $Arch) { $Arch = $env:PROCESSOR_ARCHITECTURE }
if ($Arch -ne "AMD64" -and $Arch -ne "ARM64") {
  Fail-Stage "Muqun Gateway for Windows requires 64-bit Windows (x64 or ARM64); detected '$Arch'."
}
$MinBuild = 17763
$WinVer = [System.Environment]::OSVersion.Version
if ($WinVer.Major -lt 10 -or ($WinVer.Major -eq 10 -and $WinVer.Build -lt $MinBuild)) {
  Fail-Stage "Muqun Gateway requires Windows 10 1809 / Windows Server 2019 (build $MinBuild) or newer."
}
$Target = "x86_64-pc-windows-msvc"
Write-Output "==> Detected Windows $($WinVer.Major).$($WinVer.Minor) (build $($WinVer.Build), $Arch) -> $Target"
Complete-Stage

# 2. Check install destination
Enter-Stage "Check install destination"
$GatewayRoot = if ($env:MUQUN_GATEWAY_ROOT) {
  $env:MUQUN_GATEWAY_ROOT
} elseif ($env:LOCALAPPDATA) {
  Join-Path $env:LOCALAPPDATA "Programs\muqun-gateway"
} else {
  Join-Path $HOME ".muqun-gateway"
}
$InstallDir = if ($env:MUQUN_GATEWAY_INSTALL_DIR) {
  $env:MUQUN_GATEWAY_INSTALL_DIR
} else {
  Join-Path $GatewayRoot "bin"
}
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
$Binary = Join-Path $InstallDir "muqun-gateway.exe"
if (Test-Path -LiteralPath $Binary) {
  $item = Get-Item -LiteralPath $Binary -Force
  if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
    Fail-Stage "Refusing reparse-point/symlink destination: $Binary"
  }
  if ($item.PSIsContainer) {
    Fail-Stage "Refusing directory destination: $Binary"
  }
}
# Clean up any stale `.old` binary left from a previous live replacement.
$OldBinary = Join-Path $InstallDir ".muqun-gateway.exe.old"
Remove-Item -LiteralPath $OldBinary -Force -ErrorAction SilentlyContinue
Complete-Stage

# 3. Resolve release version
Enter-Stage "Resolve $Channel release"
$ApiBase = if ($env:MUQUN_GATEWAY_RELEASE_API) {
  $env:MUQUN_GATEWAY_RELEASE_API.TrimEnd('/')
} else {
  "https://muqun.dev/api/releases/gateway"
}
$Repo = "osuki-dev/muqun-gateway"
$Staging = Join-Path $InstallDir (".muqun-gateway-install." + [guid]::NewGuid().ToString("N").Substring(0, 12))
New-Item -ItemType Directory -Path $Staging -Force | Out-Null

try {
  $VersionFile = Join-Path $Staging "version.txt"
  try {
    Invoke-VerifiedDownload -Urls @("$ApiBase/$Channel/version") -OutFile $VersionFile -MaxBytes 256
  } catch {
    Fail-Stage "Cannot resolve the $Channel Gateway release from $ApiBase/$Channel/version; nothing installed."
  }
  $TargetVersion = (Get-Content -LiteralPath $VersionFile -Raw).Trim()
  $TargetOrder = Parse-ReleaseOrder $TargetVersion
  if ($null -eq $TargetOrder) {
    Fail-Stage "Invalid $Channel Gateway version '$TargetVersion'; nothing installed."
  }
  $IsPreviewVersion = $TargetVersion.Contains("-preview.")
  if (($Channel -eq "preview") -ne $IsPreviewVersion) {
    Fail-Stage "Resolved version '$TargetVersion' does not match channel '$Channel'."
  }

  # Protect against accidental downgrades of an existing installation.
  if (Test-Path -LiteralPath $Binary) {
    $alreadyCurrent = $false
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
      $verOut = (& $Binary --version 2>$null | Select-Object -First 1)
      $verExit = $LASTEXITCODE
    } catch {
      $verOut = $null
      $verExit = 1
    } finally {
      $ErrorActionPreference = $prevEap
    }
    if ($verExit -eq 0 -and $verOut -match 'muqun-gateway\s+(\S+)') {
      $installedVer = $Matches[1].Trim()
      $installedOrder = Parse-ReleaseOrder $installedVer
      if ($null -ne $installedOrder -and ((Compare-ReleaseOrder $installedOrder $TargetOrder) -ge 0)) {
        $alreadyCurrent = $true
      }
    }
    if ($alreadyCurrent) {
      Complete-Stage
      Write-Output "Muqun Gateway $installedVer is already current for $Channel (latest $TargetVersion)."
      $global:LASTEXITCODE = 0
      return
    }
  }

  $Tag = "v$TargetVersion"
  Complete-Stage

  # 4. Download binary and checksum
  Enter-Stage "Download binary and checksum ($Tag)"
  $Asset = "muqun-gateway-$Target.exe"
  $StagedBinary = Join-Path $Staging $Asset
  $StagedChecksum = Join-Path $Staging "$Asset.sha256"
  $BinaryUrls = @(
    "$ApiBase/$Tag/$Asset",
    "https://github.com/$Repo/releases/download/$Tag/$Asset"
  )
  $ChecksumUrls = @(
    "$ApiBase/$Tag/$Asset.sha256",
    "https://github.com/$Repo/releases/download/$Tag/$Asset.sha256"
  )
  try {
    Invoke-VerifiedDownload -Urls $BinaryUrls -OutFile $StagedBinary -MaxBytes 268435456 -ReportProgress $true
  } catch {
    Fail-Stage "Binary download failed for $Tag/$Asset; nothing installed."
  }
  Write-GuiProgress "verify"
  try {
    Invoke-VerifiedDownload -Urls $ChecksumUrls -OutFile $StagedChecksum -MaxBytes 1024
  } catch {
    Fail-Stage "Checksum download failed for $Tag/$Asset.sha256; nothing installed."
  }
  Complete-Stage

  # 5. Verify SHA-256 and PE64 x86_64 executable header
  Enter-Stage "Verify release identity"
  $ChecksumLine = (Get-Content -LiteralPath $StagedChecksum -Raw).Trim()
  if ($ChecksumLine -notmatch '^([0-9a-fA-F]{64})\s+\*?(\S+)$' -or $Matches[2] -ne $Asset) {
    Fail-Stage "Malformed checksum file for $Asset; nothing installed."
  }
  $ExpectedHash = $Matches[1].ToLowerInvariant()
  $ActualHash = (Get-FileHash -LiteralPath $StagedBinary -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($ActualHash -ne $ExpectedHash) {
    Fail-Stage "$Tag $Asset SHA-256 mismatch (expected $ExpectedHash, got $ActualHash); nothing installed."
  }
  if (-not (Test-Pe64X64 $StagedBinary)) {
    Fail-Stage "$Asset is not a valid 64-bit Windows PE executable; nothing installed."
  }
  $prevEap = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    $ProbeOut = (& $StagedBinary --version 2>&1 | Out-String).Trim()
    $ProbeExit = $LASTEXITCODE
  } finally {
    $ErrorActionPreference = $prevEap
  }
  if (($ProbeExit -eq 3221225781) -or ($ProbeExit -eq -1073741515)) {
    Fail-Stage "Missing a required Windows runtime DLL (STATUS_DLL_NOT_FOUND). Install the Microsoft Visual C++ Redistributable: https://aka.ms/vs/17/release/vc_redist.x64.exe"
  }
  if ($ProbeExit -ne 0) {
    Fail-Stage "Downloaded binary failed '--version' check (exit $ProbeExit): $ProbeOut"
  }
  Write-Output "==> $Tag  $Asset  SHA-256 verified: $ActualHash"
  Complete-Stage

  # 6. Activate binary (stop existing service/process cleanly and rename if locked)
  Enter-Stage "Install Muqun Gateway $TargetVersion"
  Write-GuiProgress "install"
  $HadExisting = Test-Path -LiteralPath $Binary
  if ($HadExisting) {
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
      & $Binary stop 2>$null | Out-Null
      & schtasks.exe /End /TN "dev.osuki.muqun-gateway" 2>$null | Out-Null
    } catch {} finally {
      $ErrorActionPreference = $prevEap
    }
    Get-Process -Name "muqun-gateway" -ErrorAction SilentlyContinue | Where-Object {
      try { $_.Path -eq $Binary } catch { $false }
    } | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 300
    Remove-Item -LiteralPath $OldBinary -Force -ErrorAction SilentlyContinue
    Move-Item -LiteralPath $Binary -Destination $OldBinary -Force
  }
  try {
    Move-Item -LiteralPath $StagedBinary -Destination $Binary -Force
  } catch {
    if ($HadExisting -and (Test-Path -LiteralPath $OldBinary) -and -not (Test-Path -LiteralPath $Binary)) {
      Move-Item -LiteralPath $OldBinary -Destination $Binary -Force -ErrorAction SilentlyContinue
    }
    Fail-Stage "Could not place $Binary into ${InstallDir}: $_"
  }
  Complete-Stage

  # 7. Configure identity, register PATH, install headless login service, and register uninstaller
  Enter-Stage "Configure and start background service"
  Write-GuiProgress "start"
  if (-not $NoPathUpdate) {
    $rawPath = Get-UserEnvRaw "Path"
    $parts = if ($rawPath) { $rawPath -split ';' | Where-Object { $_ -ne '' } } else { @() }
    $already = $false
    foreach ($p in $parts) {
      if ($p.TrimEnd('\') -ieq $InstallDir.TrimEnd('\')) { $already = $true; break }
    }
    if (-not $already) {
      $newPath = (($parts + $InstallDir) -join ';')
      Set-UserEnvRaw -Key "Path" -Value $newPath
      $env:PATH = "$InstallDir;$env:PATH"
    }
  }
  $prevEap = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    & $Binary setup
    $SetupExit = $LASTEXITCODE
  } finally {
    $ErrorActionPreference = $prevEap
  }
  if ($SetupExit -ne 0) {
    Fail-Stage "'muqun-gateway setup' failed (exit $SetupExit)."
  }
  $prevEap = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    & $Binary service install
    $SvcExit = $LASTEXITCODE
  } finally {
    $ErrorActionPreference = $prevEap
  }
  if ($SvcExit -ne 0) {
    Fail-Stage "'muqun-gateway service install' failed (exit $SvcExit)."
  }
  Remove-Item -LiteralPath $OldBinary -Force -ErrorAction SilentlyContinue

  if (-not $NoRegisterInstallation) {
    try {
      $UninstallScript = Join-Path $GatewayRoot "uninstall.ps1"
      Set-Content -LiteralPath $UninstallScript -Encoding UTF8 -Value @"
`$ErrorActionPreference = 'Continue'
if (Test-Path -LiteralPath '$Binary') {
  & '$Binary' service uninstall 2>`$null | Out-Null
  & '$Binary' stop 2>`$null | Out-Null
}
Get-Process -Name 'muqun-gateway' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\MuqunGateway' -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath '$InstallDir' -Recurse -Force -ErrorAction SilentlyContinue
Write-Output 'Muqun Gateway uninstalled (configuration and paired devices in %APPDATA%\muqun-gateway were preserved).'
"@
      $RegKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\MuqunGateway"
      New-Item -Path $RegKey -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "DisplayName" -Value "Muqun Gateway" -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "DisplayVersion" -Value $TargetVersion -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "Publisher" -Value "Osuki" -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "InstallLocation" -Value $GatewayRoot -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "DisplayIcon" -Value $Binary -PropertyType String -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "NoModify" -Value 1 -PropertyType DWord -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "NoRepair" -Value 1 -PropertyType DWord -Force | Out-Null
      New-ItemProperty -Path $RegKey -Name "UninstallString" -Value "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$UninstallScript`"" -PropertyType String -Force | Out-Null
    } catch {}
  }

  Complete-Stage
  Write-Output "`nMuqun Gateway $TargetVersion is installed and running in the background!"
  Write-Output "Binary:  $Binary"
  Write-Output "Service: Task Scheduler \dev.osuki.muqun-gateway (starts automatically at login, no console window)"
  Write-Output "Manage:  muqun-gateway manage"
  $global:LASTEXITCODE = 0
} finally {
  Remove-Item -LiteralPath $Staging -Recurse -Force -ErrorAction SilentlyContinue
}
} @args
