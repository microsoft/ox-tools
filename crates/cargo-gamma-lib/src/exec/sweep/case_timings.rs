// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{Duration, Killer, Mutex, TestBinary, Verdict};
use crate::HashMap;

#[derive(Debug, Default)]
pub(super) struct CaseTimings {
    minimums: Mutex<HashMap<Killer, Duration>>,
}

impl CaseTimings {
    pub(super) fn observe(&self, case: Killer, verdict: &Verdict, elapsed: Duration) {
        if !matches!(verdict, Verdict::Passed) {
            return;
        }
        self.minimums
            .lock()
            .expect("timing critical sections only compare durations and access a standard map")
            .entry(case)
            .and_modify(|minimum| *minimum = (*minimum).min(elapsed))
            .or_insert(elapsed);
    }

    pub(super) fn minimum(&self, case: &Killer) -> Option<Duration> {
        self.minimums
            .lock()
            .expect("timing critical sections only compare durations and access a standard map")
            .get(case)
            .copied()
    }

    pub(super) fn budget(
        &self,
        binary: &TestBinary,
        case: &Killer,
        multiplier: Option<f64>,
        floor: Duration,
        ceiling: Option<Duration>,
    ) -> Option<Duration> {
        let whole = binary.uncapped_budget_for(multiplier, floor)?;
        let cap = |budget: Duration| ceiling.map_or(budget, |ceiling| budget.min(ceiling));
        let Some(minimum) = self.minimum(case) else {
            return Some(cap(whole));
        };
        // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "A zero baseline always satisfies minimum >= baseline because durations cannot be negative.")]
        if binary.baseline.is_zero() || minimum >= binary.baseline {
            return Some(cap(whole));
        }
        // The calibrated budget already contains the configured multiplier or its override.
        // If calibration hit the floor, the same floor also prevents shortening a case.
        let fraction = minimum.as_secs_f64() / binary.baseline.as_secs_f64();
        Some(cap(whole.mul_f64(fraction).max(floor).min(whole)))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::exec::sweep::staged::killer_for;
    use crate::exec::sweep::tests::ranked_binaries;

    #[test]
    fn only_passing_minimums_shorten_calibrated_case_budgets() {
        let timings = CaseTimings::default();
        let mut binary = ranked_binaries()[0].clone();
        binary.baseline = Duration::from_secs(10);
        binary.budget = Some(Duration::from_secs(30));
        let case = killer_for(&binary, "selected");
        let floor = Duration::from_millis(100);
        let budget = || timings.budget(&binary, &case, None, floor, None);
        assert_eq!(budget(), binary.budget);
        for verdict in [
            Verdict::Failed(Some("selected".into())),
            Verdict::TimedOut,
            Verdict::Stalled(None),
            Verdict::TestEnumerationFailed("failed".into()),
        ] {
            timings.observe(case.clone(), &verdict, Duration::from_nanos(1));
            assert_eq!(budget(), binary.budget);
        }
        for (elapsed, expected) in [(2, 6), (3, 6), (1, 3)] {
            timings.observe(case.clone(), &Verdict::Passed, Duration::from_secs(elapsed));
            assert_eq!(budget(), Some(Duration::from_secs(expected)));
        }
        timings.observe(case.clone(), &Verdict::Failed(None), Duration::ZERO);
        assert_eq!(budget(), Some(Duration::from_secs(3)));
        assert_eq!(timings.budget(&binary, &case, Some(4.0), floor, None), Some(Duration::from_secs(4)));
        assert_eq!(
            timings.budget(&binary, &case, None, Duration::from_secs(5), None),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            timings.budget(&binary, &case, None, Duration::from_mins(1), None),
            Some(Duration::from_secs(30))
        );
        binary.budget = None;
        assert_eq!(timings.budget(&binary, &case, Some(4.0), floor, None), None);
        binary.budget = Some(floor);
        assert_eq!(timings.budget(&binary, &case, None, floor, None), Some(floor));
        binary.baseline = Duration::ZERO;
        assert_eq!(timings.budget(&binary, &case, None, floor, None), Some(floor));
    }

    #[test]
    fn case_timings_do_not_mix_case_names_or_binary_identities() {
        let timings = CaseTimings::default();
        let binary = ranked_binaries()[0].clone();
        let case = killer_for(&binary, "selected");
        timings.observe(case.clone(), &Verdict::Passed, Duration::from_secs(1));
        let other_case = Killer {
            test: "other".into(),
            ..case.clone()
        };
        let other_target = Killer {
            target: "other".into(),
            ..case.clone()
        };
        let other_package = Killer {
            package: "other".into(),
            ..case
        };
        let mut other_kind = binary;
        other_kind.target_kind = "bench".into();
        for other in [other_case, other_target, other_package, killer_for(&other_kind, "selected")] {
            assert_eq!(timings.minimum(&other), None);
        }
    }

    #[test]
    fn cases_at_least_as_slow_as_the_baseline_keep_the_whole_budget_without_rescaling() {
        for elapsed in [Duration::from_secs(10), Duration::from_secs(11)] {
            let timings = CaseTimings::default();
            let mut binary = ranked_binaries()[0].clone();
            binary.baseline = Duration::from_secs(10);
            binary.budget = Some(Duration::MAX);
            let case = killer_for(&binary, "selected");
            timings.observe(case.clone(), &Verdict::Passed, elapsed);
            assert_eq!(
                timings.budget(&binary, &case, None, Duration::from_millis(100), None),
                Some(Duration::MAX)
            );
        }
    }

    #[test]
    fn ceiling_applies_after_named_test_fraction_of_uncapped_budget() {
        let timings = CaseTimings::default();
        let mut binary = ranked_binaries()[0].clone();
        binary.baseline = Duration::from_secs(100);
        binary.budget = Some(Duration::from_secs(5));
        let case = killer_for(&binary, "selected");
        timings.observe(case.clone(), &Verdict::Passed, Duration::from_secs(1));

        assert_eq!(
            timings.budget(&binary, &case, Some(1.5), Duration::from_millis(100), Some(Duration::from_secs(5))),
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn ceiling_applies_after_named_test_fraction_of_stored_uncapped_budget_without_override() {
        let timings = CaseTimings::default();
        let mut binary = ranked_binaries()[0].clone();
        binary.baseline = Duration::from_secs(100);
        binary.budget = Some(Duration::from_secs(5));
        binary.uncapped_budget = Some(Duration::from_secs(150));
        let case = killer_for(&binary, "selected");
        timings.observe(case.clone(), &Verdict::Passed, Duration::from_secs(1));

        assert_eq!(
            timings.budget(&binary, &case, None, Duration::from_millis(100), Some(Duration::from_secs(5))),
            Some(Duration::from_millis(1500))
        );
    }
}
