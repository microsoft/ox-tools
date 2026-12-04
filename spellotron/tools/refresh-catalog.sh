#!/usr/bin/env bash
#
# Regenerates the dictionary catalog from a pinned commit of wooorm/dictionaries.
#
# The catalog is metadata, not content: spellotron records where each dictionary lives, what its
# bytes hash to, and under what license, and never a copy of the dictionary itself. This script
# recomputes every size and SHA-256 from an immutable upstream commit so that `spellotron dict
# install` can verify what it downloads. Edit the pinned commit or the language map below, run it,
# read the diff, and commit.
#
# A checksum that changes here is an upstream that changed under a fixed commit — which should never
# happen — or a new pin. Either way the diff deserves a look, since these checksums are what stand
# between a user and a tampered dictionary.
#
# The script auto-discovers every dictionary directory in the upstream commit via the GitHub API,
# maps each BCP-47 code to a Spellotron locale name via the override table, fetches the .aff/.dic
# pair and readme for size, SHA-256, and license metadata, and writes the resulting catalog. Any
# directory not in the override table is reported as an exclusion for manual triage.

set -euo pipefail

# The immutable commit every catalog URL is pinned to.
commit="8cfea406b505e4d7df52d5a19bce525df98c54ab"
short="${commit:0:7}"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target="${root}/crates/cargo-spellotron-lib/dictionaries/catalog.toml"
exclusions="${root}/crates/cargo-spellotron-lib/dictionaries/exclusions.toml"
raw="https://raw.githubusercontent.com/wooorm/dictionaries/${commit}/dictionaries"
tree="https://github.com/wooorm/dictionaries/tree/${commit}/dictionaries"
blob="https://github.com/wooorm/dictionaries/blob/${commit}/dictionaries"
api="https://api.github.com/repos/wooorm/dictionaries/contents/dictionaries?ref=${commit}"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

# BCP-47 upstream directory → spellotron locale name | human description
#
# Every directory in the upstream commit must appear here for the dictionary to be cataloged.
# Unmapped directories are reported as exclusions. The mapping is maintained here rather than
# derived mechanically so that locale names are stable across upstream reorganizations.
declare -A locale_map
declare -A desc_map

locale_map=(
  [bg]="bg_BG"              [br]="br_FR"             [ca]="ca_ES"
  [ca-valencia]="ca_ES_valencia" [cs]="cs_CZ"        [cy]="cy_GB"
  [da]="da_DK"              [de]="de_DE"             [de-AT]="de_AT"
  [de-CH]="de_CH"           [el]="el_GR"             [el-polyton]="el_GR_polyton"
  [en]="en_US"              [en-AU]="en_AU"          [en-CA]="en_CA"
  [en-GB]="en_GB"           [en-ZA]="en_ZA"          [eo]="eo"
  [es]="es_ES"              [es-AR]="es_AR"          [es-BO]="es_BO"
  [es-CL]="es_CL"           [es-CO]="es_CO"          [es-CR]="es_CR"
  [es-CU]="es_CU"           [es-DO]="es_DO"          [es-EC]="es_EC"
  [es-GT]="es_GT"           [es-HN]="es_HN"          [es-MX]="es_MX"
  [es-NI]="es_NI"           [es-PA]="es_PA"          [es-PE]="es_PE"
  [es-PH]="es_PH"           [es-PR]="es_PR"          [es-PY]="es_PY"
  [es-SV]="es_SV"           [es-US]="es_US"          [es-UY]="es_UY"
  [es-VE]="es_VE"           [et]="et_EE"             [eu]="eu_ES"
  [fa]="fa_IR"              [fo]="fo_FO"             [fr]="fr_FR"
  [fur]="fur_IT"            [fy]="fy_NL"             [ga]="ga_IE"
  [gd]="gd_GB"              [gl]="gl_ES"             [he]="he_IL"
  [hr]="hr_HR"              [hu]="hu_HU"             [hy]="hy_AM"
  [hyw]="hyw_AM"            [ia]="ia"                [ie]="ie"
  [is]="is_IS"              [it]="it_IT"             [ka]="ka_GE"
  [ko]="ko_KR"              [la]="la"                [lb]="lb_LU"
  [lt]="lt_LT"              [ltg]="ltg_LV"           [lv]="lv_LV"
  [mk]="mk_MK"              [mn]="mn_MN"             [nb]="nb_NO"
  [nds]="nds_DE"             [ne]="ne_NP"             [nl]="nl_NL"
  [nn]="nn_NO"              [oc]="oc_FR"             [pl]="pl_PL"
  [pt]="pt_BR"              [pt-PT]="pt_PT"          [ro]="ro_RO"
  [ru]="ru_RU"              [rw]="rw_RW"             [sk]="sk_SK"
  [sl]="sl_SI"              [sr]="sr_RS"             [sr-Latn]="sr_RS_Latn"
  [sv]="sv_SE"              [sv-FI]="sv_FI"          [tk]="tk_TM"
  [tlh]="tlh"               [tlh-Latn]="tlh_Latn"   [tr]="tr_TR"
  [uk]="uk_UA"              [vi]="vi_VN"
)

