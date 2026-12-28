// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Two spellings of one word, in one project.
//!
//! `normalise` and `normalize`, `cancelled` and `canceled`, `behaviour` and `behavior`: both are in
//! the dictionary, so nothing is misspelled, nothing is reported, and the codebase drifts until
//! searching for one of them finds half the occurrences. The evidence that one of them is wrong
//! here is not an outside opinion about which spelling is correct — it is the project's own text,
//! which has already answered the question a hundred times.
//!
//! The pairs are found by rule rather than by table. A dictionary treats `colour` and `color` as
//! two unrelated words, and a table of every British and American pair is a file nobody finishes,
//! so instead each word is reduced to a canonical form under the handful of endings the two
//! spellings actually differ in. The rules are deliberately loose, because a rule that fires on a
//! word it should not have costs nothing: a pair is only ever reported when the project writes both
//! spellings *and* the checker accepts both as words, which no accident of the rules can arrange.

use core::cmp::Reverse;

use cargo_spellotron_engine::Span;
use compact_str::CompactString;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::vocabulary::{Origin, Usage, Vocabulary};

/// A valid spelling that differs from the form preferred by this project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VariantFinding {
    written: String,
    span: Span,
    preferred: String,
    note: String,
}

impl VariantFinding {
    pub(crate) fn new(written: &str, span: Span, preferred: &str, note: String) -> Self {
        Self {
            written: written.to_owned(),
            span,
            preferred: preferred.to_owned(),
            note,
        }
    }

    pub(crate) fn written(&self) -> &str {
        &self.written
    }

    pub(crate) const fn span(&self) -> Span {
        self.span
    }

    pub(crate) fn preferred(&self) -> &str {
        &self.preferred
    }

    pub(crate) fn note(&self) -> &str {
        &self.note
    }
}

/// The endings the two spellings differ in, longest first so that `-ises` is not read as `-es`.
///
/// The right-hand side is the canonical form, chosen arbitrarily: it decides which words share a
/// key, and nothing else. Which spelling a project should use is decided by the project, from how
/// often it has used each of them.
const ENDINGS: &[(&str, &str)] = &[
    ("isations", "izations"),
    ("isation", "ization"),
    ("ising", "izing"),
    ("ised", "ized"),
    ("ises", "izes"),
    ("ise", "ize"),
    ("ogues", "ogs"),
    ("ogue", "og"),
    ("ouring", "oring"),
    ("oured", "ored"),
    ("ours", "ors"),
    ("our", "or"),
    ("res", "ers"),
    ("re", "er"),
    ("ces", "ses"),
    ("ce", "se"),
];

/// The suffixes a doubled `l` may hide in front of: `cancelled`, `travelling`, `modeller`.
const DOUBLED: &[&str] = &["ing", "ers", "er", "ed", "or"];

/// The spelling a project prefers, and the evidence that it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preferred {
    /// The spelling this project uses, in lowercase.
    pub word: String,

    /// How often it uses it.
    pub count: usize,

    /// The first place it does.
    pub first: Origin,
}

/// Which spellings this project has settled on, and what the alternatives to them are.
#[derive(Debug, Default, Clone)]
pub struct Variants {
    minority: FxHashMap<CompactString, Preferred>,
}

