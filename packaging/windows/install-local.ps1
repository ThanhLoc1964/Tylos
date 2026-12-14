# Installs Tylos locally as a real per-user Windows desktop app (no Admin/UAC required):
# - Copies tylos.exe, tylosd.exe, tylos-cli.exe & tylos.ico into %LOCALAPPDATA%\Programs\Tylos
# - Creates Start Menu & Desktop shortcuts with Tylos icon and AppUserModelID ("Tylos.IDE")
#   so Windows Search, Taskbar pinning, and Alt+Tab work like VS Code / Cursor
# - Registers Win+R App Paths, Windows "Open with...", Settings -> Installed Apps,
#   User PATH, and Explorer right-click "Open with Tylos"
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File packaging\windows\install-local.ps1
#   powershell -ExecutionPolicy Bypass -File packaging\windows\install-local.ps1 -SkipBuild

param(
    [switch]$SkipBuild,
    [switch]$NoDesktopShortcut,
    [string]$InstallDir = ""
)

$ErrorActionPreference = "Stop"

$env:Path = "$env:USERPROFILE\.cargo\bin;" + [Environment]::GetEnvironmentVariable("Path", "Machine") + ";" + [Environment]::GetEnvironmentVariable("Path", "User")

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $RepoRoot

if (-not $InstallDir) {
    $InstallDir = Join-Path $env:LOCALAPPDATA "Programs\Tylos"
}

if (-not $SkipBuild) {
    Write-Host "Building Tylos release binaries (tylos, tylosd, tylos-cli)..." -ForegroundColor Cyan
    cargo build --release -p tylos-app -p tylos-daemon -p tylos-cli
    if ($LASTEXITCODE -ne 0) { throw "Release build failed." }
}

$TargetRelease = Join-Path $RepoRoot "target\release"
$SrcGui = Join-Path $TargetRelease "tylos.exe"
if (-not (Test-Path $SrcGui)) {
    throw "Release binary not found at $SrcGui. Run without -SkipBuild first."
}

# Gracefully stop any running installed copy inside $InstallDir so binaries can be updated cleanly
$InstalledGui = Join-Path $InstallDir "tylos.exe"
Get-Process -Name "tylos","tylosd" -ErrorAction SilentlyContinue | Where-Object {
    $_.Path -and $_.Path.StartsWith($InstallDir, [System.StringComparison]::OrdinalIgnoreCase)
} | ForEach-Object {
    Write-Host "Stopping running installed process $($_.ProcessName) (PID $($_.Id))..." -ForegroundColor Yellow
    Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
}
Start-Sleep -Milliseconds 300

New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null

foreach ($bin in @("tylos.exe", "tylosd.exe", "tylos-cli.exe")) {
    $src = Join-Path $TargetRelease $bin
    if (Test-Path $src) {
        Copy-Item $src (Join-Path $InstallDir $bin) -Force
    }
}

$SrcIco = Join-Path $RepoRoot "crates\tylos-app\assets\tylos.ico"
if (Test-Path $SrcIco) {
    Copy-Item $SrcIco (Join-Path $InstallDir "tylos.ico") -Force
}

# Add InstallDir to User PATH if missing
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
$PathEntries = if ($UserPath) { $UserPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } } else { @() }
if (($PathEntries | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') }).Count -eq 0) {
    $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
    [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    Write-Host "Added $InstallDir to User PATH." -ForegroundColor Green
}

# Register Start Menu shortcut, Desktop shortcut, AppUserModelID, Win+R App Paths,
# Open With, Windows Installed Apps & Explorer right-click "Open with Tylos"
$InstalledCli = Join-Path $InstallDir "tylos-cli.exe"
$InstallArgs = @("shell-integration", "install-app", "--exe", $InstalledGui)
if ($NoDesktopShortcut) {
    $InstallArgs += "--no-desktop"
}

if (Test-Path $InstalledCli) {
    & $InstalledCli @InstallArgs
} else {
    & $InstalledGui @InstallArgs
}
if ($LASTEXITCODE -ne 0) {
    throw "Desktop app registration failed."
}

Write-Host ""
Write-Host "Tylos is now installed as a Windows desktop app at: $InstallDir" -ForegroundColor Green
Write-Host "  - Windows Search / Start Menu : type 'Tylos'" -ForegroundColor Cyan
Write-Host "  - Desktop Shortcut            : Desktop\Tylos.lnk" -ForegroundColor Cyan
Write-Host "  - Win+R / Terminal            : tylos" -ForegroundColor Cyan
Write-Host "  - Right-click folder / file   : Open with Tylos" -ForegroundColor Cyan
