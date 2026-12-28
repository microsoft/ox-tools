// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The word lists that ship inside the binary.
//!
//! Every project's first hour with a spell checker is spent listing the same jargon: `impl`,
//! `stdout`, `kubectl`, `viewport`. It is the same list in every project, nobody enjoys writing it,
//! and a checker that makes people write it is a checker they turn off. These are that list,
//! already written, chosen a topic at a time rather than all at once so that a Rust project is not
//! also accepting every word a Kubernetes cluster needs.

use std::sync::{Mutex, PoisonError};

use sha2::{Digest as _, Sha256};

use crate::config::Config;
use crate::corrections::{self, EnglishLocales};

/// The corpus of known misspellings that ships inside the binary.
///
/// A word list says what a project accepts; this says what is always wrong and what it was meant
/// to be. It is vendored rather than depended on so that the dependency tree and the compile time
/// stay what this project chose them to be, and it is refreshed by
/// `spellotron/tools/refresh-corrections.sh`.
pub const CORRECTIONS: &str = include_str!("../corrections/typos.csv");

/// The English locales whose bundled corrections this configuration consults, or `None` when it
/// consults none.
///
/// `None` unless the run is configured with an English dictionary: the bundled corpus is English,
/// and loading it beside a run that has only German or French dictionaries would report an English
/// spelling as the certain correction for a word in another language.
///
/// The engine that loads the corpus and the fingerprint that keys the cache on it both start from
/// this one function, so the two can never disagree about what a run actually consults.
#[must_use]
pub(crate) fn english_correction_locales(config: &Config) -> Option<EnglishLocales> {
    if !config.use_builtin_english_corrections {
        return None;
    }

    let locales = corrections::english_locales(&config.languages);
    (!locales.is_empty()).then_some(locales)
}

/// A digest identifying the bundled corrections `locales` select, without generating the regional
/// text: the locale-neutral corpus, then the regional corrections, which are a pure function of the
/// regional table and the configured regions in order.
#[must_use]
pub(crate) fn english_correction_digest(locales: &EnglishLocales) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(static_digest(CORRECTIONS));

    if !locales.regions().is_empty() {
        hash.update(static_digest(corrections::REGIONAL));
        for region in locales.regions() {
            hash.update(region.name().as_bytes());
            hash.update([0]);
        }
    }

    hash.finalize().into()
}

/// The SHA-256 of compile-time text, computed once per process.
///
/// Text compiled into the binary cannot change while the process runs, so its address and length
/// identify it.
#[must_use]
pub(crate) fn static_digest(text: &'static str) -> [u8; 32] {
    type Digests = Vec<((usize, usize), [u8; 32])>;
    static DIGESTS: Mutex<Digests> = Mutex::new(Vec::new());

    let identity = (text.as_ptr().addr(), text.len());
    let mut digests = DIGESTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&(_identity, digest)) = digests.iter().find(|(known, _digest)| *known == identity) {
        return digest;
    }

    let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    // #[gamma::skip(stmt.delete_call, tag = "performance-only", reason = "Without remembering the digest every call rehashes the same immutable compile-time text and returns the identical SHA-256, so only the cost of later calls changes.")]
    digests.push((identity, digest));

    digest
}

/// The domain vocabularies that ship inside the binary, by configuration name.
pub const LISTS: &[(&str, &str)] = &[
    ("code", include_str!("domain-vocabularies/code.txt")),
    ("csharp", include_str!("domain-vocabularies/csharp.txt")),
    ("go", include_str!("domain-vocabularies/go.txt")),
    ("javascript", include_str!("domain-vocabularies/javascript.txt")),
    ("ops", include_str!("domain-vocabularies/ops.txt")),
    ("python", include_str!("domain-vocabularies/python.txt")),
    ("rust", include_str!("domain-vocabularies/rust.txt")),
    ("typescript", include_str!("domain-vocabularies/typescript.txt")),
    ("web", include_str!("domain-vocabularies/web.txt")),
];

/// The contents of the domain vocabulary called `name`.
#[must_use]
pub fn list(name: &str) -> Option<&'static str> {
    LISTS
        .iter()
        .find(|&&(bundled, _words)| bundled == name)
        .map(|&(_bundled, words)| words)
}

/// The names of every domain vocabulary, for an error message that has to say what was available.
#[must_use]
pub fn names() -> Vec<&'static str> {
    LISTS.iter().map(|&(name, _words)| name).collect()
}

#[cfg(test)]
mod tests {
    use sha2::{Digest as _, Sha256};

    use super::{CORRECTIONS, english_correction_digest, english_correction_locales, static_digest};
    use crate::config::Config;
    use crate::corrections::english_locales;

    fn locales(languages: &[&str]) -> crate::corrections::EnglishLocales {
        english_locales(&languages.iter().map(|&language| language.to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn a_static_digest_is_the_hash_of_the_text() {
        let expected: [u8; 32] = Sha256::digest(CORRECTIONS.as_bytes()).into();

        assert_eq!(static_digest(CORRECTIONS), expected);
        assert_eq!(static_digest(CORRECTIONS), expected, "the remembered digest");
        assert_ne!(static_digest("a"), static_digest("b"));
    }

    #[test]
    fn the_correction_digest_identifies_the_configured_regions() {
        let american = english_correction_digest(&locales(&["en_US"]));

        assert_eq!(american, english_correction_digest(&locales(&["en-us"])));
        assert_ne!(american, english_correction_digest(&locales(&["en_GB"])));
        assert_ne!(american, english_correction_digest(&locales(&["en"])));
        assert_eq!(
            english_correction_digest(&locales(&["en"])),
            english_correction_digest(&locales(&["en_NZ"])),
            "no region selects only the locale-neutral corpus"
        );
    }

    #[test]
    fn the_correction_digest_hashes_the_corpora_and_terminated_region_names() {
        let corpus: [u8; 32] = Sha256::digest(CORRECTIONS.as_bytes()).into();
        let regional: [u8; 32] = Sha256::digest(crate::corrections::REGIONAL.as_bytes()).into();

        let neutral: [u8; 32] = Sha256::digest(corpus).into();
        assert_eq!(english_correction_digest(&locales(&["en"])), neutral);

        let mut hash = Sha256::new();
        hash.update(corpus);
        hash.update(regional);
        for region in locales(&["en_US", "en_GB"]).regions() {
            hash.update(region.name().as_bytes());
            hash.update([0]);
        }
        let regional_expected: [u8; 32] = hash.finalize().into();
        assert_eq!(english_correction_digest(&locales(&["en_US", "en_GB"])), regional_expected);
    }

    #[test]
    fn only_an_english_run_with_bundled_corrections_consults_them() {
        assert!(english_correction_locales(&Config::default()).is_some());
        let german = Config {
            languages: vec![String::from("de_DE")],
            ..Config::default()
        };
        assert!(english_correction_locales(&german).is_none());
        let disabled = Config {
            use_builtin_english_corrections: false,
            ..Config::default()
        };
        assert!(english_correction_locales(&disabled).is_none());
    }
}
