#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d "${TMPDIR:-/tmp}/spellotron-release-security.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/recording"
printf '%s\n' attacker-controlled >"$work/spellotron.tar.gz"
(
  cd "$work"
  sha256sum spellotron.tar.gz >spellotron.tar.gz.sha256
  sha256sum --check spellotron.tar.gz.sha256
)

# A failing verifier must fail the release check even when the checksum matches.
cat >"$work/bin/gh" <<'SH'
#!/usr/bin/env sh
exit 1
SH
chmod +x "$work/bin/gh"

if PATH="$work/bin:$PATH" bash spellotron/ci/verify-release.sh \
  "$work/spellotron.tar.gz" 1.2.3 "$work/attestation.json"; then
  echo "an attacker-controlled archive with a matching checksum passed provenance verification" >&2
  exit 1
fi

# A succeeding verifier records its arguments, one per line, so each binding can be asserted.
cat >"$work/recording/gh" <<'SH'
#!/usr/bin/env sh
printf '%s\n' "$@" >"$GH_ARGS_FILE"
SH
chmod +x "$work/recording/gh"
export GH_ARGS_FILE="$work/gh-args"

PATH="$work/recording:$PATH" bash spellotron/ci/verify-release.sh \
  "$work/spellotron.tar.gz" 1.2.3 "$work/attestation.json"

expected=$(cat <<EOF
attestation
verify
$work/spellotron.tar.gz
--bundle
$work/attestation.json
--repo
microsoft/ox-tools
--signer-workflow
microsoft/ox-tools/.github/workflows/spellotron-release.yml
--source-ref
refs/tags/cargo-spellotron-v1.2.3
--deny-self-hosted-runners
EOF
)
if [[ "$(cat "$GH_ARGS_FILE")" != "$expected" ]]; then
  echo "verify-release.sh passed unexpected arguments to gh attestation verify:" >&2
  cat "$GH_ARGS_FILE" >&2
  exit 1
fi

# A version that could change the verified source ref is refused before gh runs.
for version in '1.2.3/../main' '1.2.3 --repo=evil/repo' ''; do
  rm -f "$GH_ARGS_FILE"
  if PATH="$work/recording:$PATH" bash spellotron/ci/verify-release.sh \
    "$work/spellotron.tar.gz" "$version" "$work/attestation.json" 2>/dev/null; then
    echo "verify-release.sh accepted the hostile version '$version'" >&2
    exit 1
  fi
  if [[ -e "$GH_ARGS_FILE" ]]; then
    echo "verify-release.sh invoked gh for the hostile version '$version'" >&2
    exit 1
  fi
done

echo "release verification binds repository, signer workflow, source ref, and runner policy"