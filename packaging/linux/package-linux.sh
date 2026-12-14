#!/usr/bin/env bash
# Builds distributable Linux packages:
#   1. Tylos-linux-<arch>.tar.gz (universal archive with install-local.sh)
#   2. Tylos-linux-<arch>.deb (Debian / Ubuntu native package)
#   3. Tylos-linux-<arch>.AppImage (universal single-file executable, when appimagetool is available)
#
# Usage:
#   packaging/linux/package-linux.sh <arch: x64|arm64> <version> <target-release-dir> <out-dir>

set -euo pipefail

ARCH="${1:?missing arch (x64|arm64)}"
VERSION="${2:?missing version}"
BIN_DIR="${3:?missing release binary directory}"
OUT_DIR="${4:?missing output directory}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
LOGO_PNG="${REPO_ROOT}/crates/tylos-ui/assets/tylos-logo.png"

DEB_ARCH="amd64"
APPIMAGE_ARCH="x86_64"
if [[ "${ARCH}" == "arm64" ]]; then
  DEB_ARCH="arm64"
  APPIMAGE_ARCH="aarch64"
fi

mkdir -p "${OUT_DIR}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "${STAGE_DIR}"' EXIT

for req in tylos; do
  if [[ ! -f "${BIN_DIR}/${req}" ]]; then
    echo "Error: missing required binary ${BIN_DIR}/${req}" >&2
    exit 1
  fi
done

# 1. Generic tarball (works on Arch, Fedora, NixOS, openSUSE, Ubuntu, etc.)
TAR_ROOT="${STAGE_DIR}/tylos-${VERSION}-linux-${ARCH}"
mkdir -p "${TAR_ROOT}/bin"
for bin in tylos tylosd tylos-cli; do
  if [[ -f "${BIN_DIR}/${bin}" ]]; then
    cp "${BIN_DIR}/${bin}" "${TAR_ROOT}/bin/${bin}"
    chmod +x "${TAR_ROOT}/bin/${bin}"
  fi
done
cp "${SCRIPT_DIR}/tylos.desktop" "${TAR_ROOT}/tylos.desktop"
[[ -f "${LOGO_PNG}" ]] && cp "${LOGO_PNG}" "${TAR_ROOT}/tylos.png"

cat > "${TAR_ROOT}/install-local.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p "${HOME}/.local/bin" "${HOME}/.local/share/applications" "${HOME}/.local/share/icons/hicolor/256x256/apps"
for bin in tylos tylosd tylos-cli; do
  if [[ -f "${SELF_DIR}/bin/${bin}" ]]; then
    install -m 755 "${SELF_DIR}/bin/${bin}" "${HOME}/.local/bin/${bin}"
  fi
done
[[ -f "${SELF_DIR}/tylos.png" ]] && install -m 644 "${SELF_DIR}/tylos.png" "${HOME}/.local/share/icons/hicolor/256x256/apps/tylos.png"
sed "s|Exec=tylos %F|Exec=${HOME}/.local/bin/tylos %F|g" "${SELF_DIR}/tylos.desktop" > "${HOME}/.local/share/applications/tylos.desktop"
echo "Installed Tylos into ~/.local/bin and ~/.local/share/applications/tylos.desktop"
EOF
chmod +x "${TAR_ROOT}/install-local.sh"

TAR_PATH="${OUT_DIR}/Tylos-linux-${ARCH}.tar.gz"
tar -C "${STAGE_DIR}" -czf "${TAR_PATH}" "tylos-${VERSION}-linux-${ARCH}"
echo "Created Linux tarball: ${TAR_PATH}"

# 2. Debian / Ubuntu .deb package
if command -v dpkg-deb >/dev/null 2>&1; then
  DEB_ROOT="${STAGE_DIR}/deb-pkg"
  mkdir -p "${DEB_ROOT}/DEBIAN" \
    "${DEB_ROOT}/usr/bin" \
    "${DEB_ROOT}/usr/share/applications" \
    "${DEB_ROOT}/usr/share/icons/hicolor/256x256/apps"

  for bin in tylos tylosd tylos-cli; do
    if [[ -f "${BIN_DIR}/${bin}" ]]; then
      install -m 755 "${BIN_DIR}/${bin}" "${DEB_ROOT}/usr/bin/${bin}"
    fi
  done
  install -m 644 "${SCRIPT_DIR}/tylos.desktop" "${DEB_ROOT}/usr/share/applications/tylos.desktop"
  [[ -f "${LOGO_PNG}" ]] && install -m 644 "${LOGO_PNG}" "${DEB_ROOT}/usr/share/icons/hicolor/256x256/apps/tylos.png"

  INSTALLED_KB="$(du -sk "${DEB_ROOT}/usr" | awk '{print $1}')"
  cat > "${DEB_ROOT}/DEBIAN/control" <<EOF
Package: tylos
Version: ${VERSION}
Section: devel
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_KB}
Maintainer: Tylos Project <release@tylos.dev>
Depends: libc6, libvulkan1, libxkbcommon0, libwayland-client0 | libx11-6
Description: Native Rust & GPUI code editor and multi-agent worktree orchestrator
 Tylos starts in under 150 ms, manages multi-repo Git workspaces, and runs AI
 coding agents in isolated worktrees with a persistent background daemon.
EOF

  DEB_PATH="${OUT_DIR}/Tylos-linux-${ARCH}.deb"
  dpkg-deb --root-owner-group --build "${DEB_ROOT}" "${DEB_PATH}"
  echo "Created Debian package: ${DEB_PATH}"
fi

# 3. Universal AppImage
APPIMAGETOOL="$(command -v appimagetool || command -v appimagetool-x86_64.AppImage || true)"
if [[ -n "${APPIMAGETOOL}" ]]; then
  APPDIR="${STAGE_DIR}/Tylos.AppDir"
  mkdir -p "${APPDIR}/usr/bin" "${APPDIR}/usr/share/applications" "${APPDIR}/usr/share/icons/hicolor/256x256/apps"
  for bin in tylos tylosd tylos-cli; do
    if [[ -f "${BIN_DIR}/${bin}" ]]; then
      install -m 755 "${BIN_DIR}/${bin}" "${APPDIR}/usr/bin/${bin}"
    fi
  done
  install -m 644 "${SCRIPT_DIR}/tylos.desktop" "${APPDIR}/tylos.desktop"
  install -m 644 "${SCRIPT_DIR}/tylos.desktop" "${APPDIR}/usr/share/applications/tylos.desktop"
  if [[ -f "${LOGO_PNG}" ]]; then
    install -m 644 "${LOGO_PNG}" "${APPDIR}/tylos.png"
    install -m 644 "${LOGO_PNG}" "${APPDIR}/usr/share/icons/hicolor/256x256/apps/tylos.png"
  fi
  cat > "${APPDIR}/AppRun" <<'EOF'
#!/usr/bin/env bash
SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="${SELF_DIR}/usr/bin:${PATH}"
exec "${SELF_DIR}/usr/bin/tylos" "$@"
EOF
  chmod +x "${APPDIR}/AppRun"

  APPIMAGE_PATH="${OUT_DIR}/Tylos-linux-${ARCH}.AppImage"
  ARCH="${APPIMAGE_ARCH}" APPIMAGE_EXTRACT_AND_RUN=1 "${APPIMAGETOOL}" "${APPDIR}" "${APPIMAGE_PATH}"
  chmod +x "${APPIMAGE_PATH}"
  echo "Created Linux AppImage: ${APPIMAGE_PATH}"
fi