desc_map=(
  [bg]="Bulgarian"                [br]="Breton"                   [ca]="Catalan"
  [ca-valencia]="Catalan (Valencian)" [cs]="Czech"                [cy]="Welsh"
  [da]="Danish"                   [de]="German (Germany)"         [de-AT]="German (Austria)"
  [de-CH]="German (Switzerland)"  [el]="Greek"                    [el-polyton]="Greek (Polytonic)"
  [en]="English (United States)"  [en-AU]="English (Australia)"   [en-CA]="English (Canada)"
  [en-GB]="English (United Kingdom)" [en-ZA]="English (South Africa)" [eo]="Esperanto"
  [es]="Spanish (Spain)"          [es-AR]="Spanish (Argentina)"   [es-BO]="Spanish (Bolivia)"
  [es-CL]="Spanish (Chile)"       [es-CO]="Spanish (Colombia)"    [es-CR]="Spanish (Costa Rica)"
  [es-CU]="Spanish (Cuba)"        [es-DO]="Spanish (Dominican Republic)"
  [es-EC]="Spanish (Ecuador)"     [es-GT]="Spanish (Guatemala)"   [es-HN]="Spanish (Honduras)"
  [es-MX]="Spanish (Mexico)"      [es-NI]="Spanish (Nicaragua)"   [es-PA]="Spanish (Panama)"
  [es-PE]="Spanish (Peru)"        [es-PH]="Spanish (Philippines)" [es-PR]="Spanish (Puerto Rico)"
  [es-PY]="Spanish (Paraguay)"    [es-SV]="Spanish (El Salvador)" [es-US]="Spanish (United States)"
  [es-UY]="Spanish (Uruguay)"     [es-VE]="Spanish (Venezuela)"   [et]="Estonian"
  [eu]="Basque"                   [fa]="Persian"                  [fo]="Faroese"
  [fr]="French (France)"          [fur]="Friulian"                [fy]="Western Frisian"
  [ga]="Irish"                    [gd]="Scottish Gaelic"          [gl]="Galician"
  [he]="Hebrew"                   [hr]="Croatian"                 [hu]="Hungarian"
  [hy]="Armenian (Eastern)"       [hyw]="Armenian (Western)"      [ia]="Interlingua"
  [ie]="Interlingue"              [is]="Icelandic"                [it]="Italian"
  [ka]="Georgian"                 [ko]="Korean"                   [la]="Latin"
  [lb]="Luxembourgish"            [lt]="Lithuanian"               [ltg]="Latgalian"
  [lv]="Latvian"                  [mk]="Macedonian"               [mn]="Mongolian"
  [nb]="Norwegian Bokmal"         [nds]="Low German"              [ne]="Nepali"
  [nl]="Dutch"                    [nn]="Norwegian Nynorsk"        [oc]="Occitan"
  [pl]="Polish"                   [pt]="Portuguese (Brazil)"      [pt-PT]="Portuguese (Portugal)"
  [ro]="Romanian"                 [ru]="Russian"                  [rw]="Kinyarwanda"
  [sk]="Slovak"                   [sl]="Slovenian"                [sr]="Serbian (Cyrillic)"
  [sr-Latn]="Serbian (Latin)"     [sv]="Swedish"                  [sv-FI]="Swedish (Finland)"
  [tk]="Turkmen"                  [tlh]="Klingon (pIqaD)"         [tlh-Latn]="Klingon (Latin)"
  [tr]="Turkish"                  [uk]="Ukrainian"                [vi]="Vietnamese"
)

