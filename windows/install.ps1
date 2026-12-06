#requires -Version 5.1
<#
  lsfg-vfi Windows installer.

  Run from the extracted Windows zip, as the normal user:
      powershell -ExecutionPolicy Bypass -File .\install.ps1

  Installs/checks FFmpeg + ffprobe and WebView2 (winget first, manual fallback),
  copies the app to a local install directory, optionally places Lossless.dll,
  and reports Vulkan capability. Nothing proprietary is downloaded or bundled.
#>
[CmdletBinding()]
param(
  [string]$SourceDir = '',
  [string]$InstallDir = '',
  [string]$ShortcutDir = '',
  [string]$FfmpegUrl = 'https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.1-essentials_build.zip',
  [string]$FfmpegSha256 = '',
  [string]$WebView2Bootstrap = 'https://go.microsoft.com/fwlink/p/?LinkId=2124703',
  [switch]$Force,
  [switch]$NoShortcut,
  [switch]$NoWinget
)

$ErrorActionPreference = 'Stop'
if (-not $SourceDir) { $SourceDir = $PSScriptRoot }
if (-not $InstallDir) { $InstallDir = "$env:LOCALAPPDATA\lsfg-vfi" }
if (-not $ShortcutDir) {
  $ShortcutDir = Join-Path ([Environment]::GetFolderPath('StartMenu')) 'Programs'
}
$AppFiles = @('lsfg-vfi.exe', 'bridge.exe', 'WebView2Loader.dll')
$DocFiles = @('README.md', 'LICENSE', 'THIRD_PARTY.md', 'INSTALL.md')

function Info { param([string]$M) Write-Host "[*] $M" -ForegroundColor Cyan }
function Good { param([string]$M) Write-Host "[OK] $M" -ForegroundColor Green }
function Warn { param([string]$M) Write-Host "[!] $M" -ForegroundColor Yellow }
function Bad  { param([string]$M) Write-Host "[X] $M" -ForegroundColor Red }

function Test-Command([string]$Name) {
  return [bool](Get-Command $Name -ErrorAction SilentlyContinue)
}

function Refresh-Path {
  $user = [Environment]::GetEnvironmentVariable('Path', 'User')
  $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
  $env:Path = "$user;$machine"
}

