#!/usr/bin/env bash
#
# Refreshes the vendored corpus of known misspellings from upstream.
#
# The corpus is data rather than code, and it is the one part of this repository that is not
# written here: it is curated by the `typos` project, which takes corrections from Wikipedia's
# list of common misspellings and from its own users. Vendoring it rather than depending on
# `typos-dict` keeps the dependency tree and the compile time to what this project chose, at the
# cost of this script.
#
# The corpus is fetched from a recorded upstream commit and checked against a recorded SHA-256, so
# a run reproduces the vendored file unless both are changed on purpose. To move to a newer
# corpus, run `refresh-corrections.sh <commit> <sha256>` with the full commit SHA and the SHA-256
# of that commit's `words.csv`, then record both below in the same change.
#
# Run it, read the diff, and commit. A correction that arrives wrong is a correction `spellotron
# fix` will apply without asking, so the diff deserves a look rather than a glance.

set -euo pipefail

revision="${1:-b7ef7338edcfb7d0d27a363dfe0837e8b0ba4ee2}"
sha256="${2:-70d79fa82ac3ae174ca05b821cb01bea8d999b0a748c3ad6938787e432525f01}"
if [[ ! "${revision}" =~ ^[0-9a-f]{40}$ || ! "${sha256}" =~ ^[0-9a-f]{64}$ ]]; then
  echo "usage: $0 [<40-hex commit> <64-hex sha256>]" >&2
  exit 2
fi

upstream="https://raw.githubusercontent.com/crate-ci/typos/${revision}/crates/typos-dict/assets/words.csv"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target="${root}/crates/cargo-spellotron-lib/corrections/typos.csv"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

curl --max-time 120 --proto '=https' --proto-redir '=https' --fail --silent --show-error \
  --location "${upstream}" --output "${work}/words.csv"

if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "${work}/words.csv" | cut -d' ' -f1)"
else
  actual="$(shasum -a 256 "${work}/words.csv" | cut -d' ' -f1)"
fi
if [ "${actual}" != "${sha256}" ]; then
  printf 'error: %s has SHA-256 %s, expected %s\n' "${upstream}" "${actual}" "${sha256}" >&2
  exit 1
fi

# Everything up to the first line that is not a comment is this project's header, and everything
# after it is upstream's. Keeping the split here means the header is edited in the file itself
# rather than in this script.
awk '/^#/ { print; next } { exit }' "${target}" >"${work}/header"

cat "${work}/header" "${work}/words.csv" >"${work}/typos.csv"
mv "${work}/typos.csv" "${target}"

printf 'refreshed %s from %s (%s entries)\n' "${target}" "${revision}" "$(grep -cv '^#' "${target}")"
