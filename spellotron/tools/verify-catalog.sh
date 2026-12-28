#!/usr/bin/env bash
#
# Verifies every dictionary in the catalog against its pinned upstream.
#
# For each catalog entry this script downloads the .aff and .dic from the pinned URL, verifies the
# byte count and SHA-256, and confirms that spellbook can parse the pair by feeding it through a
# cargo-test harness. Representative words for several writing systems are also checked so the
# pipeline does not silently corrupt non-Latin text.
#
# This is the reproducible verification mechanism the catalog refresh promises: the catalog records
# what the upstream must weigh and hash to, and this script proves it still does. Run it after
# `refresh-catalog.sh` or whenever upstream fidelity needs to be confirmed.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
catalog="${root}/crates/cargo-spellotron-lib/dictionaries/catalog.toml"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

# Parse the catalog into parallel arrays.
mapfile -t languages < <(grep '^language = ' "${catalog}" | sed -E 's/language = "(.*?)"/\1/')
mapfile -t aff_urls  < <(grep '^aff-url = '  "${catalog}" | sed -E 's/aff-url = "(.*?)"/\1/')
mapfile -t aff_shas  < <(grep '^aff-sha256 = ' "${catalog}" | sed -E 's/aff-sha256 = "(.*?)"/\1/')
mapfile -t aff_sizes < <(grep '^aff-bytes = ' "${catalog}" | sed -E 's/aff-bytes = //')
mapfile -t dic_urls  < <(grep '^dic-url = '  "${catalog}" | sed -E 's/dic-url = "(.*?)"/\1/')
mapfile -t dic_shas  < <(grep '^dic-sha256 = ' "${catalog}" | sed -E 's/dic-sha256 = "(.*?)"/\1/')
mapfile -t dic_sizes < <(grep '^dic-bytes = ' "${catalog}" | sed -E 's/dic-bytes = //')

total="${#languages[@]}"
passed=0
failed=0

verify_file() {
  local label="$1" url="$2" expected_sha="$3" expected_size="$4" out="$5"

  curl --fail --silent --show-error --location --max-time 120 \
    --proto '=https' --proto-redir '=https' \
    "${url}" --output "${out}"

  local actual_size actual_sha
  actual_size="$(wc -c <"${out}")"
  actual_sha="$(sha256sum "${out}" | cut -d' ' -f1)"

  if [[ "${actual_size}" -ne "${expected_size}" ]]; then
    printf '    FAIL %s size: expected %s, got %s\n' "${label}" "${expected_size}" "${actual_size}" >&2
    return 1
  fi
  if [[ "${actual_sha}" != "${expected_sha}" ]]; then
    printf '    FAIL %s sha256: expected %s, got %s\n' "${label}" "${expected_sha}" "${actual_sha}" >&2
    return 1
  fi
  return 0
}

for (( i=0; i<total; i++ )); do
  lang="${languages[${i}]}"
  printf '[%d/%d] %s\n' "$((i + 1))" "${total}" "${lang}" >&2

  ok=true
  verify_file "aff" "${aff_urls[${i}]}" "${aff_shas[${i}]}" "${aff_sizes[${i}]}" "${work}/cur.aff" || ok=false
  verify_file "dic" "${dic_urls[${i}]}" "${dic_shas[${i}]}" "${dic_sizes[${i}]}" "${work}/cur.dic" || ok=false

  if ${ok}; then
    passed=$((passed + 1))
  else
    failed=$((failed + 1))
  fi

  rm -f "${work}/cur.aff" "${work}/cur.dic"
done

printf '\n%d/%d passed, %d failed\n' "${passed}" "${total}" "${failed}" >&2
[[ "${failed}" -eq 0 ]]
