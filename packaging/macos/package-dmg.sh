#!/usr/bin/env bash
# Builds a distributable macOS Tylos.app bundle and drag-to-Applications .dmg image.
# Usage:
#   packaging/macos/package-dmg.sh <arch: arm64|x64> <version> <target-release-dir> <out-dir>

set -euo pipefail

ARCH="${1:?missing arch (arm64|x64)}"
VERSION="${2:?missing version}"
BIN_DIR="${3:?missing release binary directory}"
OUT_DIR="${4:?missing output directory}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
LOGO_PNG="${REPO_ROOT}/crates/tylos-ui/assets/tylos-logo.png"

mkdir -p "${OUT_DIR}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "${STAGE_DIR}"' EXIT

APP_DIR="${STAGE_DIR}/Tylos.app"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

# Copy binaries
for bin in tylos tylosd tylos-cli; do
  if [[ -f "${BIN_DIR}/${bin}" ]]; then
    cp "${BIN_DIR}/${bin}" "${APP_DIR}/Contents/MacOS/${bin}"
    chmod +x "${APP_DIR}/Contents/MacOS/${bin}"
  elif [[ "${bin}" == "tylos" ]]; then
    echo "Error: missing required binary ${BIN_DIR}/tylos" >&2
    exit 1
  fi
done

# Render Info.plist with version
sed "s/__VERSION__/${VERSION}/g" "${SCRIPT_DIR}/Info.plist.template" > "${APP_DIR}/Contents/Info.plist"

# Build Tylos.icns from high-res PNG using macOS sips + iconutil
if [[ -f "${LOGO_PNG}" ]] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  ICONSET="${STAGE_DIR}/Tylos.iconset"
  mkdir -p "${ICONSET}"
  for sz in 16 32 128 256 512; do
    sips -z "${sz}" "${sz}" "${LOGO_PNG}" --out "${ICONSET}/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "${sz2}" "${sz2}" "${LOGO_PNG}" --out "${ICONSET}/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "${ICONSET}" -o "${APP_DIR}/Contents/Resources/Tylos.icns"
fi

# Code signing: use Apple Developer identity when supplied via CI secrets, else ad-hoc sign
if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  echo "Signing Tylos.app with Developer ID: ${APPLE_SIGNING_IDENTITY}"
  codesign --force --deep --options runtime --timestamp --sign "${APPLE_SIGNING_IDENTITY}" "${APP_DIR}"
else
  echo "Ad-hoc signing Tylos.app (no APPLE_SIGNING_IDENTITY set)"
  codesign --force --deep --sign - "${APP_DIR}" || true
fi

# Assemble DMG root with /Applications symlink
DMG_ROOT="${STAGE_DIR}/dmg-root"
mkdir -p "${DMG_ROOT}"
cp -R "${APP_DIR}" "${DMG_ROOT}/Tylos.app"
ln -s /Applications "${DMG_ROOT}/Applications"

DMG_PATH="${OUT_DIR}/Tylos-macos-${ARCH}.dmg"
rm -f "${DMG_PATH}"
hdiutil create \
  -volname "Tylos ${VERSION}" \
  -srcfolder "${DMG_ROOT}" \
  -ov \
  -format UDZO \
  -imagekey zlib-level=9 \
  "${DMG_PATH}"

if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  codesign --force --timestamp --sign "${APPLE_SIGNING_IDENTITY}" "${DMG_PATH}"
fi

if [[ -n "${APPLE_NOTARY_APPLE_ID:-}" && -n "${APPLE_NOTARY_PASSWORD:-}" && -n "${APPLE_TEAM_ID:-}" ]]; then
  echo "Submitting ${DMG_PATH} to Apple notarization service..."
  xcrun notarytool submit "${DMG_PATH}" \
    --apple-id "${APPLE_NOTARY_APPLE_ID}" \
    --password "${APPLE_NOTARY_PASSWORD}" \
    --team-id "${APPLE_TEAM_ID}" \
    --wait
  xcrun stapler staple "${DMG_PATH}"
fi

echo "Created macOS DMG: ${DMG_PATH}"
