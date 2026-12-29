#!/bin/sh
# Install hermes-update-guard from GitHub releases (Linux / macOS, x86_64).
#
#   curl -fsSL https://raw.githubusercontent.com/MCPVOT/hermes-update-guard/master/scripts/install.sh | sh
#   sh install.sh 1.0.0           # pin a version
#   INSTALL_DIR=/usr/local/bin sh install.sh
#
# Downloads the release asset, verifies it against the release's SHA256SUMS and
# installs it as hermes-update-guard.
set -eu

REPO="MCPVOT/hermes-update-guard"
VER="${1:-latest}"
DEST="${INSTALL_DIR:-$HOME/.local/bin}"

os="$(uname -s)"
arch="$(uname -m)"
case "$os:$arch" in
  Linux:x86_64)   target="x86_64-unknown-linux-gnu" ;;
  Darwin:x86_64)  target="x86_64-apple-darwin" ;;
  Darwin:arm64)   echo "no arm64 macOS asset yet; build from source with cargo install --path ." >&2; exit 1 ;;
  *)              echo "unsupported platform: $os $arch (build from source: cargo install --path .)" >&2; exit 1 ;;
esac

if [ "$VER" = "latest" ]; then
  VER="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\{0,1\}\([^"]*\)".*/\1/p' | head -1)"
  [ -n "$VER" ] || { echo "could not resolve latest release; pass a version: install.sh 1.0.0" >&2; exit 1; }
fi
VER="${VER#v}"

asset="hermes-update-guard-${VER}-${target}"
base="https://github.com/${REPO}/releases/download/v${VER}"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "fetching ${asset} ..."
curl -fsSL -o "${tmp}/${asset}" "${base}/${asset}"
curl -fsSL -o "${tmp}/SHA256SUMS" "${base}/SHA256SUMS" 2>/dev/null || true

if [ -s "${tmp}/SHA256SUMS" ]; then
  line="$(grep " ${asset}\$" "${tmp}/SHA256SUMS" || true)"
  if [ -z "$line" ]; then
    echo "warning: ${asset} not listed in SHA256SUMS; skipping checksum" >&2
  else
    echo "$line" > "${tmp}/check"
    if command -v sha256sum >/dev/null 2>&1; then
      (cd "${tmp}" && sha256sum -c --quiet check) || { echo "checksum mismatch" >&2; exit 1; }
    elif command -v shasum >/dev/null 2>&1; then
      (cd "${tmp}" && shasum -a 256 -c --quiet check) || { echo "checksum mismatch" >&2; exit 1; }
    fi
    echo "sha256 ok"
  fi
else
  echo "warning: no SHA256SUMS asset in v${VER}; skipping checksum" >&2
fi

mkdir -p "$DEST"
install -m 0755 "${tmp}/${asset}" "${DEST}/hermes-update-guard"
echo "installed ${DEST}/hermes-update-guard"
"${DEST}/hermes-update-guard" --version
