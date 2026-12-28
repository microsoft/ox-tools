// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The catalog of plain word lists `spellotron vocab install` can acquire.
//!
//! The small topic vocabularies compiled into Spellotron cover language keywords and common
//! jargon without any setup. This catalog complements them with larger, independently licensed
//! lists whose size and rate of change make opt-in installation a better fit. Entries point
//! directly at plain text in immutable upstream revisions; no package manager, manifest
//! interpretation, JavaScript execution, or CSpell-specific word syntax is involved.

use serde::Deserialize;

use crate::Error;
use crate::catalog::{Artifact, parse_sha256};

const CATALOG: &str = include_str!("../vocabularies/catalog.toml");

/// One downloadable vocabulary and its provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatalogEntry {
    pub(crate) id: String,
    pub(crate) description: String,
    pub(crate) revision: String,
    pub(crate) source: String,
    pub(crate) license: String,
    pub(crate) license_url: String,
    pub(crate) artifact: Artifact,
}

/// The vocabularies Spellotron knows how to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Catalog {
    entries: Vec<CatalogEntry>,
}

impl Catalog {
    /// Parses the catalog compiled into the binary.
    ///
    /// # Errors
    ///
    /// Fails if the bundled metadata is malformed.
    pub(crate) fn bundled() -> Result<Self, Error> {
        Self::parse(CATALOG)
    }

    fn parse(text: &str) -> Result<Self, Error> {
        let raw: RawCatalog = toml::from_str(text).map_err(|error| Error::Setting {
            key: String::from("vocabulary catalog"),
            detail: error.to_string(),
        })?;
        let mut entries = Vec::with_capacity(raw.vocabulary.len());

        for raw_entry in raw.vocabulary {
            let entry = raw_entry.into_entry()?;
            if entries.iter().any(|held: &CatalogEntry| held.id == entry.id) {
                return Err(catalog_error(&entry.id, "the ID appears more than once"));
            }
            entries.push(entry);
        }

        Ok(Self { entries })
    }