function Add-UserPath([string]$Dir) {
  $dir = $Dir.TrimEnd('\')
  $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
  $parts = @()
  if ($userPath) { $parts = $userPath -split ';' | Where-Object { $_ -and $_.TrimEnd('\') -ne $dir } }
  $parts += $dir
  [Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User')
  Refresh-Path
  Good "Added to user PATH: $dir"
}

function Test-WebView2 {
  $keys = @(
    'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}',
    'HKLM:\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}',
    'HKCU:\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
  )
  foreach ($key in $keys) {
    if (Test-Path $key) {
      $pv = (Get-ItemProperty -Path $key -ErrorAction SilentlyContinue).pv
      if ($pv) { return $true }
    }
  }
  # Some installs do not register the client key; detect the runtime files.
  $roots = @(
    (Join-Path ${env:ProgramFiles(x86)} 'Microsoft\EdgeWebView\Application'),
    (Join-Path $env:ProgramFiles 'Microsoft\EdgeWebView\Application')
  )
  foreach ($root in $roots) {
    if ($root -and (Test-Path $root)) {
      if (Get-ChildItem -Path $root -Directory -ErrorAction SilentlyContinue |
          Where-Object { Test-Path (Join-Path $_.FullName 'msedgewebview2.exe') }) {
        return $true
      }
    }
  }
  return $false
}

function Test-Winget {
  if ($NoWinget) { return $false }
  return [bool](Get-Command winget -ErrorAction SilentlyContinue)
}

function Install-WingetPackage([string]$Id) {
  Info "winget install $Id"
  & winget install --exact --id $Id --silent --accept-package-agreements --accept-source-agreements
  if ($LASTEXITCODE -ne 0) {
    Warn "winget install $Id returned $LASTEXITCODE"
    return $false
  }
  Refresh-Path
  return $true
}

function Install-Ffmpeg {
  if ((Test-Command 'ffmpeg') -and (Test-Command 'ffprobe')) {
    $v = (& ffmpeg -hide_banner -version 2>&1 | Select-Object -First 1)
    Good "FFmpeg already installed: $v"
    return $true
  }

  if (Test-Winget) {
    Info 'FFmpeg not on PATH; trying winget (Gyan.FFmpeg)'
    $null = Install-WingetPackage 'Gyan.FFmpeg'
    Refresh-Path
    if ((Test-Command 'ffmpeg') -and (Test-Command 'ffprobe')) {
      Good 'FFmpeg installed via winget'
      return $true
    }
    Warn 'winget did not put FFmpeg on PATH in this session; trying manual fallback'
  } else {
    Warn 'winget not available; using manual FFmpeg download'
  }

  try {
    $tmp = Join-Path $env:TEMP 'lsfg-vfi-ffmpeg.zip'
    Info "Downloading FFmpeg from $FfmpegUrl"
    Invoke-WebRequest -Uri $FfmpegUrl -OutFile $tmp -UseBasicParsing
    if ($FfmpegSha256) {
      $actual = (Get-FileHash -Path $tmp -Algorithm SHA256).Hash
      if ($actual -ne $FfmpegSha256.ToUpperInvariant()) {
        throw "FFmpeg SHA256 mismatch (expected $FfmpegSha256, got $actual)"
      }
      Good 'FFmpeg archive hash verified'
    }
    $extract = Join-Path $env:TEMP 'lsfg-vfi-ffmpeg-extract'
    if (Test-Path $extract) { Remove-Item -Recurse -Force $extract }
    Expand-Archive -Path $tmp -DestinationPath $extract -Force
    $ffmpeg = Get-ChildItem -Path $extract -Filter ffmpeg.exe -Recurse | Select-Object -First 1
    $ffprobe = Get-ChildItem -Path $extract -Filter ffprobe.exe -Recurse | Select-Object -First 1
    if (-not $ffmpeg -or -not $ffprobe) { throw 'ffmpeg.exe/ffprobe.exe not found in archive' }
    $bin = Join-Path $InstallDir 'ffmpeg\bin'
    New-Item -ItemType Directory -Path $bin -Force | Out-Null
    Copy-Item $ffmpeg.FullName (Join-Path $bin 'ffmpeg.exe') -Force
    Copy-Item $ffprobe.FullName (Join-Path $bin 'ffprobe.exe') -Force
    Add-UserPath $bin
    Remove-Item $tmp -Force -ErrorAction SilentlyContinue
    Remove-Item -Recurse -Force $extract -ErrorAction SilentlyContinue
    Good 'FFmpeg installed locally'
    return $true
  } catch {
    Bad "FFmpeg install failed: $($_.Exception.Message)"
    Write-Host 'Install FFmpeg manually from https://www.gyan.dev/ffmpeg/builds/ and ensure ffmpeg.exe and ffprobe.exe are on PATH.' -ForegroundColor Yellow
    return $false
  }
}

function Install-WebView2 {
  if (Test-WebView2) { Good 'WebView2 runtime already installed'; return $true }

  if (Test-Winget) {
    Info 'WebView2 not found; trying winget (Microsoft.EdgeWebView2Runtime)'
    $null = Install-WingetPackage 'Microsoft.EdgeWebView2Runtime'
    if (Test-WebView2) { Good 'WebView2 installed via winget'; return $true }
    Warn 'winget install did not register WebView2; trying official bootstrapper'
  } else {
    Warn 'winget not available; using official WebView2 bootstrapper'
  }

  $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
    ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
  if (-not $isAdmin) {
    Warn 'WebView2 bootstrapper needs elevation. Re-run this installer from an Administrator PowerShell, or install WebView2 manually.'
    return $false
  }
  try {
    $boot = Join-Path $env:TEMP 'MicrosoftEdgeWebview2Setup.exe'
    Info "Downloading WebView2 bootstrapper from $WebView2Bootstrap"
    Invoke-WebRequest -Uri $WebView2Bootstrap -OutFile $boot -UseBasicParsing
    & $boot /silent /install
    if (Test-WebView2) { Good 'WebView2 installed via bootstrapper'; return $true }
    Bad 'WebView2 bootstrapper did not report success'
    return $false
  } catch {
    Bad "WebView2 install failed: $($_.Exception.Message)"
    return $false
  }
}

# --- preflight -------------------------------------------------------------
Info 'lsfg-vfi Windows installer'
foreach ($file in $AppFiles) {
  if (-not (Test-Path (Join-Path $SourceDir $file))) {
    Bad "Missing $file next to this script - run install.ps1 from the extracted Windows zip"
    exit 1
  }
}
if (-not (Test-Winget)) { Warn 'winget not found; manual fallbacks will be used' }

New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null

# --- dependencies ----------------------------------------------------------
$ffmpegOk = Install-Ffmpeg
$webviewOk = Install-WebView2

# --- app files -------------------------------------------------------------
Info "Installing app to $InstallDir"
foreach ($file in $AppFiles + $DocFiles) {
  $src = Join-Path $SourceDir $file
  if (Test-Path $src) { Copy-Item $src (Join-Path $InstallDir $file) -Force }
}
if (Test-Path (Join-Path $SourceDir 'SOURCE')) {
  Copy-Item (Join-Path $SourceDir 'SOURCE') (Join-Path $InstallDir 'SOURCE') -Recurse -Force
}

# --- lossless.dll ----------------------------------------------------------
$dll = Join-Path $InstallDir 'Lossless.dll'
if (Test-Path $dll) {
  Good 'Lossless.dll found in install directory'
} else {
  Write-Host 'lsfg-vfi needs your own Lossless.dll (from Lossless Scaling). It is not bundled.' -ForegroundColor Yellow
  $answer = Read-Host 'Full path to Lossless.dll (Enter to skip)'
  if ($answer -and (Test-Path $answer)) {
    Copy-Item $answer $dll -Force
    Good "Copied Lossless.dll to $dll"
  } else {
    Warn 'Skipped - you can set the DLL path in the app'
  }
}

# --- vulkan ----------------------------------------------------------------
Info 'Checking Vulkan capability'
& (Join-Path $InstallDir 'bridge.exe') --vulkan-check

# --- shortcut --------------------------------------------------------------
if (-not $NoShortcut) {
  try {
    New-Item -ItemType Directory -Path $ShortcutDir -Force | Out-Null
    $lnk = Join-Path $ShortcutDir 'lsfg-vfi.lnk'
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($lnk)
    $shortcut.TargetPath = Join-Path $InstallDir 'lsfg-vfi.exe'
    $shortcut.WorkingDirectory = $InstallDir
    $shortcut.Save()
    Good "Start Menu shortcut: $lnk"
  } catch {
    Warn "Could not create Start Menu shortcut: $($_.Exception.Message)"
  }
}

Write-Host ''
Good "Install complete: $InstallDir"
if (-not $ffmpegOk) { Warn 'FFmpeg is missing - install it before generating' }
if (-not $webviewOk) { Warn 'WebView2 is missing - the app may not start' }
Write-Host 'Run lsfg-vfi.exe from the install directory, pick your video and DLL, then Generate.' -ForegroundColor Cyan
