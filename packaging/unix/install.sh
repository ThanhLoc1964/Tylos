#!/usr/bin/env bash
# Tylos One-Line macOS & Linux Installer
# Usage:
#   curl -fsSL https://<your-domain>/install.sh | sh
# Optional overrides:
#   TYLOS_GITHUB_REPO="owner/tylos" curl -fsSL ... | sh
#   TYLOS_VERSION="v0.1.0" curl -fsSL ... | sh

set -euo pipefail

REPO="${TYLOS_GITHUB_REPO:-__TYLOS_GITHUB_REPO__}"
TARGET_VERSION="${TYLOS_VERSION:-}"

if [[ -z "${REPO}" || "${REPO}" == "__TYLOS_GITHUB_REPO__" ]]; then
  echo "Error: TYLOS_GITHUB_REPO is not configured yet (e.g. TYLOS_GITHUB_REPO=owner/tylos)." >&2
  exit 1
fi

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"

case "${OS_RAW}" in
  Darwin) OS="macos" ;;
  Linux)  OS="linux" ;;
  *) echo "Unsupported OS: ${OS_RAW}" >&2; exit 1 ;;
esac

case "${ARCH_RAW}" in
  arm64|aarch64) ARCH="arm64" ;;
  x86_64|amd64)  ARCH="x64" ;;
  *) echo "Unsupported CPU architecture: ${ARCH_RAW}" >&2; exit 1 ;;
esac

if [[ -n "${TARGET_VERSION}" ]]; then
  API_URL="https://api.github.com/repos/${REPO}/releases/tags/${TARGET_VERSION}"
else
  API_URL="https://api.github.com/repos/${REPO}/releases/latest"
fi

echo "Fetching latest Tylos release for ${OS} (${ARCH}) from ${REPO}..."
RELEASE_JSON="$(curl -fsSL -H "Accept: application/vnd.github+json" -H "User-Agent: Tylos-Installer/1.0" "${API_URL}")"

if [[ "${OS}" == "macos" ]]; then
  ASSET_NAME="Tylos-macos-${ARCH}.dmg"
else
  ASSET_NAME="Tylos-linux-${ARCH}.tar.gz"
fi

DOWNLOAD_URL="$(printf '%s' "${RELEASE_JSON}" | grep -oE "\"browser_download_url\"[[:space:]]*:[[:space:]]*\"[^\"]*${ASSET_NAME}\"" | head -n 1 | sed -E 's/.*"([^"]+)"$/\1/')"
SUMS_URL="$(printf '%s' "${RELEASE_JSON}" | grep -oE '"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]*SHA256SUMS\.txt"' | head -n 1 | sed -E 's/.*"([^"]+)"$/\1/' || true)"

if [[ -z "${DOWNLOAD_URL}" ]]; then
  echo "Error: asset '${ASSET_NAME}' was not found in the latest release." >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

OUT_FILE="${TMP_DIR}/${ASSET_NAME}"
echo "Downloading ${ASSET_NAME}..."
curl -fL --progress-bar -o "${OUT_FILE}" "${DOWNLOAD_URL}"

if [[ -n "${SUMS_URL}" ]]; then
  curl -fsSL -o "${TMP_DIR}/SHA256SUMS.txt" "${SUMS_URL}" || true
  EXPECTED="$(grep " ${ASSET_NAME}$" "${TMP_DIR}/SHA256SUMS.txt" | awk '{print $1}' | tr '[:upper:]' '[:lower:]' || true)"
  if [[ -n "${EXPECTED}" ]]; then
    if command -v shasum >/dev/null 2>&1; then
      ACTUAL="$(shasum -a 256 "${OUT_FILE}" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
    elif command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "${OUT_FILE}" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
    else
      ACTUAL=""
    fi
    if [[ -n "${ACTUAL}" && "${ACTUAL}" != "${EXPECTED}" ]]; then
      echo "SHA-256 verification failed! Expected ${EXPECTED}, got ${ACTUAL}" >&2
      exit 1
    fi
    [[ -n "${ACTUAL}" ]] && echo "Verified SHA-256 checksum."
  fi
fi

if [[ "${OS}" == "macos" ]]; then
  MOUNT_DIR="${TMP_DIR}/mount"
  mkdir -p "${MOUNT_DIR}"
  hdiutil attach "${OUT_FILE}" -nobrowse -quiet -mountpoint "${MOUNT_DIR}"
  DEST_APP="/Applications/Tylos.app"
  if [[ ! -w "/Applications" ]]; then
    DEST_APP="${HOME}/Applications/Tylos.app"
    mkdir -p "${HOME}/Applications"
  fi
  rm -rf "${DEST_APP}"
  cp -R "${MOUNT_DIR}/Tylos.app" "${DEST_APP}"
  hdiutil detach "${MOUNT_DIR}" -quiet || true

  mkdir -p "${HOME}/.local/bin"
  ln -sf "${DEST_APP}/Contents/MacOS/tylos-cli" "${HOME}/.local/bin/tylos"
  echo "Installed Tylos to ${DEST_APP} and linked CLI at ~/.local/bin/tylos"
else
  tar -xzf "${OUT_FILE}" -C "${TMP_DIR}"
  EXTRACTED="$(find "${TMP_DIR}" -maxdepth 1 -type d -name 'tylos-*' | head -n 1)"
  if [[ -x "${EXTRACTED}/install-local.sh" ]]; then
    "${EXTRACTED}/install-local.sh"
  else
    mkdir -p "${HOME}/.local/bin"
    cp "${EXTRACTED}/bin/"* "${HOME}/.local/bin/"
    chmod +x "${HOME}/.local/bin/tylos"*
  fi
  echo "Done! Ensure ~/.local/bin is in your PATH, then run: tylos"
fi
