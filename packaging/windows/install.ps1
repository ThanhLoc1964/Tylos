# Tylos One-Line Windows Installer (Zero-UAC / Per-User)
# Usage:
#   irm https://<your-domain>/install.ps1 | iex
# Optional overrides:
#   $env:TYLOS_GITHUB_REPO = "owner/tylos"
#   $env:TYLOS_VERSION = "v0.1.0"
#   $env:TYLOS_INSTALL_DIR = "$env:LOCALAPPDATA\Programs\Tylos"

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$Repo = if ($env:TYLOS_GITHUB_REPO) { $env:TYLOS_GITHUB_REPO } else { "ThanhLoc1964/Tylos" }
$InstallDir = if ($env:TYLOS_INSTALL_DIR) { $env:TYLOS_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\Tylos" }
$TargetVersion = $env:TYLOS_VERSION

if ($Repo -eq "__TYLOS_GITHUB_REPO__" -or [string]::IsNullOrWhiteSpace($Repo)) {
    Write-Host "Tylos installer requires TYLOS_GITHUB_REPO (e.g. `$env:TYLOS_GITHUB_REPO='owner/tylos')." -ForegroundColor Yellow
    throw "GitHub repository is not configured in install.ps1 yet."
}

$Arch = if ([Environment]::Is64BitOperatingSystem) {
    if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x64" }
} else {
    throw "Tylos requires 64-bit Windows 10 or Windows 11."
}

$ApiUrl = if ($TargetVersion) {
    "https://api.github.com/repos/$Repo/releases/tags/$TargetVersion"
} else {
    "https://api.github.com/repos/$Repo/releases/latest"
}

Write-Host "Fetching Tylos release metadata from GitHub ($Repo)..." -ForegroundColor Cyan
$Headers = @{ "User-Agent" = "Tylos-Installer/1.0"; "Accept" = "application/vnd.github+json" }
$Release = Invoke-RestMethod -Uri $ApiUrl -Headers $Headers -TimeoutSec 30
$Tag = $Release.tag_name
Write-Host "Latest version: $Tag (Windows $Arch)" -ForegroundColor Green

$ExeAsset = $Release.assets | Where-Object { $_.name -match "Tylos-Setup.*$Arch.*\.exe$" } | Select-Object -First 1
$ZipAsset = $Release.assets | Where-Object { $_.name -match "Tylos-Portable.*win.*\.zip$" } | Select-Object -First 1
$SumsAsset = $Release.assets | Where-Object { $_.name -eq "SHA256SUMS.txt" } | Select-Object -First 1

$Chosen = if ($ExeAsset) { $ExeAsset } elseif ($ZipAsset) { $ZipAsset } else {
    throw "No compatible Windows ($Arch) build asset found in release $Tag."
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("tylos-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $OutFile = Join-Path $TmpDir $Chosen.name
    Write-Host "Downloading $($Chosen.name) ($([math]::Round($Chosen.size / 1MB, 1)) MB)..." -ForegroundColor Cyan
    Invoke-WebRequest -Uri $Chosen.browser_download_url -OutFile $OutFile -Headers @{ "User-Agent" = "Tylos-Installer/1.0" }

    if ($SumsAsset) {
        $SumsFile = Join-Path $TmpDir "SHA256SUMS.txt"
        Invoke-WebRequest -Uri $SumsAsset.browser_download_url -OutFile $SumsFile -Headers @{ "User-Agent" = "Tylos-Installer/1.0" }
        $ExpectedLine = Get-Content $SumsFile | Where-Object { $_ -match ([regex]::Escape($Chosen.name)) } | Select-Object -First 1
        if ($ExpectedLine) {
            $ExpectedHash = ($ExpectedLine -split '\s+')[0].Trim().ToUpperInvariant()
            $ActualHash = (Get-FileHash -Path $OutFile -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($ActualHash -ne $ExpectedHash) {
                throw "SHA-256 verification failed! Expected $ExpectedHash, got $ActualHash."
            }
            Write-Host "Verified SHA-256 checksum ($($ActualHash.Substring(0, 12))...)." -ForegroundColor Green
        }
    }

    if ($Chosen.name -like "*.exe") {
        Write-Host "Launching Tylos per-user setup (no Administrator prompt)..." -ForegroundColor Cyan
        Start-Process -FilePath $OutFile -ArgumentList "/CURRENTUSER", "/SILENT", "/NORESTART" -Wait
        Write-Host "Tylos $Tag installed successfully! Open any folder -> right-click -> 'Open with Tylos', or run 'tylos' in terminal." -ForegroundColor Green
    } else {
        Write-Host "Extracting Portable archive into $InstallDir..." -ForegroundColor Cyan
        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
        Expand-Archive -Path $OutFile -DestinationPath $InstallDir -Force

        # Add to User PATH if missing
        $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
        if (-not $UserPath -or ($UserPath -split ';' | Where-Object { $_ -ieq $InstallDir }).Count -eq 0) {
            $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
            [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
            Write-Host "Added $InstallDir to User PATH." -ForegroundColor Green
        }

        # Register Start Menu/Desktop shortcuts, Win+R App Paths, Installed Apps & Explorer context menu
        $TylosCli = Join-Path $InstallDir "tylos-cli.exe"
        if (Test-Path $TylosCli) {
            & $TylosCli shell-integration install-app --exe (Join-Path $InstallDir "tylos.exe")
        }
        Write-Host "Tylos $Tag installed to $InstallDir (Start Menu, Desktop shortcut, Win+R & Explorer ready)." -ForegroundColor Green
    }
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
