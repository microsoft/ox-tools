// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The bounded edit distance the near-miss checks share.

use cargo_spellotron_text::edits;
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngSeed};

/// A fixed seed, so a failure in CI replays locally, with failures recorded beside this file.
fn config() -> ProptestConfig {
    let mut config = ProptestConfig::with_failure_persistence(FileFailurePersistence::WithSource("proptest-regressions"));
    config.rng_seed = RngSeed::Fixed(0xd157_a9ce);
    config
}

#[test]
fn the_distance_is_the_number_of_edits_between_the_two() {
    assert_eq!(edits("kitten", "sitting", 5), Some(3));
    assert_eq!(edits("same", "same", 1), Some(0));
    assert_eq!(edits("", "abc", 5), Some(3));
}

#[test]
fn a_transposition_is_one_slip_rather_than_two() {
    assert_eq!(edits("alpah", "alpha", 1), Some(1));
    assert_eq!(edits("chekcer", "checker", 1), Some(1));
}

#[test]
fn the_answer_is_abandoned_once_it_is_too_far_to_matter() {
    assert_eq!(edits("kitten", "sitting", 2), None);
    assert_eq!(edits("a", "aaaaaaaa", 2), None);
}

#[test]
fn equal_unicode_ends_do_not_change_the_middle_distance() {
    assert_eq!(edits("préabfin", "prébafin", 1), Some(1));
    assert_eq!(edits("東京a", "東京b", 1), Some(1));
}

#[test]
fn an_unbounded_request_still_returns_the_exact_answer() {
    assert_eq!(edits("kitten", "sitting", usize::MAX), Some(3));
}

#[test]
fn exhaustive_small_words_match_an_unbanded_unicode_oracle() {
    let mut words = vec![String::new()];
    let mut layer = vec![String::new()];
    for _ in 0..4 {
        layer = layer
            .iter()
            .flat_map(|prefix| ['a', 'b', 'é'].map(|letter| format!("{prefix}{letter}")))
            .collect();
        words.extend(layer.iter().cloned());
    }

    for left in &words {
        for right in &words {
            let exact = full_distance(&left.chars().collect::<Vec<_>>(), &right.chars().collect::<Vec<_>>());
            for allowed in [0, 1, 2, 3, 4, 5, usize::MAX] {
                assert_eq!(
                    edits(left, right, allowed),
                    (exact <= allowed).then_some(exact),
                    "{left:?}, {right:?}, bound {allowed}"
                );
            }
        }
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_banded_distance_matches_the_full_matrix_at_every_threshold(
        left in prop::collection::vec(
            prop_oneof![Just('a'), Just('b'), Just('é'), any::<char>()],
            0..12,
        ),
        right in prop::collection::vec(
            prop_oneof![Just('a'), Just('b'), Just('é'), any::<char>()],
            0..12,
        ),
    ) {
        let exact = full_distance(&left, &right);
        let left_text: String = left.iter().collect();
        let right_text: String = right.iter().collect();

        for allowed in 0..=left.len().saturating_add(right.len()).saturating_add(1) {
            let expected = (exact <= allowed).then_some(exact);

            prop_assert_eq!(
                edits(&left_text, &right_text, allowed),
                expected,
                "left={:?}, right={:?}, allowed={}",
                left_text,
                right_text,
                allowed,
            );
        }
    }
}

/// The former full-matrix recurrence, retained here only as a differential oracle.
fn full_distance<T: Eq>(left: &[T], right: &[T]) -> usize {
    let mut rows: Vec<Vec<usize>> = vec![(0..=right.len()).collect()];

    for (row, from) in left.iter().enumerate() {
        let mut current = vec![0_usize; right.len() + 1];
        current[0] = row + 1;

        for (column, to) in right.iter().enumerate() {
            let substitution = rows[row][column] + usize::from(from != to);
            let mut best = substitution.min(rows[row][column + 1] + 1).min(current[column] + 1);

            if row > 0 && column > 0 && from == &right[column - 1] && &left[row - 1] == to {
                best = best.min(rows[row - 1][column - 1] + 1);
            }

            current[column + 1] = best;
        }

        rows.push(current);
    }

    rows.last().and_then(|row| row.last()).copied().unwrap_or_default()
}