impl Variants {
    /// Works out, for each pair of spellings the project uses, which one wins.
    ///
    /// The majority wins, and an exact tie is broken alphabetically so that the answer does not
    /// depend on hash order.
    #[must_use]
    pub fn new(vocabulary: &Vocabulary) -> Self {
        let mut groups: FxHashMap<CompactString, Vec<&CompactString>> = FxHashMap::default();

        for word in vocabulary.usages().keys() {
            groups.entry(compact_key(word)).or_default().push(word);
        }

        let mut minority = FxHashMap::default();

        for (_key, mut spellings) in groups {
            if
            // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "A group of one spelling reaches record with that spelling as the winner, and record skips the winner, so nothing is recorded either way.")]
            spellings.len() <
            // #[gamma::skip(literal.int_decrement, literal.int_to_zero, tag = "equivalent", reason = "Groups are never empty, so the guard never fires; a group of one spelling then reaches record with that spelling as the winner, and record skips the winner.")]
            2
            {
                // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "A group of one spelling reaches record with that spelling as the winner, and record skips the winner, so nothing is recorded either way.")]
                continue;
            }

            // Sorted first, so that both the choice of winner and the entries left behind are the
            // same on every run over the same tree.
            spellings.sort_unstable();

            // Both of these hold for a group that got this far — every spelling came from the
            // count table, and the group is not empty — so a chain rather than two guards, which
            // would be two branches nothing can take.
            if let Some(winner) = spellings
                .iter()
                .min_by_key(|word| Reverse(vocabulary.count(word)))
                .map(|word| (*word).clone())
                && let Some(usage) = vocabulary.usage(&winner)
            {
                record(&mut minority, &spellings, &winner, usage);
            }
        }

        Self { minority }
    }

    /// The spelling the project prefers to `word`, if `word` is the one it uses less.
    #[must_use]
    pub fn preferred(&self, word: &str) -> Option<&Preferred> {
        self.minority.get(&compact_lowercase(word))
    }

    /// Whether nothing was found to say.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.minority.is_empty()
    }
}

/// Records every spelling but `winner` as one the project uses less.
fn record(minority: &mut FxHashMap<CompactString, Preferred>, spellings: &[&CompactString], winner: &str, usage: &Usage) {
    for spelling in spellings {
        if *spelling == winner {
            continue;
        }

        let _replaced = minority.insert(
            (*spelling).clone(),
            Preferred {
                word: winner.to_owned(),
                count: usage.count,
                first: usage.first.clone(),
            },
        );
    }
}

/// The canonical form two spellings of one word share.
///
/// One ending rule, applied to the end of the word and then to what is left of it, and one
/// doubled-consonant rule. A word no rule
/// fires on is its own key, which is the common case and costs one failed comparison per ending.
#[must_use]
pub fn key(word: &str) -> String {
    compact_key(word).to_string()
}

fn compact_key(word: &str) -> CompactString {
    let mut stem = compact_lowercase(word);
    let mut endings = Vec::new();

    loop {
        let mut reduced =
        // #[gamma::skip(literal.bool_flip, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        false;

        for (from, to) in ENDINGS {
            let Some(prefix) = stem.strip_suffix(from) else {
                continue;
            };
            // A word that is nothing but the ending — `our`, `re`, `ce` — is a word in its own
            // right rather than the tail of a longer one, and rewriting it would pair `our` with
            // `or`, which are not two spellings of anything.
            if prefix.is_empty() {
                // #[gamma::skip(loop.break_to_continue, tag = "equivalent", reason = "No entry of ENDINGS ends with a later entry, so a stem that is exactly one ending matches nothing further in the scan and the pass ends unreduced either way.")]
                break;
            }

            endings.push(to);
            // #[gamma::skip(stmt.delete_call, tag = "outofmem", reason = "Without truncating the stem the same ending matches on every pass, so the endings list grows without bound.")]
            stem.truncate(prefix.len());
            reduced = true;
            // #[gamma::skip(loop.break_to_continue, loop.delete_break, tag = "equivalent", reason = "A stem ends with at most one entry of ENDINGS, so the sequence of strips is fixed by the stem; scanning on after a strip finds in this pass only what the next pass would find.")]
            break;
        }

        if
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "Never leaving the outer loop repeats the endings scan forever once no ending matches.")]
        !reduced {
            // #[gamma::skip(loop.break_to_continue, loop.delete_break, tag = "timeout", reason = "Without the break the outer loop repeats the endings scan forever once no ending matches.")]
            break;
        }
    }

    for suffix in DOUBLED {
        if let Some(prefix) = stem.strip_suffix(suffix)
            && let Some(single) = prefix.strip_suffix("ll")
        {
            let single_len = single.len();
            stem.truncate(single_len);
            stem.push('l');
            stem.push_str(suffix);
            // #[gamma::skip(loop.delete_break, loop.break_to_continue, tag = "equivalent", reason = "The rewritten stem still ends with the suffix just matched, and no later entry of DOUBLED is a suffix of it or ends with it, so the rest of the scan matches nothing.")]
            break;
        }
    }

    for ending in endings.into_iter().rev() {
        stem.push_str(ending);
    }

    stem
}

