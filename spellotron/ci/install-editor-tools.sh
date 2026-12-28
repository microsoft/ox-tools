#!/usr/bin/env bash
# Downloads pinned Neovim and Helix release builds for the editor client tests, into the directory
# given as the first argument (default: ./.editor-tools). Prints the environment the test runners
# want; when GITHUB_ENV is set it also appends them, so a CI job can use the editors in later steps.
#
# The apt versions of these editors are too old on some runners — the Neovim tests use client APIs
# that only exist in recent releases — so a pinned download is what keeps the tests reproducible.
set -euo pipefail

# Each archive is verified against a recorded SHA-256 before it is unpacked. Overriding a version
# requires overriding its checksum too.
NVIM_VERSION="${NVIM_VERSION:-v0.11.2}"
HELIX_VERSION="${HELIX_VERSION:-25.07.1}"
if [ "$NVIM_VERSION" = "v0.11.2" ]; then
  NVIM_SHA256="${NVIM_SHA256:-a9b24157672eb218ff3e33ef3f8c08db26f8931c5c04bdb0e471371dd1dfe63e}"
fi
if [ "$HELIX_VERSION" = "25.07.1" ]; then
  HELIX_SHA256="${HELIX_SHA256:-3f08e63ecd388fff657ad39722f88bb03dcf326f1f2da2700d99e1dc40ab2e8b}"
fi
: "${NVIM_SHA256:?set NVIM_SHA256 to the SHA-256 of the Neovim $NVIM_VERSION archive}"
: "${HELIX_SHA256:?set HELIX_SHA256 to the SHA-256 of the Helix $HELIX_VERSION archive}"

fetch_verified() {
  local url="$1" out="$2" sha256="$3"
  curl --max-time 300 --proto '=https' --proto-redir '=https' -fsSL -o "$out" "$url"
  if ! printf '%s  %s\n' "$sha256" "$out" | sha256sum --check --strict --quiet; then
    rm -f "$out"
    echo "error: checksum mismatch for $url" >&2
    return 1
  fi
}

dest="${1:-$PWD/.editor-tools}"
mkdir -p "$dest"
cd "$dest"

if [ ! -x "nvim-linux-x86_64/bin/nvim" ]; then
  echo "Downloading Neovim $NVIM_VERSION..."
  fetch_verified \
    "https://github.com/neovim/neovim/releases/download/${NVIM_VERSION}/nvim-linux-x86_64.tar.gz" \
    nvim.tar.gz "$NVIM_SHA256"
  tar xzf nvim.tar.gz
  rm -f nvim.tar.gz
fi

if [ ! -x "helix-${HELIX_VERSION}-x86_64-linux/hx" ]; then
  echo "Downloading Helix $HELIX_VERSION..."
  fetch_verified \
    "https://github.com/helix-editor/helix/releases/download/${HELIX_VERSION}/helix-${HELIX_VERSION}-x86_64-linux.tar.xz" \
    helix.tar.xz "$HELIX_SHA256"
  tar xf helix.tar.xz
  rm -f helix.tar.xz
fi

nvim_bin="$dest/nvim-linux-x86_64/bin/nvim"
hx_bin="$dest/helix-${HELIX_VERSION}-x86_64-linux/hx"
helix_runtime="$dest/helix-${HELIX_VERSION}-x86_64-linux/runtime"

"$nvim_bin" --version | head -1
"$hx_bin" --version

if [ -n "${GITHUB_ENV:-}" ]; then
  {
    echo "NVIM=$nvim_bin"
    echo "HX=$hx_bin"
    echo "HELIX_RUNTIME=$helix_runtime"
  } >> "$GITHUB_ENV"
fi

echo "NVIM=$nvim_bin"
echo "HX=$hx_bin"
echo "HELIX_RUNTIME=$helix_runtime"