    pub(crate) fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }

    pub(crate) fn find(&self, id: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    vocabulary: Vec<RawEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawEntry {
    id: String,
    description: String,
    revision: String,
    source: String,
    license: String,
    license_url: String,
    url: String,
    sha256: String,
    bytes: u64,
}

impl RawEntry {
    fn into_entry(self) -> Result<CatalogEntry, Error> {
        if !valid_id(&self.id) {
            return Err(catalog_error(
                &self.id,
                "IDs must start with a lowercase ASCII letter and contain only lowercase letters, digits, and hyphens",
            ));
        }
        if self.bytes == 0 {
            return Err(catalog_error(&self.id, "the artifact size must be greater than zero"));
        }
        for (name, value) in [
            ("source", self.source.as_str()),
            ("license URL", self.license_url.as_str()),
            ("artifact URL", self.url.as_str()),
        ] {
            if !value.starts_with("https://") {
                return Err(catalog_error(&self.id, &format!("{name} must use https")));
            }
        }

        let sha256 = parse_sha256(&self.sha256).map_err(|detail| catalog_error(&self.id, &detail))?;

        Ok(CatalogEntry {
            id: self.id,
            description: self.description,
            revision: self.revision,
            source: self.source,
            license: self.license,
            license_url: self.license_url,
            artifact: Artifact {
                url: self.url,
                sha256,
                bytes: self.bytes,
            },
        })
    }
}

fn catalog_error(id: &str, detail: &str) -> Error {
    Error::Setting {
        key: String::from("vocabulary catalog"),
        detail: format!("`{id}`: {detail}"),
    }
}

fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[cfg(test)]
mod service_regressions {
    use super::*;

    fn entry() -> RawEntry {
        RawEntry {
            id: String::from("tiny"),
            description: String::from("small vocabulary"),
            revision: String::from("1"),
            source: String::from("https://example.test/source"),
            license: String::from("MIT"),
            license_url: String::from("https://example.test/license"),
            url: String::from("https://example.test/words"),
            sha256: "0".repeat(64),
            bytes: 1,
        }
    }

    #[test]
    fn catalog_validation_reports_zero_size_and_each_insecure_url() {
        assert_eq!(entry().into_entry().unwrap().artifact.bytes, 1);
        let mut raw = entry();
        raw.bytes = 0;
        assert!(
            matches!(raw.into_entry(), Err(Error::Setting { key, detail }) if key == "vocabulary catalog" && detail == "`tiny`: the artifact size must be greater than zero")
        );
        let mut multiple = entry();
        multiple.source = String::from("http://example.test/source");
        multiple.url = String::from("http://example.test/words");
        assert!(
            matches!(multiple.into_entry(), Err(Error::Setting { key, detail }) if key == "vocabulary catalog" && detail == "`tiny`: source must use https")
        );
        for name in ["source", "license URL", "artifact URL"] {
            let mut raw = entry();
            match name {
                "source" => raw.source = String::from("http://example.test/source"),
                "license URL" => raw.license_url = String::from("http://example.test/license"),
                _ => raw.url = String::from("http://example.test/words"),
            }
            assert!(
                matches!(raw.into_entry(), Err(Error::Setting { key, detail }) if key == "vocabulary catalog" && detail == format!("`tiny`: {name} must use https"))
            );
        }
    }

    #[test]
    fn catalog_validation_reports_a_malformed_checksum_for_its_entry() {
        let mut raw = entry();
        raw.sha256 = String::from("zz");

        let error = raw.into_entry().unwrap_err();

        assert!(
            matches!(&error, Error::Setting { key, detail } if key == "vocabulary catalog" && detail.starts_with("`tiny`: ")),
            "{error}"
        );
    }

    fn catalog_text(ids: &[&str]) -> String {
        ids.iter()
            .map(|id| {
                format!(
                    "[[vocabulary]]\nid = \"{id}\"\ndescription = \"d\"\nrevision = \"1\"\nsource = \"https://example.test/source\"\n\
                     license = \"MIT\"\nlicense-url = \"https://example.test/license\"\nurl = \"https://example.test/words\"\n\
                     sha256 = \"{}\"\nbytes = 1\n",
                    "0".repeat(64)
                )
            })
            .collect::<Vec<_>>()
            .concat()
    }

    #[test]
    fn a_catalog_rejects_malformed_text_and_repeated_ids() {
        assert_eq!(Catalog::parse(&catalog_text(&["one", "two"])).unwrap().entries().len(), 2);

        let result = Catalog::parse("not [ toml");
        assert!(
            matches!(&result, Err(Error::Setting { key, .. }) if key == "vocabulary catalog"),
            "{result:?}"
        );

        let result = Catalog::parse(&catalog_text(&["one", "two", "one"]));
        assert!(
            matches!(&result, Err(Error::Setting { key, detail }) if key == "vocabulary catalog" && detail == "`one`: the ID appears more than once"),
            "{result:?}"
        );
    }

    #[test]
    fn ids_start_with_a_lowercase_letter_and_continue_with_lowercase_digits_or_hyphens() {
        for id in ["a", "a1", "a-b", "rust-crates2"] {
            assert!(valid_id(id), "{id}");
        }
        for id in ["", "1abc", "-a", "aB", "aBc", "a_b"] {
            assert!(!valid_id(id), "{id}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Catalog;

    #[test]
    fn the_bundled_catalog_parses_and_pins_plain_word_lists() {
        let catalog = Catalog::bundled().expect("the bundled catalog must parse");

        for id in ["companies", "computing-acronyms", "rust-crates", "software-tools"] {
            let entry = catalog.find(id).unwrap_or_else(|| panic!("the catalog must list {id}"));
            assert!(entry.artifact.bytes > 0, "{id} has an artifact size");
            assert_eq!(entry.license, "MIT", "{id} names its license");
            assert!(entry.source.contains("streetsidesoftware/cspell-dicts"));
            assert!(entry.artifact.url.contains("d8d2fdb3bc87667f9bab084e1ee2ee053e013286"));
        }
    }

    #[test]
    fn unsafe_file_name_ids_are_rejected() {
        let text = r#"
[[vocabulary]]
id = "../escape"
description = "bad"
revision = "upstream@1"
source = "https://example.test/source"
license = "MIT"
license-url = "https://example.test/license"
url = "https://example.test/words"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
bytes = 1
"#;

        let error = Catalog::parse(text).expect_err("path-like IDs must be rejected");
        assert!(error.to_string().contains("IDs must start"), "{error}");
    }
}
