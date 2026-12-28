// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The catalog of Hunspell dictionaries `spellotron dict install` can acquire.
//!
//! Spellotron keeps only this metadata — where each dictionary lives upstream, what its bytes
//! should hash to, and under what license — never a copy of the dictionary itself. The catalog is
//! the answer to a question every multilingual project otherwise has to research from scratch:
//! which dictionary to install, from where, at what revision, and whether it may be used. Each
//! entry pins an immutable revision so the bytes behind a URL cannot change under it, and records
//! the exact size and SHA-256 that `install` verifies before writing anything to disk.

use serde::Deserialize;

use crate::Error;

/// The bundled catalog text, refreshed by `spellotron/tools/refresh-catalog.sh`.
const CATALOG: &str = include_str!("../dictionaries/catalog.toml");

/// One downloadable file, with what it must weigh and hash to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Artifact {
    /// The immutable URL the bytes are fetched from.
    pub(crate) url: String,

    /// The SHA-256 the fetched bytes must have.
    pub(crate) sha256: [u8; 32],

    /// The exact number of bytes expected, checked before the hash so a truncated or oversized
    /// download is refused before it is read in full.
    pub(crate) bytes: u64,
}

/// One catalog entry: a language, where to get it, and what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatalogEntry {
    /// The Hunspell language name, as its installed files are named.
    pub(crate) language: String,

    /// A human-readable name for the language.
    pub(crate) description: String,

    /// The upstream revision this entry is pinned to.
    pub(crate) revision: String,

    /// Where a human can inspect the dictionary's source.
    pub(crate) source: String,

    /// The SPDX-style license expression the dictionary is under.
    pub(crate) license: String,

    /// Where the license text can be read.
    pub(crate) license_url: String,

    /// The affix file.
    pub(crate) aff: Artifact,

    /// The dictionary file.
    pub(crate) dic: Artifact,
}

/// The dictionaries spellotron knows how to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Catalog {
    entries: Vec<CatalogEntry>,
}

impl Catalog {
    /// The catalog compiled into the binary.
    ///
    /// # Errors
    ///
    /// Fails if the bundled catalog is malformed, which a test rules out, so a failure here is a
    /// mistake in the catalog rather than in a user's configuration.
    pub(crate) fn bundled() -> Result<Self, Error> {
        Self::parse(CATALOG)
    }

    fn parse(text: &str) -> Result<Self, Error> {
        let raw: RawCatalog = toml::from_str(text).map_err(|error| Error::Setting {
            key: String::from("dictionary catalog"),
            detail: error.to_string(),
        })?;

        let entries = raw
            .dictionary
            .into_iter()
            .map(RawEntry::into_entry)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self { entries })
    }

    /// Every entry, in catalog order.
    pub(crate) fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }

    /// The entry for `language`, if the catalog has one.
    pub(crate) fn find(&self, language: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|entry| entry.language == language)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    dictionary: Vec<RawEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawEntry {
    language: String,
    description: String,
    revision: String,
    source: String,
    license: String,
    license_url: String,
    aff_url: String,
    aff_sha256: String,
    aff_bytes: u64,
    dic_url: String,
    dic_sha256: String,
    dic_bytes: u64,
}

impl RawEntry {
    fn into_entry(self) -> Result<CatalogEntry, Error> {
        let blame = |detail: String| Error::Setting {
            key: String::from("dictionary catalog"),
            detail: format!("`{}`: {detail}", self.language),
        };

        Ok(CatalogEntry {
            aff: Artifact {
                sha256: parse_sha256(&self.aff_sha256).map_err(|detail| blame(format!("affix {detail}")))?,
                url: self.aff_url,
                bytes: self.aff_bytes,
            },
            dic: Artifact {
                sha256: parse_sha256(&self.dic_sha256).map_err(|detail| blame(format!("dictionary {detail}")))?,
                url: self.dic_url,
                bytes: self.dic_bytes,
            },
            language: self.language,
            description: self.description,
            revision: self.revision,
            source: self.source,
            license: self.license,
            license_url: self.license_url,
        })
    }
}

