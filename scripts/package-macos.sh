#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$PATH:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin"
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target-macos}"
DIST_DIR="${ROOT_DIR}/dist/macos"
APP_BUNDLE="${DIST_DIR}/dorat.app"
VERSION="$(awk -F '"' '/^version =/{print $2; exit}' "${ROOT_DIR}/Cargo.toml")"

ARCH="$(uname -m)"
if [[ "${ARCH}" == "arm64" ]]; then
  ARCH="aarch64"
fi
RUST_TRIPLE="${ARCH}-apple-darwin"
ZIG_TARGET="${ARCH}-macos"

DORAT_VT_CACHE_ROOT="${TARGET_DIR}/ghostty-vt" \
  "${ROOT_DIR}/scripts/build-libghostty-vt.sh" "${ZIG_TARGET}" "${RUST_TRIPLE}"

echo "Building dorat release binary (${RUST_TRIPLE})..."
(
  cd "${ROOT_DIR}"
  CARGO_TARGET_DIR="${TARGET_DIR}" \
  DORAT_GHOSTTY_VT_LIB_DIR="${TARGET_DIR}/ghostty-vt/${RUST_TRIPLE}" \
    cargo build --release -p dorat
)

BIN_PATH="${TARGET_DIR}/release/dorat"
BIN_SIZE_BYTES="$(stat -f%z "${BIN_PATH}")"
BIN_SIZE_MB="$(awk "BEGIN {printf \"%.2f\", ${BIN_SIZE_BYTES} / 1048576}")"
echo "Release binary: ${BIN_PATH} (${BIN_SIZE_MB} MB)"
otool -L "${BIN_PATH}"

rm -rf "${APP_BUNDLE}"
mkdir -p "${APP_BUNDLE}/Contents/MacOS" "${APP_BUNDLE}/Contents/Resources"
cp "${BIN_PATH}" "${APP_BUNDLE}/Contents/MacOS/dorat"
chmod +x "${APP_BUNDLE}/Contents/MacOS/dorat"

APP_ICNS="${ROOT_DIR}/assets/icons/app/dorat.icns"
if [[ ! -f "${APP_ICNS}" ]]; then
  echo "ERROR: Missing macOS app icon ${APP_ICNS}; run ./scripts/build-icons.sh first" >&2
  exit 1
fi
cp "${APP_ICNS}" "${APP_BUNDLE}/Contents/Resources/dorat.icns"

cat > "${APP_BUNDLE}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>dorat</string>
  <key>CFBundleDisplayName</key>
  <string>dorat</string>
  <key>CFBundleIdentifier</key>
  <string>dev.dorat.terminal</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleExecutable</key>
  <string>dorat</string>
  <key>CFBundleIconFile</key>
  <string>dorat</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>LSMinimumSystemVersion</key>
  <string>15.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
EOF

SIGN_IDENTITY="${DORAT_CODESIGN_IDENTITY:--}"
codesign --force --deep --sign "${SIGN_IDENTITY}" "${APP_BUNDLE}"

ZIP_PATH="${DIST_DIR}/dorat-macos-${ARCH}.zip"
rm -f "${ZIP_PATH}"
ditto -c -k --norsrc --keepParent "${APP_BUNDLE}" "${ZIP_PATH}"
ZIP_SIZE_BYTES="$(stat -f%z "${ZIP_PATH}")"
ZIP_SIZE_MB="$(awk "BEGIN {printf \"%.2f\", ${ZIP_SIZE_BYTES} / 1048576}")"
echo "Packaged ${APP_BUNDLE} and ${ZIP_PATH} (${ZIP_SIZE_MB} MB, signed with: ${SIGN_IDENTITY})."
