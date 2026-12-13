#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$HOME/.cargo/bin:/opt/homebrew/opt/llvm/bin:/opt/homebrew/opt/lld/bin:/usr/local/opt/llvm/bin:/usr/local/opt/lld/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target-windows}"
VT_ROOT="${DORAT_VT_CACHE_ROOT:-${ROOT_DIR}/target-macos/ghostty-vt}"
DIST_ROOT="${ROOT_DIR}/dist/windows"
XWIN_ARCHES="x86_64,aarch64"

usage() {
  cat <<'EOF'
Usage: ./scripts/package-windows.sh [x64|arm64|all ...]

Cross-compiles and packages Dorat Windows release archive(s) on macOS/Linux using
cargo-xwin, LLVM/LLD, Zig (libghostty-vt vt-1.1.0), and bundled ConPTY runtime files.

Defaults to: x64
EOF
}

ARCH_ARGS=()
if [[ $# -eq 0 ]]; then
  ARCH_ARGS=(x64)
else
  for arg in "$@"; do
    case "${arg}" in
      -h|--help)
        usage
        exit 0
        ;;
      all)
        ARCH_ARGS+=(x64 arm64)
        ;;
      x64|arm64)
        ARCH_ARGS+=("${arg}")
        ;;
      *)
        echo "ERROR: Unsupported Windows arch '${arg}' (expected x64, arm64, or all)" >&2
        usage >&2
        exit 1
        ;;
    esac
  done
fi

for tool in rustup cargo-xwin zig clang-cl clang lld-link llvm-lib zip unzip; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "ERROR: Required tool '${tool}' not found in PATH." >&2
    echo "Install on macOS via: rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc && brew install llvm lld zig && cargo install cargo-xwin --locked" >&2
    exit 1
  fi
done

APP_ICO="${ROOT_DIR}/assets/icons/app/dorat.ico"
if [[ ! -f "${APP_ICO}" ]]; then
  echo "ERROR: Missing Windows app icon ${APP_ICO}; run ./scripts/build-icons.sh first" >&2
  exit 1
fi

find_xwin_dir() {
  local REQ_ARCH="${1:-}"
  for cand in \
    "${DORAT_XWIN_DIR:-}" \
    "${XWIN_CACHE_DIR:-}" \
    "$HOME/Library/Caches/cargo-xwin/xwin" \
    "$HOME/.cache/cargo-xwin/xwin"; do
    if [[ -n "${cand}" && -d "${cand}/crt/include" && -d "${cand}/sdk/include/ucrt" ]]; then
      if [[ -z "${REQ_ARCH}" || -d "${cand}/sdk/lib/ucrt/${REQ_ARCH}" ]]; then
        echo "${cand}"
        return 0
      fi
    fi
  done
  return 1
}

