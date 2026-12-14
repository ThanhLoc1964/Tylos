# Tylos Multi-Platform Distribution & Release Guide

Architecture modeled after **Orca (`orca.dev/download`)** and **Zed**:
- **Web Frontend (`Tylos-web`)** hosted on **Vercel** (`https://<your-domain>/` and `https://<your-domain>/download`) — zero server maintenance, global CDN, clean URLs (`/download`, `/install.ps1`, `/install.sh`, `/releases/latest.json`).
- **Binary Hosting & Auto-Builds** on **GitHub Releases + GitHub Actions** (`.github/workflows/release.yml`) — free unlimited download bandwidth, supports files up to 2 GB, builds natively on real Windows, macOS, and Linux runners.
- **In-App Update Checker** built into Tylos IDE (`Settings → General → Check for Updates` and `tylos update`).

---

## 1. One-Time Setup (5 Minutes)

### Step A — Push `Tylos` to GitHub
1. Create a GitHub repository, e.g. `https://github.com/<OWNER>/Tylos`.
2. Push your local repository:
   ```powershell
   git add -A
   git commit -m "chore: initial multi-platform release setup"
   git remote add origin https://github.com/<OWNER>/Tylos.git
   git push -u origin main
   ```
3. *(Optional)* In GitHub repo **Settings → Secrets and variables → Actions → Variables**, add:
   - `TYLOS_SITE_URL` = `https://<your-vercel-domain>` (e.g. `https://tylos.vercel.app`)
   - *(Optional macOS signing secrets if you have an Apple Developer ID)*: `APPLE_SIGNING_IDENTITY`, `APPLE_NOTARY_APPLE_ID`, `APPLE_NOTARY_PASSWORD`, `APPLE_TEAM_ID`.

### Step B — Connect `Tylos-web` to Your GitHub Repo & Deploy to Vercel
1. Open `Tylos-web/release-config.js` and set **one line**:
   ```js
   githubRepo: '<OWNER>/Tylos',
   ```
2. Update the placeholder `__TYLOS_GITHUB_REPO__` in `Tylos-web/install.ps1` and `Tylos-web/install.sh` to `<OWNER>/Tylos`.
3. Deploy `Tylos-web` on **Vercel**:
   - Import the `Tylos-web` repository in Vercel Dashboard (Framework Preset: **Other**, Build Command: *(empty)*, Output Directory: `.`), **or** run from inside `Tylos-web`:
     ```powershell
     npx vercel --prod
     ```
   - `vercel.json` automatically configures clean URLs (`/download`), proper `text/plain` headers for `/install.ps1` & `/install.sh`, and optimal CDN caching for `/releases/latest.json`.

---

## 2. Cutting a New Multi-Platform Release (Every Time)

1. Bump `version` in root `Cargo.toml` (e.g., `0.2.0`).
2. Commit, tag, and push:
   ```powershell
   git add Cargo.toml Cargo.lock
   git commit -m "release: v0.2.0"
   git tag v0.2.0
   git push origin main --tags
   ```
3. **GitHub Actions (`.github/workflows/release.yml`) automatically runs**:
   - **Windows x64 (`windows-latest`)**:
     - `Tylos-Setup-x64.exe` (Inno Setup 6 per-user installer — zero UAC, includes `tylos.exe`, `tylosd.exe`, `tylos-cli.exe`, User PATH, and Explorer right-click **Open with Tylos**)
     - `Tylos-Portable-win64.zip`
   - **macOS (`macos-14`)**:
     - `Tylos-macos-arm64.dmg` (Apple Silicon M1–M4)
     - `Tylos-macos-x64.dmg` (Intel)
   - **Linux (`ubuntu-24.04`)**:
     - `Tylos-linux-x64.AppImage`
     - `Tylos-linux-x64.deb`
     - `Tylos-linux-x64.tar.gz`
   - **Manifest & Checksums**:
     - `SHA256SUMS.txt`
     - `latest.json`
     - `tylos.rb` (updated Homebrew Cask with exact SHA-256 hashes)
4. Within ~10–15 minutes, the GitHub Release is published and `https://<your-domain>/download` **automatically updates** with the new version, real file sizes, SHA-256 hashes, download links, and changelog — **no re-deploy of Vercel needed!**

---

## 3. Local Windows Packaging (Optional Offline Build)

To build Windows packages locally on your own Windows PC:
```powershell
powershell -File packaging\windows\build-release.ps1 `
  -Version 0.1.0 `
  -GithubRepo "<OWNER>/Tylos" `
  -SiteUrl "https://tylos.vercel.app" `
  -SyncWebDir "D:\NguyenThanhLoc\Tools\Tylos-web"
```
- Produces `dist/Tylos-Portable-win64.zip`, `dist/Tylos-Setup-x64.exe` (when Inno Setup 6 is installed), `dist/SHA256SUMS.txt`, and `dist/latest.json`.
- Pass `-BundleRuntime` if you also want to pre-bundle the Vulkan `llama-server.exe` sidecar.
