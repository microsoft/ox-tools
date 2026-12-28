// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Live per-binary kill counts for fallback execution order.

use core::fmt;
use core::time::Duration;
use std::sync::Arc;

use super::{BinaryIdentity, FileLearning, Killers, Plan, TestBinary};
use crate::HashMap;

#[derive(Debug, Default)]
pub(super) struct BinaryKills {
    counts: TargetCounts<usize>,
    credited: HashMap<u32, BinaryIdentity>,
    packages: HashMap<u32, Arc<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum BinaryLocality {
    Item,
    File,
    Global,
}

pub(super) struct BinaryPreference {
    pub(super) locality: BinaryLocality,
    pub(super) kills: u64,
    pub(super) passes: u64,
    pub(super) cost: Duration,
}

impl BinaryPreference {
    pub(super) fn new(cost: Duration) -> Self {
        Self {
            locality: BinaryLocality::Global,
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "FileLearning replaces kills whenever it selects item or file locality. BinaryKills replaces every remaining global count before scoring, so the constructor's initial kill count is never scored.")]
            kills: 0,
            passes: 0,
            cost,
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "large-count rounding can only reorder required executions, never omit them"
    )]
    fn score(&self) -> f64 {
        self.kills as f64 / (self.passes as f64 + 1.0) / self.cost.max(Duration::from_nanos(1)).as_secs_f64()
    }
}

/// Separates persisted target qualifiers so live lookups can borrow all three string components.
pub(super) struct TargetCounts<V> {
    packages: HashMap<String, HashMap<String, HashMap<String, V>>>,
}

impl<V> fmt::Debug for TargetCounts<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(core::any::type_name::<Self>())
            .field("packages", &self.packages.len())
            .finish()
    }
}

impl<V> Default for TargetCounts<V> {
    fn default() -> Self {
        Self {
            packages: HashMap::default(),
        }
    }
}

impl<V: Default> TargetCounts<V> {
    pub(super) fn entry(&mut self, package: &str, target: &str) -> &mut V {
        let (kind, name) = split_target(target);
        self.packages
            .entry(package.to_owned())
            .or_default()
            .entry(kind.to_owned())
            .or_default()
            .entry(name.to_owned())
            .or_default()
    }

    pub(super) fn get_mut(&mut self, package: &str, target: &str) -> Option<&mut V> {
        let (kind, name) = split_target(target);
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Production callers move previously credited killers whose package and kind entries were already inserted and never removed.")]
        self.packages.get_mut(package)?.get_mut(kind)?.get_mut(name)
    }

    pub(super) fn for_binary(&self, binary: &TestBinary) -> impl Iterator<Item = &V> {
        let package = self.packages.get(&binary.package);
        let qualified = package
            .and_then(|kinds| kinds.get(binary.target_kind.as_str()))
            .and_then(|names| names.get(binary.target.as_str()));
        let legacy = (!binary.target_kind.is_empty())
            .then(|| {
                package
                    .and_then(|kinds| kinds.get(""))
                    .and_then(|names| names.get(binary.target.as_str()))
            })
            .flatten();
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Consumers sum counts or select the earliest recorded candidate; reversing the qualified and legacy entries changes neither result.")]
        [qualified, legacy].into_iter().flatten()
    }
}

fn split_target(target: &str) -> (&str, &str) {
    target
        .split_once(':')
        .filter(|(kind, _name)| !kind.is_empty())
        .unwrap_or(("", target))
}

impl BinaryKills {
    pub(super) fn new(plan: &Plan, killers: &Killers) -> Self {
        let mut result = Self::default();
        for (_, killer) in killers.iter() {
            *result.counts.entry(&killer.package, &killer.target) += 1;
        }
        for mutant in plan.mutants.iter().filter(|mutant| mutant.ordinal > 0) {
            result.packages.insert(mutant.ordinal, Arc::clone(&mutant.package));
            if let Some(killer) = killers.hint(&mutant.id) {
                result.credited.insert(mutant.ordinal, BinaryIdentity::from_killer(killer));
            }
        }
        result
    }