# ---------------------------------------------------------------------------
# Phase 1: discover every dictionary directory from the pinned upstream commit
# ---------------------------------------------------------------------------

printf 'discovering dictionaries from wooorm/dictionaries@%s ...\n' "${short}" >&2

curl_headers=()
if [[ -n "${GITHUB_TOKEN:-}" ]]; then
  curl_headers=(--header "Authorization: Bearer ${GITHUB_TOKEN}")
fi

upstream_dirs="$(curl --fail --silent --show-error --location --max-time 30 \
  --proto '=https' --proto-redir '=https' "${curl_headers[@]}" "${api}" \
  | python3 -c "import json,sys; data=json.load(sys.stdin); [print(d['name']) for d in data if d['type']=='dir']" \
  | sort)"

total="$(echo "${upstream_dirs}" | wc -l)"
printf '  found %s directories\n' "${total}" >&2

# ---------------------------------------------------------------------------
# Phase 2: extract license from a dictionary's readme.md
# ---------------------------------------------------------------------------

# The readme license section has two shapes:
#   1. [SPDX-EXPR](url)      — a Markdown link whose text is the license
#   2. SPDX-EXPR.            — a plain-text SPDX identifier ending with a period
extract_license() {
  local readme="$1"
  # Try linked format first: [LICENSE](url)
  local linked
  linked="$(echo "${readme}" | awk '/^## License/{f=1} f && /\]\(https/{print; exit}' | sed -E 's/^\[(.*)\]\(.*/\1/')"
  if [[ -n "${linked}" ]]; then
    echo "${linked}"
    return
  fi
  # Try plain-text format: SPDX-EXPR.
  local plain
  plain="$(echo "${readme}" \
    | awk '/^## License/{f=1; next} f && /^[A-Z(]/{print; exit}' \
    | sed -E 's/\.$//')"
  if [[ -n "${plain}" ]]; then
    echo "${plain}"
    return
  fi
  echo "UNKNOWN"
}

# ---------------------------------------------------------------------------
# Phase 3: fetch metadata for each mapped dictionary, record exclusions
# ---------------------------------------------------------------------------

admitted=0
excluded=0
entries=()
exclusion_lines=()

