// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::hash::Hasher;

use caseless::Caseless;
use rustc_hash::FxHasher;

/// Produces the Unicode Default Case Folding key for `text`.
pub fn case_fold_key(text: &str) -> String {
    text.chars().default_case_fold().collect()
}

/// Hashes the Unicode Default Case Folding key without materializing it.
pub fn case_fold_hash(text: &str) -> u64 {
    let mut hasher = FxHasher::default();

    if
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "ASCII default_case_fold emits exactly the same lowercase ASCII byte sequence as the fast path; only dispatch cost changes.")]
    text.is_ascii() {
        for byte in text.bytes() {
            hasher.write_u8(byte.to_ascii_lowercase());
        }
    } else {
        let mut encoded = [
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "encode_utf8 overwrites every byte in the returned slice; the initial contents of its four-byte buffer are never read.")]
        0_u8; 4];

        for character in text.chars().default_case_fold() {
            for &byte in character.encode_utf8(&mut encoded).as_bytes() {
                hasher.write_u8(byte);
            }
        }
    }

    hasher.finish()
}

/// Hashes a key that is already in Unicode Default Case Folding form.
pub fn folded_hash(text: &str) -> u64 {
    let mut hasher = FxHasher::default();

    for byte in text.bytes() {
        hasher.write_u8(byte);
    }

    hasher.finish()
}

/// Whether `folded` is the Unicode Default Case Folding key for `text`.
pub fn case_fold_eq(folded: &str, text: &str) -> bool {
    if
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "For two ASCII strings the Unicode case-fold iterator compares exactly the same lowercase ASCII sequence as the byte fast path.")]
    // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "When text is ASCII but folded is not, neither comparison can succeed: case folding ASCII cannot produce a non-ASCII folded key. Both-ASCII behavior is unchanged.")]
    folded.is_ascii() && text.is_ascii() {
        return folded.bytes().eq(text.bytes().map(|byte| byte.to_ascii_lowercase()));
    }

    folded.chars().eq(text.chars().default_case_fold())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::{FileFailurePersistence, RngSeed};

    use super::{case_fold_eq, case_fold_hash, case_fold_key, folded_hash};

    fn config() -> ProptestConfig {
        let mut config = ProptestConfig::with_failure_persistence(FileFailurePersistence::WithSource("proptest-regressions"));
        config.rng_seed = RngSeed::Fixed(0xca5e_f01d);
        config
    }

    #[test]
    fn non_ascii_letters_can_match_ascii_folded_entries() {
        for (text, folded) in [("\u{212a}elvin", "kelvin"), ("\u{17f}erver", "server"), ("Straße", "strasse")] {
            assert!(case_fold_eq(folded, text), "{text}");
            assert_eq!(case_fold_hash(text), folded_hash(folded), "{text}");
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn streamed_folds_match_materialized_unicode_keys(
            text in prop::collection::vec(any::<char>(), 0..32),
            candidate in prop::collection::vec(any::<char>(), 0..32),
        ) {
            let text: String = text.into_iter().collect();
            let candidate: String = candidate.into_iter().collect();
            let folded = case_fold_key(&text);

            prop_assert_eq!(case_fold_hash(&text), folded_hash(&folded));
            prop_assert!(case_fold_eq(&folded, &text));
            prop_assert_eq!(
                case_fold_eq(&folded, &candidate),
                folded == case_fold_key(&candidate),
            );
        }
    }
}
