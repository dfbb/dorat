#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GHOSTTY_DIR="${ROOT_DIR}/3rd/ghostty"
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

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
ZIG_BIN="${ZIG:-$(command -v zig || true)}"
if [[ -z "${ZIG_BIN}" ]]; then
  echo "zig 0.17.x not found in PATH" >&2
  exit 1
fi

ACTUAL_COMMIT="$(git -C "${GHOSTTY_DIR}" rev-parse "${TAG}^{commit}")"
if [[ "${ACTUAL_COMMIT}" != "${EXPECTED_COMMIT}" ]]; then
  echo "ERROR: ${TAG}^{commit} is ${ACTUAL_COMMIT}, expected ${EXPECTED_COMMIT}" >&2
  exit 1
fi

if [[ -f "${OUT_PREFIX}/lib/libghostty-vt.a" && "${FORCE_REBUILD:-0}" != "1" ]]; then
  echo "libghostty-vt (${TAG}) already built at ${OUT_PREFIX}"
  exit 0
fi

TMP_WORK="$(mktemp -d "${TMPDIR:-/tmp}/dorat-ghostty-vt.XXXXXX")"
EMPTY_CACHE="$(mktemp -d "${TMPDIR:-/tmp}/dorat-zig-empty.XXXXXX")"
trap 'rm -rf "${TMP_WORK}" "${EMPTY_CACHE}"' EXIT

mkdir -p "${OUT_PREFIX}" "${DEPS_CACHE}"
git -C "${GHOSTTY_DIR}" archive "${TAG}" | tar -x -C "${TMP_WORK}"

if [[ ! -d "${DEPS_CACHE}/p" ]]; then
  echo "Fetching libghostty-vt offline Zig dependencies..."
  (
    cd "${TMP_WORK}"
    ZIG_GLOBAL_CACHE_DIR="${DEPS_CACHE}" ./nix/build-support/fetch-zig-cache.sh deps/libghostty-vt.txt
  )
fi

echo "Building libghostty-vt ${TAG} (${ACTUAL_COMMIT}) for ${ZIG_TARGET} -> ${OUT_PREFIX}"
(
  cd "${TMP_WORK}"
  ZIG_GLOBAL_CACHE_DIR="${EMPTY_CACHE}" \
    "${ZIG_BIN}" build \
      --system "${DEPS_CACHE}/p" \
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
)

echo "Built libghostty-vt successfully:"
ls -lh "${OUT_PREFIX}/lib/"