    pub(super) fn record(&mut self, ordinal: u32, binary: &TestBinary) {
        let identity = BinaryIdentity::from_binary(binary);
        if let Some(previous) = self.credited.insert(ordinal, identity.clone()) {
            if
            // #[gamma::skip(cond.always_false, reason = "On reconfirmation previous==new identity, forcing the early-return guard false decrements that identity's count then increments the very same entry. Credited map was already updated identically; count>=1 is guaranteed by its credited member. No callback/order read occurs between decrement/increment. Final counts and all exposed ranking remain identical.", tag = "equivalent")]
            previous == identity {
                return;
            }
            let count = self
                .counts
                .get_mut(&previous.package, &previous.target)
                .expect("each credited mutant contributes to its binary's count");
            *count = count.checked_sub(1).expect("a credited mutant contributes at least one kill");
        }
        *self.counts.entry(&identity.package, &identity.target) += 1;
    }

    pub(super) fn order(&self, ordinal: u32, reachable: &[&TestBinary], learning: Option<(&FileLearning, &str)>) -> Vec<usize> {
        let package = self.packages.get(&ordinal);
        let mut preferences = learning.map_or_else(
            || reachable.iter().map(|binary| BinaryPreference::new(binary.baseline)).collect(),
            |(learning, item)| learning.binary_preferences(item, reachable),
        );
        for (binary, preference) in reachable.iter().zip(&mut preferences) {
            if preference.locality == BinaryLocality::Global {
                preference.kills = self.count(binary) as u64;
            }
        }
        let mut order = (0..reachable.len()).collect::<Vec<_>>();
        let tier = |index: usize| {
            let preference = &preferences[index];
            (
                preference.locality,
                preference.locality == BinaryLocality::Global
                    && package.is_some_and(|package| package.as_ref() != reachable[index].package),
            )
        };
        order.sort_by(|&left, &right| {
            tier(left)
                .cmp(&tier(right))
                .then_with(|| preferences[right].score().total_cmp(&preferences[left].score()))
                .then_with(|| preferences[left].cost.cmp(&preferences[right].cost))
                .then_with(|| left.cmp(&right))
        });
        order
    }