/// Parses a 64-character hex SHA-256 into its bytes.
pub(crate) fn parse_sha256(text: &str) -> Result<[u8; 32], String> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return Err(format!("checksum must be 64 hex characters, not {}", bytes.len()));
    }

    let mut digest = [
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Every digest slot is overwritten by (high << 4) | low before successful return; changing the initial byte from zero to one cannot escape, including on early Err.")]
    0u8; 32];
    for (slot, &[high, low]) in digest.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let high = hex_value(high).ok_or_else(|| String::from("checksum has a non-hex character"))?;
        let low = hex_value(low).ok_or_else(|| String::from("checksum has a non-hex character"))?;
        *slot = (high << 4) | low;
    }

    Ok(digest)
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _other => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Catalog, parse_sha256};

    /// Every language the catalog promises, in sorted order.
    const CATALOGED_LANGUAGES: [&str; 92] = [
        "bg_BG",
        "br_FR",
        "ca_ES",
        "ca_ES_valencia",
        "cs_CZ",
        "cy_GB",
        "da_DK",
        "de_AT",
        "de_CH",
        "de_DE",
        "el_GR",
        "el_GR_polyton",
        "en_AU",
        "en_CA",
        "en_GB",
        "en_US",
        "en_ZA",
        "eo",
        "es_AR",
        "es_BO",
        "es_CL",
        "es_CO",
        "es_CR",
        "es_CU",
        "es_DO",
        "es_EC",
        "es_ES",
        "es_GT",
        "es_HN",
        "es_MX",
        "es_NI",
        "es_PA",
        "es_PE",
        "es_PH",
        "es_PR",
        "es_PY",
        "es_SV",
        "es_US",
        "es_UY",
        "es_VE",
        "et_EE",
        "eu_ES",
        "fa_IR",
        "fo_FO",
        "fr_FR",
        "fur_IT",
        "fy_NL",
        "ga_IE",
        "gd_GB",
        "gl_ES",
        "he_IL",
        "hr_HR",
        "hu_HU",
        "hy_AM",
        "hyw_AM",
        "ia",
        "ie",
        "is_IS",
        "it_IT",
        "ka_GE",
        "ko_KR",
        "la",
        "lb_LU",
        "lt_LT",
        "ltg_LV",
        "lv_LV",
        "mk_MK",
        "mn_MN",
        "nb_NO",
        "nds_DE",
        "ne_NP",
        "nl_NL",
        "nn_NO",
        "oc_FR",
        "pl_PL",
        "pt_BR",
        "pt_PT",
        "ro_RO",
        "ru_RU",
        "rw_RW",
        "sk_SK",
        "sl_SI",
        "sr_RS",
        "sr_RS_Latn",
        "sv_FI",
        "sv_SE",
        "tk_TM",
        "tlh",
        "tlh_Latn",
        "tr_TR",
        "uk_UA",
        "vi_VN",
    ];

    #[test]
    fn the_bundled_catalog_parses_and_covers_the_promised_languages() {
        let catalog = Catalog::bundled().expect("the bundled catalog must parse");

        assert_eq!(
            catalog.entries().len(),
            CATALOGED_LANGUAGES.len(),
            "the catalog must list exactly {} languages, found {}",
            CATALOGED_LANGUAGES.len(),
            catalog.entries().len(),
        );

        for language in CATALOGED_LANGUAGES {
            let entry = catalog.find(language).unwrap_or_else(|| panic!("the catalog must list {language}"));
            assert!(!entry.aff.url.is_empty(), "{language} has an affix URL");
            assert!(entry.aff.bytes > 0, "{language} has an affix size");
            assert!(entry.dic.bytes > 0, "{language} has a dictionary size");
            assert!(!entry.license.is_empty(), "{language} names a license");
            assert!(entry.source.contains("wooorm/dictionaries"), "{language} names an upstream");
            assert!(entry.aff.url.contains("8cfea40"), "{language} pins an immutable revision");
        }
    }

    #[test]
    fn every_catalog_entry_is_sorted_by_language() {
        let catalog = Catalog::bundled().expect("the bundled catalog must parse");
        let languages: Vec<&str> = catalog.entries().iter().map(|e| e.language.as_str()).collect();
        let mut sorted = languages.clone();
        sorted.sort_unstable();
        assert_eq!(languages, sorted, "catalog entries must be sorted by language name");
    }

    #[test]
    fn every_catalog_language_name_is_unique() {
        let catalog = Catalog::bundled().expect("parses");
        let mut seen = std::collections::HashSet::new();
        for entry in catalog.entries() {
            assert!(seen.insert(&entry.language), "duplicate language: {}", entry.language);
        }
    }

    #[test]
    fn every_catalog_url_uses_the_pinned_revision() {
        let catalog = Catalog::bundled().expect("parses");
        let pinned = "8cfea406b505e4d7df52d5a19bce525df98c54ab";
        for entry in catalog.entries() {
            assert!(
                entry.aff.url.contains(pinned),
                "{} affix URL does not pin the expected commit",
                entry.language,
            );
            assert!(
                entry.dic.url.contains(pinned),
                "{} dictionary URL does not pin the expected commit",
                entry.language,
            );
        }
    }

    #[test]
    fn a_checksum_parses_from_its_hex() {
        let digest = parse_sha256("8ae1f19d4840d957728ad90555d5a8dff6cc5c046279c95ff0c00fc0a0136c7b").expect("valid hex");
        assert_eq!(digest[0], 0x8a);
        assert_eq!(digest[31], 0x7b);

        let _too_short = parse_sha256("too short").expect_err("a short checksum is invalid");
        let _non_hex = parse_sha256(&"z".repeat(64)).expect_err("a non-hex checksum is invalid");
    }

    #[test]
    fn an_unlisted_language_is_absent() {
        let catalog = Catalog::bundled().expect("parses");
        assert_eq!(catalog.find("xx_XX"), None);
    }

    #[test]
    fn the_catalog_covers_representative_writing_systems() {
        let catalog = Catalog::bundled().expect("parses");

        for (language, writing_system) in [
            ("en_US", "Latin: English"),
            ("fr_FR", "Latin with diacritics: French"),
            ("vi_VN", "Latin with combining marks: Vietnamese"),
            ("ru_RU", "Cyrillic: Russian"),
            ("uk_UA", "Cyrillic: Ukrainian"),
            ("bg_BG", "Cyrillic: Bulgarian"),
            ("sr_RS", "Cyrillic: Serbian"),
            ("mk_MK", "Cyrillic: Macedonian"),
            ("el_GR", "Greek: Modern Greek"),
            ("el_GR_polyton", "Greek: Polytonic Greek"),
            ("he_IL", "RTL: Hebrew"),
            ("fa_IR", "RTL: Persian"),
            ("ko_KR", "Hangul: Korean"),
            ("hy_AM", "Armenian: Eastern"),
            ("hyw_AM", "Armenian: Western"),
            ("ka_GE", "Georgian"),
            ("ne_NP", "Devanagari: Nepali"),
            ("mn_MN", "Mongolian Cyrillic"),
        ] {
            assert_eq!(
                catalog.find(language).map(|entry| entry.language.as_str()),
                Some(language),
                "{writing_system}"
            );
        }
    }
}

