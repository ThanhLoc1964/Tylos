//! Non-blocking release manifest & update checker for Tylos IDE and CLI.
//!
//! Supports BOTH:
//! 1. Tylos `latest.json` manifest (published to GitHub Releases & Tylos-web `/releases/latest.json`)
//! 2. GitHub Releases REST API (`https://api.github.com/repos/<owner>/<repo>/releases/latest`)
//!
//! Never downloads or installs binaries silently; presents version, changelog summary,
//! platform-matched direct installer URL, and download page URL to the user.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

/// Compile-time optional release manifest URL injected by CI (`TYLOS_UPDATE_URL`),
/// e.g. `https://api.github.com/repos/owner/tylos/releases/latest` or
/// `https://tylos.vercel.app/releases/latest.json`.
pub const BUILTIN_UPDATE_MANIFEST_URL: Option<&str> = option_env!("TYLOS_UPDATE_URL");

/// Compile-time optional public download page URL injected by CI (`TYLOS_DOWNLOAD_URL`).
pub const BUILTIN_DOWNLOAD_PAGE_URL: Option<&str> = option_env!("TYLOS_DOWNLOAD_URL");

/// Single downloadable build artifact inside `latest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetInfo {
    pub id: String,
    pub os: String,
    pub arch: String,
    pub kind: String,
    pub label: String,
    pub filename: String,
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub recommended: bool,
}

/// Structured Tylos release manifest (`latest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub notes_url: String,
    #[serde(default)]
    pub download_page_url: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAssetInfo>,
    #[serde(default)]
    pub platforms: HashMap<String, ReleaseAssetInfo>,
}

/// Result of checking for a newer Tylos version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub published_at: String,
    pub summary: String,
    pub download_url: String,
    pub notes_url: String,
    pub asset_filename: Option<String>,
    pub asset_sha256: Option<String>,
}

/// Resolves the effective update manifest URL from explicit setting, runtime env, or compile-time env.
pub fn resolve_update_manifest_url(configured: &str) -> Option<String> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        return Some(trimmed.to_string());
    }
    if let Ok(env_url) = std::env::var("TYLOS_UPDATE_URL") {
        let t = env_url.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    BUILTIN_UPDATE_MANIFEST_URL
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Parses a semver-like string (`"v0.2.1"`, `"0.2.1-beta.1"`) into `(major, minor, patch, pre)`.
fn parse_semver(raw: &str) -> Option<(u64, u64, u64, String)> {
    let cleaned = raw.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match cleaned.split_once('-') {
        Some((c, p)) => (c, p.to_string()),
        None => (cleaned, String::new()),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch, pre))
}

/// Returns `true` if `latest` is strictly newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some((c_maj, c_min, c_pat, c_pre)) = parse_semver(current) else {
        return false;
    };
    let Some((l_maj, l_min, l_pat, l_pre)) = parse_semver(latest) else {
        return false;
    };
    if (l_maj, l_min, l_pat) != (c_maj, c_min, c_pat) {
        return (l_maj, l_min, l_pat) > (c_maj, c_min, c_pat);
    }
    // Stable release (empty pre-release) is newer than a pre-release of the same core version.
    match (c_pre.is_empty(), l_pre.is_empty()) {
        (false, true) => true,
        (true, false) => false,
        (true, true) => false,
        (false, false) => l_pre > c_pre,
    }
}

/// Returns the current host `(os, arch)` identifiers used inside `latest.json`.
pub fn host_platform_id() -> (&'static str, &'static str) {
    let os = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    (os, arch)
}

/// Picks the best matching installer/package asset for the given `(os, arch)`.
pub fn select_best_asset<'a>(
    manifest: &'a ReleaseManifest,
    os: &str,
    arch: &str,
) -> Option<&'a ReleaseAssetInfo> {
    let platform_key = format!("{os}-{arch}");
    if let Some(asset) = manifest.platforms.get(&platform_key) {
        return Some(asset);
    }
    let matching: Vec<&ReleaseAssetInfo> = manifest
        .assets
        .iter()
        .filter(|a| a.os.eq_ignore_ascii_case(os) && a.arch.eq_ignore_ascii_case(arch))
        .collect();
    if let Some(rec) = matching.iter().find(|a| a.recommended) {
        return Some(*rec);
    }
    matching.into_iter().next()
}