fn compact_lowercase(word: &str) -> CompactString {
    let mut lowered = CompactString::default();
    lowered.extend(word.chars().flat_map(char::to_lowercase));
    lowered
}

#[cfg(test)]
mod tests {
    use super::{compact_key, key};

    #[test]
    fn ordinary_variant_keys_are_stored_inline() {
        assert!(!compact_key("catalogue").is_heap_allocated());
    }

    #[test]
    fn a_long_repeated_suffix_chain_is_normalized_iteratively() {
        let word = "our".repeat(20_000);

        assert_eq!(key(&word), format!("our{}", "or".repeat(19_999)));
    }
}

#[cfg(test)]
mod service_regressions {
    use super::*;
    use crate::report::Finding;
    use crate::vocabulary::WordCounts;

    #[test]
    fn a_variant_report_offers_the_majority_spelling_as_its_fix() {
        let counts: WordCounts = [("colour", 1), ("color", 3)]
            .into_iter()
            .map(|(word, count)| {
                (
                    CompactString::new(word),
                    Usage {
                        count,
                        first: Origin {
                            path: "notes.txt".into(),
                            line: 1,
                        },
                    },
                )
            })
            .collect();
        let vocabulary = Vocabulary::from_counts(counts);
        let preferred = vocabulary.variants().preferred("colour").unwrap();
        let finding = Finding::variant(
            cargo_spellotron_engine::SegmentKind::Prose,
            VariantFinding::new("colour", Span::new(0, 6), &preferred.word, String::from("majority spelling")),
        );
        assert_eq!(finding.suggestions().collect::<Vec<_>>(), ["color"]);
    }

    fn variants_of(counts: &[(&str, usize)]) -> Variants {
        Vocabulary::from_counts(
            counts
                .iter()
                .map(|(word, count)| {
                    (
                        CompactString::new(word),
                        Usage {
                            count: *count,
                            first: Origin {
                                path: format!("{word}.txt").into(),
                                line: 1,
                            },
                        },
                    )
                })
                .collect(),
        )
        .variants()
        .clone()
    }

    fn preferred_word<'a>(variants: &'a Variants, word: &str) -> Option<&'a str> {
        variants.preferred(word).map(|preferred| preferred.word.as_str())
    }

    #[test]
    fn three_spellings_of_one_word_all_yield_to_the_majority() {
        let variants = variants_of(&[("colourise", 1), ("colorise", 2), ("colorize", 5)]);

        assert_eq!(preferred_word(&variants, "colourise"), Some("colorize"));
        assert_eq!(preferred_word(&variants, "colorise"), Some("colorize"));
        assert_eq!(preferred_word(&variants, "colorize"), None);
    }

    #[test]
    fn a_tie_between_spellings_goes_to_the_alphabetically_first() {
        let groups: [&[&str]; 8] = [
            &["colourise", "colorise", "colorize"],
            &["organise", "organize"],
            &["catalogue", "catalog"],
            &["theatre", "theater"],
            &["travelling", "traveling"],
            &["licence", "license"],
            &["flavouring", "flavoring"],
            &["realisations", "realizations"],
        ];
        let counts: Vec<(&str, usize)> = groups.iter().copied().flatten().map(|word| (*word, 1)).collect();
        let variants = variants_of(&counts);

        for group in groups {
            let mut spellings = group.to_vec();
            spellings.sort_unstable();
            let (winner, losers) = spellings.split_first().expect("every group lists at least one spelling");
            assert_eq!(preferred_word(&variants, winner), None, "{group:?}");
            for loser in losers {
                assert_eq!(preferred_word(&variants, loser), Some(*winner), "{group:?}");
            }
        }
    }
}