package_one_arch() {
  local ARCH="$1"
  local RUST_TRIPLE ZIG_TARGET CROSS_COMPILER XWIN_REQ_ARCH
  case "${ARCH}" in
    x64)
      RUST_TRIPLE="x86_64-pc-windows-msvc"
      ZIG_TARGET="x86_64-windows-msvc"
      CROSS_COMPILER="clang-cl"
      XWIN_REQ_ARCH="x86_64"
      ;;
    arm64)
      RUST_TRIPLE="aarch64-pc-windows-msvc"
      ZIG_TARGET="aarch64-windows-msvc"
      # ring 0.17 invokes `clang` directly on aarch64-pc-windows-msvc; clang-cl's /imsvc breaks it.
      CROSS_COMPILER="clang"
      XWIN_REQ_ARCH="aarch64"
      ;;
  esac

  if ! rustup target list --installed | grep -x "${RUST_TRIPLE}" >/dev/null; then
    echo "ERROR: Rust target '${RUST_TRIPLE}' is not installed. Run: rustup target add ${RUST_TRIPLE}" >&2
    exit 1
  fi

  local CONPTY_DIR="${DORAT_CONPTY_SOURCE_DIR:-${ROOT_DIR}/3rd/tildaz/vendor/conpty/${ARCH}}"
  local CONPTY_DLL="${CONPTY_DIR}/conpty.dll"
  local OPEN_CONSOLE_EXE="${CONPTY_DIR}/OpenConsole.exe"
  if [[ ! -f "${CONPTY_DLL}" || ! -f "${OPEN_CONSOLE_EXE}" ]]; then
    echo "ERROR: Missing bundled ConPTY runtime files in ${CONPTY_DIR} (expected conpty.dll and OpenConsole.exe)" >&2
    exit 1
  fi

  # Ensure cargo-xwin CRT/SDK cache is populated for the requested arch before building libghostty-vt.
  local XWIN_DIR=""
  if ! XWIN_DIR="$(find_xwin_dir "${XWIN_REQ_ARCH}")"; then
    echo "Populating cargo-xwin MSVC CRT & Windows SDK cache (${XWIN_ARCHES})..."
    (
      cd "${ROOT_DIR}"
      CARGO_TARGET_DIR="${TARGET_DIR}" \
        cargo-xwin check --target "${RUST_TRIPLE}" -p dorat-core --xwin-arch "${XWIN_ARCHES}"
    )
    XWIN_DIR="$(find_xwin_dir "${XWIN_REQ_ARCH}")"
  fi

  DORAT_XWIN_DIR="${XWIN_DIR}" \
  DORAT_VT_CACHE_ROOT="${VT_ROOT}" \
    "${ROOT_DIR}/scripts/build-libghostty-vt.sh" "${ZIG_TARGET}" "${RUST_TRIPLE}"

  local WIN_RUSTFLAGS="${RUSTFLAGS:-}"
  if [[ "${WIN_RUSTFLAGS}" != *"crt-static"* ]]; then
    WIN_RUSTFLAGS="${WIN_RUSTFLAGS:+${WIN_RUSTFLAGS} }-C target-feature=+crt-static"
  fi
  if [[ "${WIN_RUSTFLAGS}" != *"/IGNORE:4099"* ]]; then
    WIN_RUSTFLAGS="${WIN_RUSTFLAGS} -C link-arg=/IGNORE:4099"
  fi

  echo "Building dorat.exe (${RUST_TRIPLE}, release, static CRT)..."
  (
    cd "${ROOT_DIR}"
    CARGO_TARGET_DIR="${TARGET_DIR}" \
    DORAT_GHOSTTY_VT_LIB_DIR="${VT_ROOT}/${RUST_TRIPLE}" \
    RUSTFLAGS="${WIN_RUSTFLAGS}" \
      cargo-xwin build --release --target "${RUST_TRIPLE}" -p dorat \
        --cross-compiler "${CROSS_COMPILER}" \
        --xwin-arch "${XWIN_ARCHES}"
  )

  local BIN_PATH="${TARGET_DIR}/${RUST_TRIPLE}/release/dorat.exe"
  if [[ ! -f "${BIN_PATH}" ]]; then
    echo "ERROR: Expected release binary not found: ${BIN_PATH}" >&2
    exit 1
  fi

  if command -v llvm-readobj >/dev/null 2>&1; then
    local IMPORTS
    IMPORTS="$(llvm-readobj --coff-imports "${BIN_PATH}" | grep -E "Name:" || true)"
    if grep -qi "VCRUNTIME140" <<<"${IMPORTS}"; then
      echo "ERROR: ${BIN_PATH} unexpectedly depends on VCRUNTIME140.dll" >&2
      echo "${IMPORTS}" >&2
      exit 1
    fi
    if ! llvm-readobj --coff-resources "${BIN_PATH}" | grep "Type: ICON" >/dev/null; then
      echo "ERROR: ${BIN_PATH} is missing embedded Win32 ICON resources" >&2
      exit 1
    fi
  fi

  local STAGE_DIR="${DIST_ROOT}/dorat-${ARCH}"
  local INTERNAL_DIR="${STAGE_DIR}/_internal"
  rm -rf "${STAGE_DIR}"
  mkdir -p "${INTERNAL_DIR}"
  cp "${BIN_PATH}" "${STAGE_DIR}/dorat.exe"
  cp "${CONPTY_DLL}" "${INTERNAL_DIR}/conpty.dll"
  cp "${OPEN_CONSOLE_EXE}" "${INTERNAL_DIR}/OpenConsole.exe"

  local ZIP_PATH="${DIST_ROOT}/dorat-windows-${ARCH}.zip"
  rm -f "${ZIP_PATH}"
  (
    cd "${STAGE_DIR}"
    zip -q -r "${ZIP_PATH}" dorat.exe _internal
  )

  if [[ ! -f "${INTERNAL_DIR}/conpty.dll" || ! -f "${INTERNAL_DIR}/OpenConsole.exe" ]]; then
    echo "ERROR: Verification failed: _internal/conpty.dll or _internal/OpenConsole.exe missing" >&2
    exit 1
  fi

  local BIN_BYTES ZIP_BYTES BIN_MB ZIP_MB
  BIN_BYTES="$(wc -c < "${BIN_PATH}" | tr -d ' ')"
  ZIP_BYTES="$(wc -c < "${ZIP_PATH}" | tr -d ' ')"
  BIN_MB="$(awk "BEGIN {printf \"%.2f\", ${BIN_BYTES} / 1048576}")"
  ZIP_MB="$(awk "BEGIN {printf \"%.2f\", ${ZIP_BYTES} / 1048576}")"
  echo "Packaged ${ZIP_PATH} (${ZIP_MB} MB; dorat.exe: ${BIN_MB} MB + _internal/conpty.dll + _internal/OpenConsole.exe)"
}

for arch in "${ARCH_ARGS[@]}"; do
  package_one_arch "${arch}"
done