    fn count(&self, binary: &TestBinary) -> usize {
        self.counts.for_binary(binary).copied().sum()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::super::Mutant;
    use super::*;
    use crate::exec::sweep::staged::killer_for;
    use crate::exec::sweep::tests::{ranked_binaries, unreachable_harness};
    use crate::fixtures;

    #[test]
    fn binary_scores_use_smoothed_pass_counts_and_a_nonzero_cost_floor() {
        for (kills, passes, cost, expected) in [
            (6, 2, Duration::from_millis(500), 4.0),
            (0, 0, Duration::from_secs(1), 0.0),
            (2, 0, Duration::from_secs(1), 2.0),
        ] {
            let preference = BinaryPreference {
                kills,
                passes,
                ..BinaryPreference::new(cost)
            };
            assert!(preference.score().total_cmp(&expected).is_eq());
        }
        let preference = BinaryPreference {
            kills: 1,
            ..BinaryPreference::new(Duration::ZERO)
        };
        let minimum_cost = BinaryPreference {
            kills: 1,
            ..BinaryPreference::new(Duration::from_nanos(1))
        };
        assert!(preference.score().is_finite());
        assert!(preference.score().total_cmp(&minimum_cost.score()).is_eq());
    }

    #[test]
    fn killing_evidence_is_ranked_per_measured_cost_not_just_by_total_kills() {
        let mut binaries = ranked_binaries();
        binaries[0].baseline = Duration::from_millis(100);
        binaries[1].baseline = Duration::from_millis(1);
        let plan = fixtures::plan(vec![fixtures::mutant()]);
        let mut counts = BinaryKills::new(&plan, &Killers::default());
        for ordinal in 100..110 {
            counts.record(ordinal, &binaries[0]);
        }
        counts.record(110, &binaries[1]);
        let reachable = binaries.iter().collect::<Vec<_>>();
        assert_eq!(counts.order(plan.mutants[0].ordinal, &reachable, None), [1, 0]);
    }

    #[test]
    fn subnanosecond_costs_use_a_one_nanosecond_floor_when_ranking_kills() {
        let mut binaries = ranked_binaries();
        binaries[0].baseline = Duration::ZERO;
        binaries[1].baseline = Duration::from_nanos(2);
        let plan = fixtures::plan(vec![fixtures::mutant()]);
        let mut counts = BinaryKills::new(&plan, &Killers::default());
        counts.record(100, &binaries[0]);
        counts.record(101, &binaries[1]);
        counts.record(102, &binaries[1]);
        let reachable = binaries.iter().collect::<Vec<_>>();
        assert_eq!(counts.order(plan.mutants[0].ordinal, &reachable, None), [0, 1]);
    }

    #[test]
    fn item_local_kill_evidence_outranks_the_global_package_preference() {
        let mut binaries = ranked_binaries();
        binaries[0].package = "foreign".into();
        let mut mutant = fixtures::mutant();
        mutant.package = "subject".into();
        let plan = fixtures::plan(vec![mutant]);
        let counts = BinaryKills::new(&plan, &Killers::default());
        let reachable = binaries.iter().collect::<Vec<_>>();
        let ordinal = plan.mutants[0].ordinal;
        assert_eq!(counts.order(ordinal, &reachable, None), [1, 0]);
        let learning = FileLearning::new();
        for test in ["first", "second"] {
            learning.publish("function", &super::super::killed_by(killer_for(&binaries[0], test)));
        }
        learning.publish("function", &super::super::killed_by(killer_for(&binaries[1], "local")));
        assert_eq!(counts.order(ordinal, &reachable, Some((&learning, "function"))), [0, 1]);
    }

    #[test]
    fn global_kill_ranking_retains_current_item_pass_evidence() {
        let binaries = ranked_binaries();
        let mut counts = BinaryKills::new(&fixtures::plan(Vec::new()), &Killers::default());
        for ordinal in 100..110 {
            counts.record(ordinal, &binaries[0]);
        }
        counts.record(110, &binaries[1]);
        let reachable = binaries.iter().collect::<Vec<_>>();
        let learning = FileLearning::new();
        assert_eq!(counts.order(1, &reachable, Some((&learning, "function"))), [0, 1]);
        learning.reached("function", &binaries[0], binaries[0].baseline);
        for _ in 0..14 {
            learning.record_canonical_pass("function", &binaries[0], true);
        }
        assert_eq!(counts.order(1, &reachable, Some((&learning, "function"))), [1, 0]);
    }

    #[test]
    fn local_kills_outrank_global_popularity_and_use_whole_binary_timings_and_passes() {
        let mut binaries = ranked_binaries();
        binaries[0].baseline = Duration::from_millis(1);
        binaries[1].baseline = Duration::from_millis(100);
        let plan = fixtures::plan(vec![fixtures::mutant()]);
        let mut counts = BinaryKills::new(&plan, &Killers::default());
        for ordinal in 100..200 {
            counts.record(ordinal, &binaries[0]);
        }
        let learning = FileLearning::new();
        let reachable = binaries.iter().collect::<Vec<_>>();
        let ordinal = plan.mutants[0].ordinal;
        learning.publish("function", &super::super::killed_by(killer_for(&binaries[1], "local")));
        assert_eq!(counts.order(ordinal, &reachable, Some((&learning, "function"))), [1, 0]);
        assert_eq!(counts.order(ordinal, &reachable, Some((&learning, "neighbor"))), [1, 0]);
        learning.publish("neighbor", &super::super::killed_by(killer_for(&binaries[0], "other")));
        assert_eq!(counts.order(ordinal, &reachable, Some((&learning, "function"))), [1, 0]);
        learning.publish("function", &super::super::killed_by(killer_for(&binaries[0], "same")));
        learning.reached("function", &binaries[0], Duration::from_millis(20));
        learning.reached("function", &binaries[1], Duration::from_millis(2));
        assert_eq!(counts.order(ordinal, &reachable, Some((&learning, "function"))), [1, 0]);
        for _ in 0..15 {
            learning.record_canonical_pass("function", &binaries[1], true);
        }
        assert_eq!(counts.order(ordinal, &reachable, Some((&learning, "function"))), [0, 1]);
    }

    #[test]
    fn target_count_debug_does_not_require_debuggable_values() {
        struct Opaque;

        let _summary = format!("{:?}", TargetCounts::<Opaque>::default());
    }

    #[test]
    fn recovered_missing_legacy_binary_credit_is_exactly_zero_after_a_qualified_hit() {
        let binary = TestBinary {
            package: "package".into(),
            target: "same-name".into(),
            target_kind: "test".into(),
            ..crate::testing::test_binary("unused")
        };
        let mut killers = Killers::default();
        killers.record("historical".into(), killer_for(&binary, "known"));
        let counts = BinaryKills::new(&fixtures::plan(Vec::new()), &killers);
        assert_ne!(BinaryIdentity::from_binary(&binary).target, binary.target);
        assert_eq!(counts.count(&binary), 1);
        let uncredited = TestBinary {
            target_kind: "bench".into(),
            ..binary
        };
        assert_eq!(counts.count(&uncredited), 0);
    }

    #[test]
    fn recovered_zero_ordinal_hints_do_not_become_executable_credits_or_packages() {
        let mutant = Mutant {
            ordinal: 0,
            ..fixtures::mutant()
        };
        let binary = crate::testing::test_binary("unused-binary");
        let mut killers = Killers::default();
        killers.record(mutant.id.clone(), killer_for(&binary, "known"));
        let counts = BinaryKills::new(&fixtures::plan(vec![mutant]), &killers);
        assert!(counts.credited.is_empty());
        assert!(counts.packages.is_empty());
        assert_eq!(counts.count(&binary), 1);
    }

    #[test]
    fn known_mutants_are_counted_once_and_credit_moves_when_the_killer_changes() {
        let (_directory, _work, plan, binaries) = unreachable_harness(ranked_binaries().to_vec());
        let mutant = &plan.mutants[0];
        let mut killers = Killers::default();
        killers.record(mutant.id.clone(), killer_for(&binaries[1], "known"));
        let mut counts = BinaryKills::new(&plan, &killers);
        assert_eq!(counts.count(&binaries[1]), 1);
        counts.record(mutant.ordinal, &binaries[1]);
        assert_eq!(counts.count(&binaries[1]), 1, "reconfirmation must not count the same mutant twice");
        counts.record(mutant.ordinal, &binaries[0]);
        assert_eq!(counts.count(&binaries[1]), 0);
        assert_eq!(counts.count(&binaries[0]), 1);
        counts.record(mutant.ordinal + 1, &binaries[0]);
        assert_eq!(counts.count(&binaries[0]), 2);
    }

    #[test]
    fn kill_counts_preserve_package_tiers_and_canonical_ties_and_update_live() {
        let mut binaries = ranked_binaries().to_vec();
        binaries[0].baseline = Duration::from_millis(1);
        binaries[1].baseline = Duration::from_secs(10);
        let other = binaries
            .iter()
            .cloned()
            .map(|mut binary| {
                binary.package = "other".into();
                binary
            })
            .collect::<Vec<_>>();
        binaries.extend(other);
        let (_directory, _work, plan, binaries) = unreachable_harness(binaries);
        let mut killers = Killers::default();
        for ordinal in 0..3 {
            killers.record(format!("own-{ordinal}").into(), killer_for(&binaries[1], "known"));
        }
        for ordinal in 0..5 {
            killers.record(format!("other-{ordinal}").into(), killer_for(&binaries[3], "known"));
        }
        let mut counts = BinaryKills::new(&plan, &killers);
        let reachable = binaries.iter().collect::<Vec<_>>();
        let ordinal = plan.mutants[0].ordinal;
        assert_eq!(counts.order(ordinal, &reachable, None), [1, 0, 3, 2]);
        for mutant in 100..104 {
            counts.record(mutant, &binaries[0]);
        }
        assert_eq!(counts.order(ordinal, &reachable, None), [0, 1, 3, 2]);
        let empty = BinaryKills::new(&plan, &Killers::default());
        assert_eq!(
            empty.order(ordinal, &reachable, None),
            [0, 1, 2, 3],
            "ties retain baseline and stable identity ordering"
        );
    }

    #[test]
    fn legacy_hint_credit_is_not_duplicated_when_a_qualified_killer_is_confirmed() {
        let mut binaries = ranked_binaries();
        binaries[0].target_kind = "lib".into();
        let (_directory, _work, plan, binaries) = unreachable_harness(binaries.to_vec());
        let mut known = killer_for(&binaries[0], "known");
        known.target = binaries[0].target.clone();
        let mut killers = Killers::default();
        killers.record(plan.mutants[0].id.clone(), known);
        let mut counts = BinaryKills::new(&plan, &killers);
        assert_eq!(counts.count(&binaries[0]), 1);
        counts.record(plan.mutants[0].ordinal, &binaries[0]);
        assert_eq!(counts.count(&binaries[0]), 1);
        let mut different_kind = binaries[0].clone();
        different_kind.target_kind = "test".into();
        assert_eq!(counts.count(&different_kind), 0);
    }
}