#[cfg(test)]
mod service_regressions {
    use super::{Catalog, parse_sha256};
    use crate::Error;

    const GOOD_SHA: &str = "8ae1f19d4840d957728ad90555d5a8dff6cc5c046279c95ff0c00fc0a0136c7b";

    fn entry(aff_sha256: &str, dic_sha256: &str) -> String {
        format!(
            "[[dictionary]]\nlanguage = \"xx_XX\"\ndescription = \"X\"\nrevision = \"r\"\nsource = \"s\"\n\
             license = \"MIT\"\nlicense-url = \"l\"\naff-url = \"a\"\naff-sha256 = \"{aff_sha256}\"\naff-bytes = 1\n\
             dic-url = \"d\"\ndic-sha256 = \"{dic_sha256}\"\ndic-bytes = 2\n"
        )
    }

    fn setting(error: Error) -> (String, String) {
        match error {
            Error::Setting { key, detail } => (key, detail),
            other => panic!("expected a setting error, got {other:?}"),
        }
    }

    #[test]
    fn malformed_catalog_text_is_a_setting_error() {
        let (key, detail) = setting(Catalog::parse("dictionary = 1").unwrap_err());
        assert_eq!(key, "dictionary catalog");
        assert_ne!(detail, "");
    }

    #[test]
    fn malformed_entry_checksums_are_blamed_on_their_artifact() {
        let short = "0".repeat(62);
        let (key, detail) = setting(Catalog::parse(&entry(&short, GOOD_SHA)).unwrap_err());
        assert_eq!(key, "dictionary catalog");
        assert_eq!(detail, "`xx_XX`: affix checksum must be 64 hex characters, not 62");

        let (key, detail) = setting(Catalog::parse(&entry(GOOD_SHA, &short)).unwrap_err());
        assert_eq!(key, "dictionary catalog");
        assert_eq!(detail, "`xx_XX`: dictionary checksum must be 64 hex characters, not 62");
    }

    #[test]
    fn malformed_checksums_report_length_or_the_invalid_nibble() {
        assert_eq!(
            parse_sha256(&"0".repeat(62)).unwrap_err(),
            "checksum must be 64 hex characters, not 62"
        );
        for text in [format!("g{}", "0".repeat(63)), format!("0g{}", "0".repeat(62))] {
            assert_eq!(parse_sha256(&text).unwrap_err(), "checksum has a non-hex character");
        }
    }
}