while IFS= read -r code; do
  [[ -z "${code}" ]] && continue

  language="${locale_map[${code}]:-}"
  description="${desc_map[${code}]:-}"

  if [[ -z "${language}" ]]; then
    exclusion_lines+=("$(printf '[[exclusion]]\ncode = "%s"\nreason = "no locale mapping in refresh-catalog.sh"\n' "${code}")")
    printf '  SKIP  %-15s (no locale mapping)\n' "${code}" >&2
    excluded=$((excluded + 1))
    continue
  fi

  printf '  fetch %-15s → %s\n' "${code}" "${language}" >&2

  curl --fail --silent --show-error --location --max-time 120 \
    --proto '=https' --proto-redir '=https' \
    "${raw}/${code}/index.aff" --output "${work}/aff"
  curl --fail --silent --show-error --location --max-time 120 \
    --proto '=https' --proto-redir '=https' \
    "${raw}/${code}/index.dic" --output "${work}/dic"

  affsha="$(sha256sum "${work}/aff" | cut -d' ' -f1)"
  dicsha="$(sha256sum "${work}/dic" | cut -d' ' -f1)"
  affsz="$(wc -c <"${work}/aff")"
  dicsz="$(wc -c <"${work}/dic")"

  readme="$(curl --fail --silent --show-error --location --max-time 60 \
    --proto '=https' --proto-redir '=https' \
    "${raw}/${code}/readme.md")"
  license="$(extract_license "${readme}")"

  if [[ "${license}" == "UNKNOWN" ]]; then
    exclusion_lines+=("$(printf '[[exclusion]]\ncode = "%s"\nlanguage = "%s"\nreason = "license could not be extracted from readme.md"\n' "${code}" "${language}")")
    printf '  SKIP  %-15s (license unknown)\n' "${code}" >&2
    excluded=$((excluded + 1))
    continue
  fi

  # Store as a sortable entry: language|code|toml-block
  entries+=("${language}|${code}|$(printf '[[dictionary]]\nlanguage = "%s"\ndescription = "%s"\nrevision = "wooorm/dictionaries@%s"\nsource = "%s/%s"\nlicense = "%s"\nlicense-url = "%s/%s/license"\naff-url = "%s/%s/index.aff"\naff-sha256 = "%s"\naff-bytes = %s\ndic-url = "%s/%s/index.dic"\ndic-sha256 = "%s"\ndic-bytes = %s' \
    "${language}" "${description}" "${short}" \
    "${tree}" "${code}" "${license}" "${blob}" "${code}" \
    "${raw}" "${code}" "${affsha}" "${affsz}" \
    "${raw}" "${code}" "${dicsha}" "${dicsz}")")

  admitted=$((admitted + 1))
done <<<"${upstream_dirs}"

# ---------------------------------------------------------------------------
# Phase 4: sort by locale name and emit the catalog
# ---------------------------------------------------------------------------

{
  cat <<HEADER
# The catalog of Hunspell dictionaries spellotron can install.
#
# Spellotron maintains this metadata only: it does not mirror, republish, or become the maintainer
# of any dictionary listed here. \`spellotron dict install\` downloads directly from the pinned
# upstream URL, verifies the recorded size and SHA-256, and records what it fetched in a lock file.
# A downloaded dictionary remains under its own license, linked below; spellotron makes no claim to
# redistribute it.
#
# Every entry pins an immutable revision — a Git commit, so the bytes at a URL cannot change under
# it. When an upstream moves or a checksum stops matching, \`install\` fails rather than substituting
# a different dictionary; the fix is to refresh this catalog, not to fall back silently.
#
# The long tail is discovered and normalized through wooorm/dictionaries, an aggregator of upstream
# Hunspell dictionaries that keeps each one's own license beside it. Refresh with
# \`spellotron/tools/refresh-catalog.sh\`, which recomputes every size and checksum from a pinned
# commit.
HEADER

  while IFS= read -r -d '' entry; do
    toml="${entry#*|*|}"
    printf '\n%s\n' "${toml}"
  done < <(printf '%s\0' "${entries[@]}" | sort --zero-terminated -t'|' -k1,1)

} >"${work}/catalog.toml"

mv "${work}/catalog.toml" "${target}"

# ---------------------------------------------------------------------------
# Phase 5: record exclusions
# ---------------------------------------------------------------------------

if (( ${#exclusion_lines[@]} > 0 )); then
  {
    printf '# Dictionaries present in the upstream commit but excluded from the catalog.\n'
    printf '#\n'
    printf '# Each entry records the BCP-47 code and the reason it was not admitted. This file is\n'
    printf '# regenerated by refresh-catalog.sh and exists so exclusions are explicit and auditable.\n'
    for ex in "${exclusion_lines[@]}"; do
      printf '\n%s\n' "${ex}"
    done
  } >"${work}/exclusions.toml"
  mv "${work}/exclusions.toml" "${exclusions}"
  printf 'wrote %s exclusions to %s\n' "${#exclusion_lines[@]}" "${exclusions}" >&2
elif [[ -f "${exclusions}" ]]; then
  rm -f "${exclusions}"
  printf 'removed %s (no exclusions)\n' "${exclusions}" >&2
fi

printf 'refreshed %s (%s admitted, %s excluded out of %s upstream)\n' \
  "${target}" "${admitted}" "${excluded}" "${total}" >&2
