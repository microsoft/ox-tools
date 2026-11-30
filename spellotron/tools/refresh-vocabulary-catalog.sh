#!/usr/bin/env bash
#
# Regenerates the downloadable plain-word-list catalog from a pinned cspell-dicts commit.

set -euo pipefail

commit="d8d2fdb3bc87667f9bab084e1ee2ee053e013286"

# ID, description, package directory, and word-list path relative to that package.
map=(
  "companies|Company and organization names|companies|dict/companies.txt"
  "computing-acronyms|Computing abbreviations and acronyms|software-terms|dict/computing-acronyms.txt"
  "rust-crates|Common Rust crate names|rust|src/crates.txt"
  "software-tools|Software tools, services, and package managers|software-terms|dict/software-tools.txt"
)

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target="${root}/crates/cargo-spellotron-lib/vocabularies/catalog.toml"
base="https://raw.githubusercontent.com/streetsidesoftware/cspell-dicts/${commit}/dictionaries"
tree="https://github.com/streetsidesoftware/cspell-dicts/tree/${commit}/dictionaries"
blob="https://github.com/streetsidesoftware/cspell-dicts/blob/${commit}/dictionaries"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

{
  cat <<'HEADER'
# Downloadable plain word lists. These are metadata only: spellotron fetches the listed bytes
# directly from an immutable upstream revision and verifies both size and SHA-256 before use.
HEADER

  for entry in "${map[@]}"; do
    IFS='|' read -r id description package path <<<"${entry}"
    url="${base}/${package}/${path}"
    file="${work}/${id}.words"

    curl --max-time 120 --fail --silent --show-error --location --proto '=https' \
      --proto-redir '=https' "${url}" --output "${file}"
    iconv -f UTF-8 -t UTF-8 "${file}" >/dev/null
    if awk '
      /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
      /[[:space:]]/ { print "unsupported whitespace in vocabulary entry on line " NR > "/dev/stderr"; exit 1 }
      /^[!~+*=:]/ || /\*$/ || (/\+$/ && !/\+\+$/) {
        print "unsupported CSpell operator in vocabulary entry on line " NR > "/dev/stderr"
        exit 1
      }
      { entries++ }
      END { if (!entries) { print "vocabulary has no entries" > "/dev/stderr"; exit 1 } }
    ' "${file}"; then
      :
    else
      printf 'cannot catalog %s: it is not a plain Spellotron word list\n' "${id}" >&2
      exit 1
    fi

    sha="$(sha256sum "${file}" | cut -d' ' -f1)"
    size="$(wc -c <"${file}" | tr -d ' ')"

    printf '\n[[vocabulary]]\n'
    printf 'id = "%s"\n' "${id}"
    printf 'description = "%s"\n' "${description}"
    printf 'revision = "streetsidesoftware/cspell-dicts@%s"\n' "${commit}"
    printf 'source = "%s/%s"\n' "${tree}" "${package}"
    printf 'license = "MIT"\n'
    printf 'license-url = "%s/%s/LICENSE"\n' "${blob}" "${package}"
    printf 'url = "%s"\n' "${url}"
    printf 'sha256 = "%s"\n' "${sha}"
    printf 'bytes = %s\n' "${size}"
  done
} >"${work}/catalog.toml"

mv "${work}/catalog.toml" "${target}"
printf 'refreshed %s (%s vocabularies)\n' "${target}" "${#map[@]}"
