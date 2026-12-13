#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$HOME/.cargo/bin:/opt/homebrew/opt/llvm/bin:/opt/homebrew/opt/lld/bin:/usr/local/opt/llvm/bin:/usr/local/opt/lld/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

usage() {
  cat <<'EOF'
Usage: ./scripts/package-all.sh [--windows-arch x64|arm64|all]

Builds and packages both macOS (.app + .zip) and Windows (.zip with bundled ConPTY)
releases on macOS host in a single run.

Options:
  --windows-arch <arch>   Windows target architecture(s): x64, arm64, or all (default: x64)
  -h, --help              Show this help message
EOF
}

WIN_ARCH="${DORAT_WINDOWS_ARCH:-x64}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --windows-arch)
      if [[ $# -lt 2 ]]; then
        echo "ERROR: --windows-arch requires an argument (x64, arm64, or all)" >&2
        exit 1
      fi
      WIN_ARCH="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: Unknown argument '$1'" >&2
      usage >&2
      exit 1
      ;;
  esac
done

echo "=== [1/2] Packaging macOS release ==="
"${ROOT_DIR}/scripts/package-macos.sh"

echo "=== [2/2] Packaging Windows release (${WIN_ARCH}) ==="
"${ROOT_DIR}/scripts/package-windows.sh" "${WIN_ARCH}"

echo "=== Release Artifacts Summary ==="
ls -lh "${ROOT_DIR}/dist/macos/" "${ROOT_DIR}/dist/windows/"