/// Parses either a Tylos `latest.json` payload or a GitHub Releases API `/releases/latest` JSON payload.
pub fn parse_release_payload(body: &str) -> Result<ReleaseManifest> {
    let val: serde_json::Value =
        serde_json::from_str(body).context("release endpoint returned invalid JSON")?;

    // 1. Tylos `latest.json` format (has `version`)
    if val.get("version").and_then(|v| v.as_str()).is_some() {
        let manifest: ReleaseManifest =
            serde_json::from_value(val).context("failed to decode Tylos latest.json")?;
        return Ok(manifest);
    }

    // 2. GitHub Releases API format (`tag_name`, `html_url`, `assets`)
    if let Some(tag_name) = val.get("tag_name").and_then(|v| v.as_str()) {
        let version = tag_name.trim_start_matches(['v', 'V']).to_string();
        let html_url = val
            .get("html_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let published_at = val
            .get("published_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let summary = val
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(tag_name)
            .to_string();

        let mut assets = Vec::new();
        if let Some(arr) = val.get("assets").and_then(|v| v.as_array()) {
            for item in arr {
                let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(url) = item
                    .get("browser_download_url")
                    .and_then(|v| v.as_str())
                else {
                    continue;
                };
                let size_bytes = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                let lower = name.to_ascii_lowercase();
                let (os, arch, kind, recommended) = if lower.ends_with(".exe") {
                    ("windows", if lower.contains("arm64") { "arm64" } else { "x64" }, "installer", true)
                } else if lower.contains("win") && lower.ends_with(".zip") {
                    ("windows", if lower.contains("arm64") { "arm64" } else { "x64" }, "portable", false)
                } else if lower.ends_with(".dmg") {
                    ("macos", if lower.contains("arm64") { "arm64" } else { "x64" }, "dmg", true)
                } else if lower.ends_with(".appimage") {
                    ("linux", if lower.contains("arm64") { "arm64" } else { "x64" }, "appimage", true)
                } else if lower.ends_with(".deb") {
                    ("linux", if lower.contains("arm64") { "arm64" } else { "x64" }, "deb", false)
                } else if lower.contains("linux") && lower.ends_with(".tar.gz") {
                    ("linux", if lower.contains("arm64") { "arm64" } else { "x64" }, "tarball", false)
                } else {
                    continue;
                };
                assets.push(ReleaseAssetInfo {
                    id: format!("{os}-{arch}-{kind}"),
                    os: os.to_string(),
                    arch: arch.to_string(),
                    kind: kind.to_string(),
                    label: name.to_string(),
                    filename: name.to_string(),
                    url: url.to_string(),
                    sha256: String::new(),
                    size_bytes,
                    recommended,
                });
            }
        }

        return Ok(ReleaseManifest {
            version,
            tag: tag_name.to_string(),
            published_at,
            notes_url: html_url.clone(),
            download_page_url: BUILTIN_DOWNLOAD_PAGE_URL
                .unwrap_or(&html_url)
                .to_string(),
            summary,
            assets,
            platforms: HashMap::new(),
        });
    }

    bail!("unrecognized release JSON format (expected Tylos latest.json or GitHub release)")
}

/// Checks `manifest_url` asynchronously and compares against `current_version`.
pub async fn check_for_updates(
    current_version: &str,
    manifest_url: &str,
) -> Result<UpdateCheckResult> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent(format!("Tylos/{current_version}"))
        .build()
        .context("failed to initialize HTTP update client")?;

    let resp = client
        .get(manifest_url)
        .header("Accept", "application/json")
        .send()
        .await
        .with_context(|| format!("failed to fetch update manifest from {manifest_url}"))?;

    if !resp.status().is_success() {
        bail!("update endpoint returned HTTP {}", resp.status());
    }

    let body = resp.text().await.context("failed to read update payload")?;
    let manifest = parse_release_payload(&body)?;

    let (os, arch) = host_platform_id();
    let best = select_best_asset(&manifest, os, arch);
    let update_available = is_newer_version(current_version, &manifest.version);
    let asset_filename = best.map(|a| a.filename.clone());
    let asset_sha256 = best
        .map(|a| a.sha256.clone())
        .filter(|s| !s.is_empty());

    let download_url = best
        .map(|a| a.url.clone())
        .filter(|u| !u.is_empty())
        .or_else(|| {
            (!manifest.download_page_url.is_empty()).then(|| manifest.download_page_url.clone())
        })
        .or_else(|| (!manifest.notes_url.is_empty()).then(|| manifest.notes_url.clone()))
        .unwrap_or_else(|| manifest_url.to_string());

    Ok(UpdateCheckResult {
        current_version: current_version.trim_start_matches(['v', 'V']).to_string(),
        latest_version: manifest.version.trim_start_matches(['v', 'V']).to_string(),
        update_available,
        published_at: manifest.published_at,
        summary: manifest.summary,
        download_url,
        notes_url: manifest.notes_url,
        asset_filename,
        asset_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prereleases() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.2", "v0.1.10"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
    }

    #[test]
    fn parses_tylos_manifest_and_selects_platform_asset() {
        let json = r#"{
            "version": "0.2.0",
            "tag": "v0.2.0",
            "published_at": "2026-12-14T00:00:00Z",
            "download_page_url": "https://tylos.vercel.app/download",
            "notes_url": "https://github.com/org/tylos/releases/tag/v0.2.0",
            "summary": "Multi-platform release",
            "assets": [
                {
                    "id": "windows-x64-portable",
                    "os": "windows",
                    "arch": "x64",
                    "kind": "portable",
                    "label": "Windows Portable ZIP",
                    "filename": "Tylos-Portable-win64.zip",
                    "url": "https://example.com/Tylos-Portable-win64.zip",
                    "sha256": "aaa",
                    "size_bytes": 100,
                    "recommended": false
                },
                {
                    "id": "windows-x64-installer",
                    "os": "windows",
                    "arch": "x64",
                    "kind": "installer",
                    "label": "Windows Setup (.exe)",
                    "filename": "Tylos-Setup-x64.exe",
                    "url": "https://example.com/Tylos-Setup-x64.exe",
                    "sha256": "bbb",
                    "size_bytes": 200,
                    "recommended": true
                }
            ]
        }"#;
        let m = parse_release_payload(json).unwrap();
        assert_eq!(m.version, "0.2.0");
        let chosen = select_best_asset(&m, "windows", "x64").unwrap();
        assert_eq!(chosen.filename, "Tylos-Setup-x64.exe");
    }

    #[test]
    fn parses_github_releases_api_payload() {
        let json = r#"{
            "tag_name": "v0.3.0",
            "name": "Tylos v0.3.0",
            "html_url": "https://github.com/org/tylos/releases/tag/v0.3.0",
            "published_at": "2026-12-20T10:00:00Z",
            "assets": [
                {
                    "name": "Tylos-Setup-x64.exe",
                    "browser_download_url": "https://github.com/org/tylos/releases/download/v0.3.0/Tylos-Setup-x64.exe",
                    "size": 45000000
                },
                {
                    "name": "Tylos-macos-arm64.dmg",
                    "browser_download_url": "https://github.com/org/tylos/releases/download/v0.3.0/Tylos-macos-arm64.dmg",
                    "size": 42000000
                }
            ]
        }"#;
        let m = parse_release_payload(json).unwrap();
        assert_eq!(m.version, "0.3.0");
        assert_eq!(
            select_best_asset(&m, "macos", "arm64").unwrap().filename,
            "Tylos-macos-arm64.dmg"
        );
    }
}
