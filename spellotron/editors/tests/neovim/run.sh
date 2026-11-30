#!/usr/bin/env bash
# Runs the headless Neovim client test against the real spellotron binary.
#
# It exercises the "Neovim" recipe in crates/cargo-spellotron/docs/EDITORS.md with the editor's
# built-in LSP client, in an isolated HOME/XDG so the person running it keeps their own Neovim
# configuration untouched. Point NVIM at a Neovim binary and SPELLOTRON_BIN at the checker; both
# default to the copies on PATH.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tests_dir="$(dirname "$here")"

nvim_bin="${NVIM:-nvim}"
spellotron_bin="${SPELLOTRON_BIN:-spellotron}"

if ! command -v "$nvim_bin" >/dev/null 2>&1 && [ ! -x "$nvim_bin" ]; then
  echo "neovim not found (set NVIM to a Neovim binary)" >&2
  exit 127
fi
if ! command -v "$spellotron_bin" >/dev/null 2>&1 && [ ! -x "$spellotron_bin" ]; then
  echo "spellotron not found (set SPELLOTRON_BIN to the binary)" >&2
  exit 127
fi

spellotron_abs="$(command -v "$spellotron_bin" || echo "$spellotron_bin")"

# A private copy of the fixture, so an applied quick fix never edits the checked-in file.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cp -r "$tests_dir/fixtures/project/." "$work/"

# An isolated profile: Neovim writes its state and reads none of the user's.
export HOME="$work/home"
export XDG_CONFIG_HOME="$work/home/.config"
export XDG_DATA_HOME="$work/home/.local/share"
export XDG_STATE_HOME="$work/home/.local/state"
export XDG_CACHE_HOME="$work/home/.cache"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME"

# Not exec: the EXIT trap must still remove the private copy; set -e keeps Neovim's status.
"$nvim_bin" --clean -l "$here/test.lua" "$work" "$spellotron_abs"
