#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GHOSTTY_DIR="${DORAT_GHOSTTY_DIR:-${ROOT_DIR}/3rd/ghostty}"
GHOSTTY_REPO="${DORAT_GHOSTTY_REPO:-https://github.com/ghostty-org/ghostty.git}"
TAG="vt-1.1.0"
EXPECTED_COMMIT="58deb5fb92503433c9da25047f9e7932b0ef1a2c"

HOST_ARCH="$(uname -m)"
if [[ "${HOST_ARCH}" == "arm64" ]]; then
  HOST_ARCH="aarch64"
fi
HOST_OS="$(uname -s)"
case "${HOST_OS}" in
  Darwin)
    DEFAULT_ZIG_TARGET="${HOST_ARCH}-macos"
    DEFAULT_RUST_TRIPLE="${HOST_ARCH}-apple-darwin"
    ;;
  Linux)
    DEFAULT_ZIG_TARGET="${HOST_ARCH}-linux-gnu"
    DEFAULT_RUST_TRIPLE="${HOST_ARCH}-unknown-linux-gnu"
    ;;
  *)
    echo "Unsupported host OS for shell script: ${HOST_OS}" >&2
    exit 1
    ;;
esac

ZIG_TARGET="${1:-${DEFAULT_ZIG_TARGET}}"
RUST_TRIPLE="${2:-${DEFAULT_RUST_TRIPLE}}"
OUT_ROOT="${DORAT_VT_CACHE_ROOT:-${ROOT_DIR}/target-macos/ghostty-vt}"
OUT_PREFIX="${OUT_ROOT}/${RUST_TRIPLE}"
DEPS_CACHE="${OUT_ROOT}/zig-deps-cache"

export PATH="$PATH:$HOME/.cargo/bin:/opt/homebrew/opt/llvm/bin:/opt/homebrew/opt/lld/bin:/usr/local/opt/llvm/bin:/usr/local/opt/lld/bin:/opt/homebrew/bin:/usr/local/bin"
ZIG_BIN="${ZIG:-$(command -v zig || true)}"
if [[ -z "${ZIG_BIN}" ]]; then
  echo "zig 0.17.x not found in PATH" >&2
  exit 1
fi

if [[ ! -d "${GHOSTTY_DIR}/.git" ]]; then
  echo "Cloning upstream ghostty ${TAG} into ${GHOSTTY_DIR}..."
  mkdir -p "$(dirname "${GHOSTTY_DIR}")"
  git clone --depth 1 --branch "${TAG}" "${GHOSTTY_REPO}" "${GHOSTTY_DIR}"
elif ! git -C "${GHOSTTY_DIR}" rev-parse --verify "${TAG}^{commit}" >/dev/null 2>&1; then
  echo "Fetching ghostty tag ${TAG} in ${GHOSTTY_DIR}..."
  git -C "${GHOSTTY_DIR}" fetch --depth 1 origin "refs/tags/${TAG}:refs/tags/${TAG}"
fi

ACTUAL_COMMIT="$(git -C "${GHOSTTY_DIR}" rev-parse "${TAG}^{commit}")"
if [[ "${ACTUAL_COMMIT}" != "${EXPECTED_COMMIT}" ]]; then
  echo "ERROR: ${TAG}^{commit} is ${ACTUAL_COMMIT}, expected ${EXPECTED_COMMIT}" >&2
  exit 1
fi

IS_WINDOWS_TARGET=0
EXPECTED_STATIC_LIB="libghostty-vt.a"
if [[ "${ZIG_TARGET}" == *windows* || "${RUST_TRIPLE}" == *windows* ]]; then
  IS_WINDOWS_TARGET=1
  EXPECTED_STATIC_LIB="ghostty-vt-static.lib"
fi

if [[ -f "${OUT_PREFIX}/lib/${EXPECTED_STATIC_LIB}" && "${FORCE_REBUILD:-0}" != "1" ]]; then
  echo "libghostty-vt (${TAG}) already built at ${OUT_PREFIX}"
  exit 0
fi

