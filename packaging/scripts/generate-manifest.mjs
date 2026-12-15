#!/usr/bin/env node
/**
 * Scans built release artifacts in `--dir` and generates:
 *   1. `SHA256SUMS.txt` (standard sha256sum format)
 *   2. `latest.json` (structured release manifest for Tylos-web /download + Tylos IDE Update Checker)
 *   3. Optional updated Homebrew Cask (`--cask-out`)
 *
 * Usage:
 *   node packaging/scripts/generate-manifest.mjs \
 *     --dir dist \
 *     --version 0.1.0 \
 *     --repo owner/tylos \
 *     --site https://tylos.vercel.app
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

function parseArgs(argv) {
  const args = {
    dir: 'dist',
    version: '0.2.0',
    tag: '',
    repo: '',
    site: '',
    summary: '',
    caskOut: '',
  };
  for (let i = 0; i < argv.length; i++) {
    const k = argv[i];
    const v = argv[i + 1];
    if (k === '--dir' && v) { args.dir = v; i++; }
    else if (k === '--version' && v) { args.version = v.replace(/^v/i, ''); i++; }
    else if (k === '--tag' && v) { args.tag = v; i++; }
    else if (k === '--repo' && v) { args.repo = v.trim(); i++; }
    else if (k === '--site' && v) { args.site = v.replace(/\/+$/, ''); i++; }
    else if (k === '--summary' && v) { args.summary = v; i++; }
    else if (k === '--cask-out' && v) { args.caskOut = v; i++; }
  }
  if (!args.tag) args.tag = `v${args.version}`;
  return args;
}

function sha256File(filePath) {
  const hash = crypto.createHash('sha256');
  const buf = fs.readFileSync(filePath);
  hash.update(buf);
  return {
    sha256: hash.digest('hex').toLowerCase(),
    sizeBytes: buf.length,
  };
}

function classifyArtifact(filename) {
  const lower = filename.toLowerCase();
  if (lower.endsWith('.exe') && lower.includes('setup')) {
    const arch = lower.includes('arm64') ? 'arm64' : 'x64';
    return {
      id: `windows-${arch}-installer`,
      os: 'windows',
      arch,
      kind: 'installer',
      label: arch === 'arm64' ? 'Windows ARM64 Setup (.exe)' : 'Windows Setup Installer (.exe)',
      recommended: true,
    };
  }
  if (lower.endsWith('.zip') && lower.includes('win')) {
    const arch = lower.includes('arm64') ? 'arm64' : 'x64';
    return {
      id: `windows-${arch}-portable`,
      os: 'windows',
      arch,
      kind: 'portable',
      label: arch === 'arm64' ? 'Windows ARM64 Portable (.zip)' : 'Windows Portable Archive (.zip)',
      recommended: false,
    };
  }
  if (lower.endsWith('.dmg')) {
    const arch = lower.includes('arm64') || lower.includes('aarch64') ? 'arm64' : 'x64';
    return {
      id: `macos-${arch}-dmg`,
      os: 'macos',
      arch,
      kind: 'dmg',
      label: arch === 'arm64' ? 'macOS Apple Silicon (.dmg)' : 'macOS Intel (.dmg)',
      recommended: true,
    };
  }
  if (lower.endsWith('.appimage')) {
    const arch = lower.includes('arm64') || lower.includes('aarch64') ? 'arm64' : 'x64';
    return {
      id: `linux-${arch}-appimage`,
      os: 'linux',
      arch,
      kind: 'appimage',
      label: arch === 'arm64' ? 'Linux ARM64 AppImage' : 'Linux Universal AppImage',
      recommended: true,
    };
  }
  if (lower.endsWith('.deb')) {
    const arch = lower.includes('arm64') || lower.includes('aarch64') ? 'arm64' : 'x64';
    return {
      id: `linux-${arch}-deb`,
      os: 'linux',
      arch,
      kind: 'deb',
      label: 'Debian / Ubuntu (.deb)',
      recommended: false,
    };
  }
  if (lower.endsWith('.tar.gz') && lower.includes('linux')) {
    const arch = lower.includes('arm64') || lower.includes('aarch64') ? 'arm64' : 'x64';
    return {
      id: `linux-${arch}-tarball`,
      os: 'linux',
      arch,
      kind: 'tarball',
      label: arch === 'arm64' ? 'Linux ARM64 Tarball (.tar.gz)' : 'Linux Tarball (.tar.gz)',
      recommended: false,
    };
  }
  return null;
}

const args = parseArgs(process.argv.slice(2));
const distDir = path.resolve(args.dir);

if (!fs.existsSync(distDir)) {
  console.error(`Directory not found: ${distDir}`);
  process.exit(1);
}

const entries = fs.readdirSync(distDir, { withFileTypes: true })
  .filter((e) => e.isFile())
  .map((e) => e.name)
  .sort();

const assets = [];
const checksumLines = [];

for (const filename of entries) {
  const meta = classifyArtifact(filename);
  if (!meta) continue;
  const fullPath = path.join(distDir, filename);
  const { sha256, sizeBytes } = sha256File(fullPath);
  const url = args.repo
    ? `https://github.com/${args.repo}/releases/download/${args.tag}/${filename}`
    : `downloads/${filename}`;

  assets.push({
    ...meta,
    filename,
    url,
    sha256,
    size_bytes: sizeBytes,
  });
  checksumLines.push(`${sha256}  ${filename}`);
}

const platforms = {};
for (const asset of assets) {
  const key = `${asset.os}-${asset.arch}`;
  if (!platforms[key] || asset.recommended) {
    platforms[key] = asset;
  }
}

const notesUrl = args.repo
  ? `https://github.com/${args.repo}/releases/tag/${args.tag}`
  : '';
const downloadPageUrl = args.site
  ? `${args.site}/download`
  : notesUrl;

const manifest = {
  version: args.version,
  tag: args.tag,
  published_at: new Date().toISOString(),
  github_repo: args.repo,
  notes_url: notesUrl,
  download_page_url: downloadPageUrl,
  summary: args.summary || `Tylos ${args.tag} — Native Rust & GPUI Multi-Agent IDE`,
  assets,
  platforms,
};

const manifestPath = path.join(distDir, 'latest.json');
fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + '\n', 'utf8');

const sumsPath = path.join(distDir, 'SHA256SUMS.txt');
fs.writeFileSync(sumsPath, checksumLines.join('\n') + (checksumLines.length ? '\n' : ''), 'utf8');

console.log(`Generated ${manifestPath} (${assets.length} release artifacts)`);
console.log(`Generated ${sumsPath}`);

if (args.caskOut && args.repo) {
  const armAsset = assets.find((a) => a.os === 'macos' && a.arch === 'arm64' && a.kind === 'dmg');
  const intelAsset = assets.find((a) => a.os === 'macos' && a.arch === 'x64' && a.kind === 'dmg');
  const cask = `cask "tylos" do
  arch arm: "arm64", intel: "x64"

  version "${args.version}"
  sha256 arm:   "${armAsset ? armAsset.sha256 : 'REPLACE_ARM64_SHA256'}",
         intel: "${intelAsset ? intelAsset.sha256 : 'REPLACE_X64_SHA256'}"

  url "https://github.com/${args.repo}/releases/download/v#{version}/Tylos-macos-#{arch}.dmg",
      verified: "github.com/${args.repo}/"
  name "Tylos"
  desc "Native Rust & GPUI code editor and multi-agent worktree orchestrator"
  homepage "${args.site || `https://github.com/${args.repo}`}"

  depends_on macos: ">= :monterey"

  app "Tylos.app"
  binary "#{appdir}/Tylos.app/Contents/MacOS/tylos-cli", target: "tylos"

  zap trash: [
    "~/Library/Application Support/Tylos",
    "~/Library/Caches/Tylos",
    "~/Library/Preferences/dev.tylos.desktop.plist",
  ]
end
`;
  fs.mkdirSync(path.dirname(path.resolve(args.caskOut)), { recursive: true });
  fs.writeFileSync(path.resolve(args.caskOut), cask, 'utf8');
  console.log(`Updated Homebrew Cask -> ${args.caskOut}`);
}
