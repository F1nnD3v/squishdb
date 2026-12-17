#!/bin/sh
# Install or upgrade the SquishDB CLI from GitHub Releases with SHA-256 verification.
# Usage:
#   curl -fsSL https://f1nnd3v.github.io/squishdb/install.sh | sh
#   SQUISHDB_VERSION=v0.5.0-alpha.2 curl -fsSL https://f1nnd3v.github.io/squishdb/install.sh | sh
set -eu

REPO="F1nnD3v/squishdb"
INSTALL_DIR="${SQUISHDB_INSTALL_DIR:-$HOME/.local/bin}"

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "Error: required command '$1' not found." >&2
    exit 1
  fi
}

need_cmd curl
need_cmd tar

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
      *)
        echo "Error: unsupported Linux architecture '$ARCH'. Build from source with Cargo." >&2
        exit 1
        ;;
    esac
    ;;
  Darwin)
    case "$ARCH" in
      arm64|aarch64) TARGET="aarch64-apple-darwin" ;;
      x86_64) TARGET="x86_64-apple-darwin" ;;
      *)
        echo "Error: unsupported macOS architecture '$ARCH'. Build from source with Cargo." >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "Error: unsupported OS '$OS'. On Windows use install.ps1." >&2
    exit 1
    ;;
esac

if [ -n "${SQUISHDB_VERSION:-}" ]; then
  VERSION="$SQUISHDB_VERSION"
else
  # Prefer the latest stable release; fall back to the newest published pre-release while in alpha.
  VERSION="$(curl -fsSL -H "Accept: application/vnd.github+json" "https://api.github.com/repos/$REPO/releases" \
    | sed -n 's/^[[:space:]]*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
    | head -n 1)"
fi

if [ -z "$VERSION" ]; then
  echo "Error: could not determine the latest SquishDB release tag." >&2
  exit 1
fi

ARCHIVE="squishdb-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

echo "Downloading SquishDB ${VERSION} (${TARGET})..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt"

EXPECTED="$(awk -v f="$ARCHIVE" '$2 == f { print $1; exit }' "${TMP_DIR}/SHA256SUMS.txt")"
if [ -z "$EXPECTED" ]; then
  echo "Error: checksum for ${ARCHIVE} not found in SHA256SUMS.txt." >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{ print $1 }')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{ print $1 }')"
else
  echo "Error: neither sha256sum nor shasum is installed to verify the download." >&2
  exit 1
fi

if [ "$EXPECTED" != "$ACTUAL" ]; then
  echo "Error: SHA-256 mismatch for ${ARCHIVE}." >&2
  echo "  expected: ${EXPECTED}" >&2
  echo "  actual:   ${ACTUAL}" >&2
  exit 1
fi

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "$TMP_DIR"
mkdir -p "$INSTALL_DIR"
STAGE_BIN="${TMP_DIR}/squishdb-${VERSION}-${TARGET}/squishdb"
mv -f "$STAGE_BIN" "${INSTALL_DIR}/squishdb"
chmod +x "${INSTALL_DIR}/squishdb"

echo "Installed SquishDB ${VERSION} to ${INSTALL_DIR}/squishdb"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "Add ${INSTALL_DIR} to your PATH:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
echo "Re-run this installer command anytime to upgrade to the latest release."