TMP_WORK="$(mktemp -d "${TMPDIR:-/tmp}/dorat-ghostty-vt.XXXXXX")"
EMPTY_CACHE="$(mktemp -d "${TMPDIR:-/tmp}/dorat-zig-empty.XXXXXX")"
MERGED_CRT=""
LIBC_FILE=""
BUILD_LOG="$(mktemp "${TMPDIR:-/tmp}/dorat-ghostty-vt-log.XXXXXX")"
cleanup() {
  rm -rf "${TMP_WORK}" "${EMPTY_CACHE}" "${BUILD_LOG}"
  if [[ -n "${MERGED_CRT}" ]]; then
    rm -rf "${MERGED_CRT}"
  fi
  if [[ -n "${LIBC_FILE}" ]]; then
    rm -f "${LIBC_FILE}"
  fi
}
trap cleanup EXIT

mkdir -p "${OUT_PREFIX}" "${DEPS_CACHE}"
rm -f "${OUT_PREFIX}/lib/${EXPECTED_STATIC_LIB}"
git -C "${GHOSTTY_DIR}" archive "${TAG}" | tar -x -C "${TMP_WORK}"

if [[ ! -d "${DEPS_CACHE}/p" ]]; then
  echo "Fetching libghostty-vt offline Zig dependencies..."
  (
    cd "${TMP_WORK}"
    ZIG_GLOBAL_CACHE_DIR="${DEPS_CACHE}" ./nix/build-support/fetch-zig-cache.sh deps/libghostty-vt.txt
  )
fi

