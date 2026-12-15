param(
    [switch]$BundleRuntime,
    [switch]$SkipBuild,
    [string]$Version = "",
    [string]$GithubRepo = "",
    [string]$SiteUrl = "",
    [string]$SyncWebDir = ""
)

$ErrorActionPreference = "Stop"

$env:Path = "$env:USERPROFILE\.cargo\bin;" + [Environment]::GetEnvironmentVariable("Path", "Machine") + ";" + [Environment]::GetEnvironmentVariable("Path", "User")

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $RepoRoot

if (-not $Version) {
    $cargoToml = Get-Content (Join-Path $RepoRoot "Cargo.toml") -Raw
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        $Version = "0.2.0"
    }
}

if (-not $SkipBuild) {
    Write-Host "Building Tylos v$Version release binaries (tylos, tylosd, tylos-cli)..." -ForegroundColor Cyan
    cargo build --release --workspace --bins
    if ($LASTEXITCODE -ne 0) { throw "Release build failed." }
}

$DistRoot = Join-Path $RepoRoot "dist"
$PortableDir = Join-Path $DistRoot "Tylos-Portable"
$RuntimeDir = Join-Path $PortableDir "runtime"

if (Test-Path $PortableDir) { Remove-Item $PortableDir -Recurse -Force }
New-Item -ItemType Directory -Path $RuntimeDir -Force | Out-Null

foreach ($bin in @("tylos.exe", "tylosd.exe", "tylos-cli.exe")) {
    $src = Join-Path $RepoRoot "target\release\$bin"
    if (Test-Path $src) {
        Copy-Item $src (Join-Path $PortableDir $bin) -Force
    } elseif ($bin -eq "tylos.exe") {
        throw "Required binary missing: $src"
    }
}
Copy-Item (Join-Path $PSScriptRoot "README.txt") (Join-Path $PortableDir "README.txt") -Force
$AppIco = Join-Path $RepoRoot "crates\tylos-app\assets\tylos.ico"
if (Test-Path $AppIco) {
    Copy-Item $AppIco (Join-Path $PortableDir "tylos.ico") -Force
}

if ($BundleRuntime) {
    Write-Host "Fetching latest Windows Vulkan llama.cpp runtime for zero-Ollama bundling..." -ForegroundColor Cyan
    $CacheDir = Join-Path $PSScriptRoot "cache"
    New-Item -ItemType Directory -Path $CacheDir -Force | Out-Null

    $headers = @{ "User-Agent" = "tylos-release-builder" }
    $releases = Invoke-RestMethod "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=10" -Headers $headers -TimeoutSec 20
    $asset = $null
    foreach ($rel in $releases) {
        $asset = $rel.assets | Where-Object { $_.name -match 'win.*vulkan.*x64.*\.zip$' } | Select-Object -First 1
        if ($asset) { break }
    }
    if (-not $asset) { throw "Could not find Windows Vulkan x64 llama.cpp release asset." }

    $CachedZip = Join-Path $CacheDir $asset.name
    if (-not (Test-Path $CachedZip)) {
        Write-Host "Downloading $($asset.name)..." -ForegroundColor Cyan
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $CachedZip -Headers $headers
    }

    $TmpExtract = Join-Path $CacheDir "extract_tmp"
    if (Test-Path $TmpExtract) { Remove-Item $TmpExtract -Recurse -Force }
    Expand-Archive -Path $CachedZip -DestinationPath $TmpExtract -Force
    Get-ChildItem -Path $TmpExtract -Recurse -File | Where-Object {
        $_.Name -ieq "llama-server.exe" -or $_.Extension -ieq ".dll"
    } | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $RuntimeDir $_.Name) -Force
    }
    Remove-Item $TmpExtract -Recurse -Force
    Write-Host "Bundled Vulkan+CPU runtime into $RuntimeDir" -ForegroundColor Green
} else {
    @"
Optional Zero-Setup Local Inference Sidecar
-------------------------------------------
When not pre-bundled, Tylos automatically downloads and extracts a Vulkan+CPU
llama-server.exe runtime into %LOCALAPPDATA%\Tylos\runtime\ on the user's
first click of AI Commit (if Ollama is not already installed).

To pre-bundle llama-server.exe into the release package offline, run:
  powershell -File packaging\windows\build-release.ps1 -BundleRuntime
"@ | Set-Content -Path (Join-Path $RuntimeDir "README.txt") -Encoding UTF8
}

$ZipPath = Join-Path $DistRoot "Tylos-Portable-win64.zip"
if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
Compress-Archive -Path "$PortableDir\*" -DestinationPath $ZipPath -CompressionLevel Optimal

$ExeSizeMb = [math]::Round((Get-Item (Join-Path $PortableDir "tylos.exe")).Length / 1MB, 2)
$ZipSizeMb = [math]::Round((Get-Item $ZipPath).Length / 1MB, 2)
Write-Host "Created portable package: $ZipPath ($ZipSizeMb MB, tylos.exe=$ExeSizeMb MB)" -ForegroundColor Green

$iscc = Get-Command iscc -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -ErrorAction SilentlyContinue
if (-not $iscc) {
    foreach ($candidate in @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 6\ISCC.exe",
        "${env:LOCALAPPDATA}\Programs\Inno Setup 6\ISCC.exe"
    )) {
        if (Test-Path $candidate) { $iscc = $candidate; break }
    }
}

if ($iscc) {
    Write-Host "Compiling Inno Setup installer (Tylos-Setup-x64.exe)..." -ForegroundColor Cyan
    & $iscc "/DMyAppVersion=$Version" (Join-Path $PSScriptRoot "tylos.iss")
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup compilation failed." }
    $SetupSizeMb = [math]::Round((Get-Item (Join-Path $DistRoot "Tylos-Setup-x64.exe")).Length / 1MB, 2)
    Write-Host "Created installer: $DistRoot\Tylos-Setup-x64.exe ($SetupSizeMb MB)" -ForegroundColor Green
} else {
    Write-Host "Inno Setup 6 (ISCC.exe) not installed locally. GitHub Actions release.yml builds Tylos-Setup-x64.exe automatically, or install Inno Setup 6 locally." -ForegroundColor Yellow
}

$node = Get-Command node -ErrorAction SilentlyContinue
if ($node) {
    $genScript = Join-Path $RepoRoot "packaging\scripts\generate-manifest.mjs"
    if (Test-Path $genScript) {
        $argsList = @($genScript, "--dir", $DistRoot, "--version", $Version)
        if ($GithubRepo) { $argsList += @("--repo", $GithubRepo) }
        if ($SiteUrl) { $argsList += @("--site", $SiteUrl) }
        & node @argsList
        if ($LASTEXITCODE -ne 0) { throw "Manifest generation failed." }
    }
}

if ($SyncWebDir -and (Test-Path $SyncWebDir)) {
    $webReleases = Join-Path $SyncWebDir "releases"
    New-Item -ItemType Directory -Path $webReleases -Force | Out-Null
    Copy-Item (Join-Path $DistRoot "latest.json") (Join-Path $webReleases "latest.json") -Force
    Write-Host "Synced latest.json -> $webReleases\latest.json" -ForegroundColor Green
}
