#!/usr/bin/env pwsh
# Assemble a reproducible Windows x86_64 Desktop archive (`muqun-desktop-windows-x86_64.zip`).
param(
  [Switch]$NoBuild = $false
)

$ErrorActionPreference = "Stop"
$Root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path

if (-not $NoBuild) {
  Push-Location $Root
  try {
    $env:CARGO_INCREMENTAL = "0"
    & cargo build --manifest-path (Join-Path $Root "Cargo.toml") -p muqun-desktop --release --locked
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  } finally {
    Pop-Location
  }
}

$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $Root "target" }
$Bin = Join-Path $TargetDir "release\muqun-desktop.exe"
if (-not (Test-Path -LiteralPath $Bin -PathType Leaf)) {
  throw "Missing release executable at $Bin"
}

$Out = Join-Path $TargetDir "desktop-package"
New-Item -ItemType Directory -Path $Out -Force | Out-Null
$Stage = Join-Path $Out ("stage." + [guid]::NewGuid().ToString("N").Substring(0, 8))
$Name = "muqun-desktop-windows-x86_64"
$Pkg = Join-Path $Stage $Name

try {
  New-Item -ItemType Directory -Path (Join-Path $Pkg "bin") -Force | Out-Null
  New-Item -ItemType Directory -Path (Join-Path $Pkg "share\muqun-desktop\installers") -Force | Out-Null
  New-Item -ItemType Directory -Path (Join-Path $Pkg "share\muqun-desktop\bundled-plugins\review-center") -Force | Out-Null

  Copy-Item -LiteralPath $Bin -Destination (Join-Path $Pkg "bin\muqun-desktop.exe") -Force
  Copy-Item -LiteralPath (Join-Path $Root "install-desktop.ps1") -Destination (Join-Path $Pkg "share\muqun-desktop\installers\install-desktop.ps1") -Force
  Copy-Item -LiteralPath (Join-Path $Root "install.ps1") -Destination (Join-Path $Pkg "share\muqun-desktop\installers\install.ps1") -Force

  foreach ($pluginFile in @("plugin.json", "review.ts", "README.md")) {
    Copy-Item -LiteralPath (Join-Path $Root "desktop\assets\plugins\review-center\$pluginFile") `
      -Destination (Join-Path $Pkg "share\muqun-desktop\bundled-plugins\review-center\$pluginFile") -Force
  }
  $FirstPartyRoot = Join-Path $Root "desktop\plugins"
  if (Test-Path -LiteralPath $FirstPartyRoot -PathType Container) {
    Get-ChildItem -LiteralPath $FirstPartyRoot -Directory | Where-Object {
      $_.Name -ne "node_modules" -and (Test-Path -LiteralPath (Join-Path $_.FullName "package.json") -PathType Leaf)
    } | ForEach-Object {
      $DestPlugin = Join-Path $Pkg ("share\muqun-desktop\bundled-plugins\" + $_.Name)
      New-Item -ItemType Directory -Path $DestPlugin -Force | Out-Null
      Get-ChildItem -LiteralPath $_.FullName | Where-Object { $_.Name -ne "node_modules" } | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $DestPlugin $_.Name) -Recurse -Force
      }
    }
  }
  Copy-Item -LiteralPath (Join-Path $Root "desktop\README.md") -Destination (Join-Path $Pkg "README.md") -Force
  Copy-Item -LiteralPath (Join-Path $Root "LICENSE") -Destination (Join-Path $Pkg "LICENSE") -Force
  Copy-Item -LiteralPath (Join-Path $Root "LICENSE-MIT") -Destination (Join-Path $Pkg "LICENSE-MIT") -Force
  Copy-Item -LiteralPath (Join-Path $Root "desktop\assets\glyphs\LICENSE-octicons") -Destination (Join-Path $Pkg "LICENSE-octicons") -Force

  $CargoToml = Get-Content -LiteralPath (Join-Path $Root "desktop\Cargo.toml") -Raw
  if ($CargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
    throw "Could not parse Desktop version from desktop/Cargo.toml"
  }
  $Version = $Matches[1]
  [System.IO.File]::WriteAllBytes(
    (Join-Path $Pkg "share\muqun-desktop\installers\VERSION"),
    [System.Text.Encoding]::ASCII.GetBytes("$Version`n")
  )

  $Head = (& git -C $Root rev-parse HEAD).Trim()
  $Dirty = (& git -C $Root status --porcelain)
  $SourceText = if ($Dirty) { "$Head`ndirty working tree; local candidate only`n" } else { "$Head`n" }
  [System.IO.File]::WriteAllBytes(
    (Join-Path $Pkg "SOURCE"),
    [System.Text.Encoding]::ASCII.GetBytes($SourceText)
  )

  $ZipName = "$Name.zip"
  $ZipPath = Join-Path $Out $ZipName
  Remove-Item -LiteralPath $ZipPath -Force -ErrorAction SilentlyContinue
  $prevProgress = $global:ProgressPreference
  $global:ProgressPreference = 'SilentlyContinue'
  Compress-Archive -Path $Pkg -DestinationPath $ZipPath -CompressionLevel Optimal -Force
  $global:ProgressPreference = $prevProgress

  $Sha = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
  [System.IO.File]::WriteAllBytes(
    (Join-Path $Out "$ZipName.sha256"),
    [System.Text.Encoding]::ASCII.GetBytes("$Sha  $ZipName`n")
  )
  Write-Output "Created $ZipPath ($Sha)"
} finally {
  Remove-Item -LiteralPath $Stage -Recurse -Force -ErrorAction SilentlyContinue
}