ZIG_EXTRA_ARGS=()
if [[ "${IS_WINDOWS_TARGET}" == "1" && "${ZIG_TARGET}" == *msvc* ]]; then
  XWIN_DIR=""
  for cand in \
    "${DORAT_XWIN_DIR:-}" \
    "${XWIN_CACHE_DIR:-}" \
    "$HOME/Library/Caches/cargo-xwin/xwin" \
    "$HOME/.cache/cargo-xwin/xwin"; do
    if [[ -n "${cand}" && -d "${cand}/crt/include" && -d "${cand}/sdk/include/ucrt" ]]; then
      XWIN_DIR="${cand}"
      break
    fi
  done

  if [[ -z "${XWIN_DIR}" ]]; then
    echo "ERROR: Windows MSVC SDK/CRT cache (xwin) not found. Run ./scripts/package-windows.sh or cargo-xwin once to populate it, or set DORAT_XWIN_DIR." >&2
    exit 1
  fi

  case "${ZIG_TARGET}" in
    x86_64-*) XWIN_ARCH="x86_64" ;;
    aarch64-*) XWIN_ARCH="aarch64" ;;
    *)
      echo "ERROR: Unsupported Windows target architecture for Zig: ${ZIG_TARGET}" >&2
      exit 1
      ;;
  esac

  if [[ ! -d "${XWIN_DIR}/sdk/lib/ucrt/${XWIN_ARCH}" || ! -d "${XWIN_DIR}/crt/lib/${XWIN_ARCH}" || ! -d "${XWIN_DIR}/sdk/lib/um/${XWIN_ARCH}" ]]; then
    echo "ERROR: xwin cache at ${XWIN_DIR} is missing libraries for arch '${XWIN_ARCH}'. Re-run with --xwin-arch x86_64,aarch64." >&2
    exit 1
  fi

  LIBC_FILE="$(mktemp "${TMPDIR:-/tmp}/dorat-win-libc.XXXXXX")"
  if [[ "${HOST_OS}" == "Darwin" ]]; then
    DARWIN_SDK="$(xcrun --show-sdk-path)"
    MERGED_CRT="$(mktemp -d "${TMPDIR:-/tmp}/dorat-merged-crt.XXXXXX")"
    # Zig 0.17 passes --libc to both the macOS host configurer and the Windows target.
    # Merge macOS libSystem.tbd with xwin UCRT libs in a temporary crt_dir so both resolve.
    ln -s "${DARWIN_SDK}/usr/lib/libSystem.tbd" "${MERGED_CRT}/libSystem.tbd"
    for f in "${XWIN_DIR}/sdk/lib/ucrt/${XWIN_ARCH}"/*; do
      ln -s "$f" "${MERGED_CRT}/$(basename "$f")"
    done
    cat > "${LIBC_FILE}" <<EOF
include_dir=${XWIN_DIR}/sdk/include/ucrt
sys_include_dir=${XWIN_DIR}/crt/include
cc_dir=
crt_dir=${MERGED_CRT}
msvc_lib_dir=${XWIN_DIR}/crt/lib/${XWIN_ARCH}
kernel32_lib_dir=${XWIN_DIR}/sdk/lib/um/${XWIN_ARCH}
darwin_sdk_dir=${DARWIN_SDK}
EOF
  else
    cat > "${LIBC_FILE}" <<EOF
include_dir=${XWIN_DIR}/sdk/include/ucrt
sys_include_dir=${XWIN_DIR}/crt/include
cc_dir=
crt_dir=${XWIN_DIR}/sdk/lib/ucrt/${XWIN_ARCH}
msvc_lib_dir=${XWIN_DIR}/crt/lib/${XWIN_ARCH}
kernel32_lib_dir=${XWIN_DIR}/sdk/lib/um/${XWIN_ARCH}
darwin_sdk_dir=
EOF
  fi
  ZIG_EXTRA_ARGS+=(--libc "${LIBC_FILE}")
fi

echo "Building libghostty-vt ${TAG} (${ACTUAL_COMMIT}) for ${ZIG_TARGET} -> ${OUT_PREFIX}"
set +e
(
  cd "${TMP_WORK}"
  ZIG_GLOBAL_CACHE_DIR="${EMPTY_CACHE}" \
    "${ZIG_BIN}" build \
      --system "${DEPS_CACHE}/p" \
      ${ZIG_EXTRA_ARGS[@]+"${ZIG_EXTRA_ARGS[@]}"} \
      --prefix "${OUT_PREFIX}" \
      -Demit-lib-vt \
      -Doptimize=ReleaseFast \
      -Dsimd=true \
      -Dstrip=true \
      -Dcpu=baseline \
      -Demit-xcframework=false \
      -Dvt-features=-kitty-graphics \
      -Dlib-version-string=1.1.0 \
      -Dtarget="${ZIG_TARGET}"
) >"${BUILD_LOG}" 2>&1
ZIG_RC=$?
set -e

if [[ "${ZIG_RC}" -ne 0 ]]; then
  # Upstream ghostty vt-1.1.0 invokes std.zig.WindowsSdk.find (Windows-registry-only)
  # exclusively for the unused shared DLL target (ghostty-vt.dll). The static library
  # (ghostty-vt-static.lib) builds and installs cleanly without it.
  if [[ "${IS_WINDOWS_TARGET}" == "1" \
    && -s "${OUT_PREFIX}/lib/${EXPECTED_STATIC_LIB}" \
    && "$(grep -c "unable to find the Windows SDK: NotFound" "${BUILD_LOG}")" -ge 1 \
    && "$(grep -c "compile lib ghostty-vt-static" "${BUILD_LOG}")" -eq 0 ]]; then
    echo "Note: skipped unused shared DLL target on non-Windows host; static archive ${EXPECTED_STATIC_LIB} built cleanly."
  else
    cat "${BUILD_LOG}" >&2
    exit "${ZIG_RC}"
  fi
fi

if [[ ! -s "${OUT_PREFIX}/lib/${EXPECTED_STATIC_LIB}" ]]; then
  echo "ERROR: expected static library missing: ${OUT_PREFIX}/lib/${EXPECTED_STATIC_LIB}" >&2
  cat "${BUILD_LOG}" >&2
  exit 1
fi

if command -v llvm-nm >/dev/null 2>&1; then
  if ! llvm-nm --defined-only "${OUT_PREFIX}/lib/${EXPECTED_STATIC_LIB}" 2>/dev/null | grep "ghostty_terminal_new" >/dev/null; then
    echo "ERROR: ${EXPECTED_STATIC_LIB} does not export ghostty_terminal_new" >&2
    exit 1
  fi
fi

echo "Built libghostty-vt successfully:"
ls -lh "${OUT_PREFIX}/lib/"
