#!/usr/bin/env sh
set -eu

archive=$1
version=$2
bundle=$3

case "$version" in
  *[!0-9A-Za-z.+-]*|'')
    echo "invalid release version" >&2
    exit 1
    ;;
esac

gh attestation verify "$archive" \
  --bundle "$bundle" \
  --repo microsoft/ox-tools \
  --signer-workflow microsoft/ox-tools/.github/workflows/spellotron-release.yml \
  --source-ref "refs/tags/cargo-spellotron-v${version}" \
  --deny-self-hosted-runners
