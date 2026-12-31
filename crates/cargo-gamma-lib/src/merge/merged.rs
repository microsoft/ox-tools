// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What a merge concluded: the merged report plus the numbers that make it trustworthy.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

use crate::elements::Report;

/// The largest rotation a merge will account for.
///
/// A shard count arrives from a report, which is a file a merge did not necessarily write, and the
/// only thing it is used for is counting up to. Nothing anyone runs is within two orders of
/// magnitude of this — a shard is a CI job, and the job matrices that schedule them cap in the low
/// hundreds — so the bound constrains no plausible rotation. It exists because the alternative to
/// bounding it is trusting it: at `u32::MAX` the enumeration below would ask for sixteen gigabytes
/// before anything could report why.
///
/// [`read`](super::read) refuses a report that claims more than this, which is what makes the
/// figure a diagnostic rather than a silent truncation, and is why the cap in
/// [`Merged::missing_shards`] is unreachable through the command.
pub(crate) const MAX_SHARDS: u32 = 65_536;

/// What a merge concluded.
#[derive(Default)]
pub struct Merged {
    /// The merged report, ready to render when every filtered verdict has a compatible presentation.
    pub report: Option<Report>,

    /// Mutants with a verdict inside the freshness window.
    pub fresh: usize,

    /// Mutants whose most recent verdict predates the window.
    pub stale: usize,

    /// Whether freshness could not be classified because this machine's clock was unreadable.
    pub freshness_unavailable: bool,

    /// Mutants seen in a report but never actually run.
    pub never_tested: usize,

    /// Current flaky verdicts, rendered with their identity and recorded evidence.
    pub flaky: Vec<String>,

    /// Distinct shard indices seen.
    pub shards_seen: BTreeSet<u32>,

    /// The largest shard count among the compatible identity schemes.
    pub shard_count: Option<u32>,

    /// Inputs whose shard count or effective weights differ from the reference partition.
    ///
    /// For example, `[3, 1]` and `[1, 3]` both describe two shards but assign different
    /// populations, so pooling their indices cannot establish rotation coverage.
    pub inconsistent: Vec<String>,

    /// Inputs excluded because they use a different mutant-identity scheme.
    pub identity_incompatible: Vec<String>,

    /// Mutants detected by a failing test assertion.
    pub detected: usize,

    /// Valid mutants, the denominator of the score.
    pub valid: usize,

    /// Presentable verdicts the merge cannot grade, such as not-built mutants and runtime errors.
    /// Pending and flaky verdicts are tracked separately.
    pub ungradeable: usize,

    /// Verdicts dropped because the code they were formed against no longer exists.
    ///
    /// A mutant's identity is content-addressed, so editing the code it was generated from gives
    /// the replacement a different id. Without this, the old id stays in the denominator forever:
    /// a survivor that has since been fixed keeps depressing the score, and a caught mutant keeps
    /// crediting code that has changed. Reported rather than silently applied, because a large
    /// number here means the inputs span commits that are further apart than the reader thinks.
    pub withdrawn: usize,

    /// Files whose withdrawals could not be checked because no input supplied a complete population.
    ///
    /// Sharded, filtered, legacy, and previously merged reports can describe incomplete populations, so their
    /// silence about an id says nothing about whether that code still exists.
    pub unchecked: usize,

    /// Omitted verdict counts by file, when their presentations do not fit the selected source.
    pub(crate) incompatible_files: BTreeMap<String, usize>,

    /// Filtered verdicts without a compatible presentation, which would be lost by staging.
    pub unpresentable_filtered: usize,
}

impl fmt::Debug for Merged {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(core::any::type_name::<Self>())
            .field("report_present", &self.report.is_some())
            .field("fresh", &self.fresh)
            .field("stale", &self.stale)
            .field("freshness_unavailable", &self.freshness_unavailable)
            .field("never_tested", &self.never_tested)
            .field("flaky", &self.flaky.len())
            .field("shards_seen", &self.shards_seen.len())
            .field("shard_count", &self.shard_count)
            .field("inconsistent", &self.inconsistent.len())
            .field("identity_incompatible", &self.identity_incompatible.len())
            .field("detected", &self.detected)
            .field("valid", &self.valid)
            .field("ungradeable", &self.ungradeable)
            .field("withdrawn", &self.withdrawn)
            .field("unchecked", &self.unchecked)
            .field("incompatible", &self.incompatible())
            .field("incompatible_files", &self.incompatible_files.len())
            .field("unpresentable_filtered", &self.unpresentable_filtered)
            .finish_non_exhaustive()
    }
}

impl Merged {
    pub(crate) fn incompatible(&self) -> usize {
        self.incompatible_files.values().sum()
    }

    /// The merged mutation score, as a percentage.
    ///
    /// Answers 100% for an empty population rather than dividing by zero, which is the only sensible
    /// thing to print — a merge that caught everything it tested did catch everything it tested —
    /// and matches what [`Summary::score`](crate::model::Summary::score) prints for the same case,
    /// so the `run` and `merge` sides never disagree on what nothing scores. The caller is expected
    /// to report the count beside it so a perfect score over nothing is visibly nothing, and to gate
    /// through [`Self::scored`] rather than this value.
    #[must_use]
    pub fn score(&self) -> f64 {
        if self.valid == 0 {
            return 100.0;
        }

        #[expect(clippy::cast_precision_loss, reason = "mutant counts are far below the f64 integer limit")]
        let ratio = self.detected as f64 / self.valid as f64;

        ratio * 100.0
    }

    /// The merged mutation score, or `None` when nothing was scored.
    ///
    /// [`Self::score`] answers 100% for an empty population, which is the right thing to print but
    /// not sufficient to determine whether a threshold ran. This mirrors
    /// [`Summary::scored`](crate::model::Summary::scored).
    #[must_use]
    pub fn scored(&self) -> Option<f64> {
        (self.valid > 0 && self.unpresentable_filtered == 0).then(|| self.score())
    }

    /// Identifies an empty or deliberately excluded-only retained population with no unresolved evidence.
    ///
    /// This does not certify shard completeness or apply any configured thresholds.
    #[must_use]
    pub fn has_vacuous_gate_population(&self) -> bool {
        self.valid == 0 && self.unpresentable_filtered == 0 && self.never_tested == 0 && self.flaky.is_empty() && self.ungradeable == 0
    }

    /// How much of the rotation the inputs covered, as a percentage.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        let Some(count) = self.shard_count.filter(|count| *count > 0) else {
            return 100.0;
        };

        #[expect(clippy::cast_precision_loss, reason = "shard counts are small")]
        let ratio = self.shards_seen.len() as f64 / f64::from(count);

        ratio * 100.0
    }

    /// The shard indices the rotation has not covered.
    ///
    /// At most [`MAX_SHARDS`] of them, and the enumeration stops as soon as it has that many rather
    /// than walking the whole count first. A `Merged` built by the read path can never reach the
    /// cap, because a report claiming a larger rotation is refused where it is read; one built by
    /// hand from a count it did not check would otherwise turn that count into an allocation of the
    /// same size.
    #[must_use]
    pub fn missing_shards(&self) -> Vec<u32> {
        self.shard_count
            .map(|count| {
                (0..count)
                    .filter(|index| !self.shards_seen.contains(index))
                    .take(MAX_SHARDS as usize)
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::fixtures;
    use crate::fixtures::{mutant_result_at as mutant, report_with as report};

    #[test]
    fn survivor_rotation_zero_one_and_missing_first_shard_have_distinct_coverage() {
        for (count, seen, expected, missing) in [
            (None, Vec::new(), 100.0, Vec::new()),
            (Some(0), Vec::new(), 100.0, Vec::new()),
            (Some(1), Vec::new(), 0.0, vec![0]),
            (Some(1), vec![0], 100.0, Vec::new()),
            (Some(4), vec![1, 3], 50.0, vec![0, 2]),
        ] {
            let merged = Merged {
                shard_count: count,
                shards_seen: seen.into_iter().collect(),
                ..Merged::default()
            };
            assert!((merged.coverage() - expected).abs() < f64::EPSILON);
            assert_eq!(merged.missing_shards(), missing);
        }
    }

    #[test]
    fn rotation_coverage_reports_the_shards_that_were_missed() {
        let merged = super::super::merge(
            &[
                (
                    "a".to_owned(),
                    fixtures::report_with(Some((0, 4)), 100, vec![fixtures::mutant_result_at("aaa", 1, "Killed")]),
                ),
                (
                    "b".to_owned(),
                    fixtures::report_with(Some((2, 4)), 200, vec![fixtures::mutant_result_at("bbb", 2, "Killed")]),
                ),
            ],
            300,
            None,
        );

        assert_eq!(merged.shards_seen.len(), 2);
        assert_eq!(merged.missing_shards(), vec![1, 3]);
        assert!((merged.coverage() - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn unsharded_reports_merge_and_report_full_coverage() {
        // The parallel-CI case degenerates to this when nobody passed a shard flag.
        let merged = super::super::merge(&[("a".to_owned(), report(None, 100, vec![mutant("aaa", 1, "Killed")]))], 200, None);

        assert!(merged.shards_seen.is_empty());
        assert!((merged.coverage() - 100.0).abs() < f64::EPSILON);
        assert_eq!(merged.missing_shards().len(), 0);
    }

    /// A count no read path would have accepted still costs a bounded amount to report on.
    ///
    /// The read path refuses this document, so the only way here is a `Merged` assembled by hand —
    /// and the enumeration has to stay cheap on that path too, because "cheap" is the whole
    /// property: at `u32::MAX` the unbounded version allocates sixteen gigabytes, and a test that
    /// only checked the length would have to survive the allocation first.
    #[test]
    fn an_unchecked_shard_count_is_reported_up_to_the_bound_and_no_further() {
        let merged = Merged {
            shard_count: Some(u32::MAX),
            shards_seen: BTreeSet::from([0, 2]),
            ..Merged::default()
        };

        let missing = merged.missing_shards();

        assert_eq!(missing.len(), MAX_SHARDS as usize);

        // The ones actually seen are still excluded, so the cap truncates the list rather than
        // replacing it with the first N indices.
        assert_eq!(missing[0], 1);
        assert_eq!(missing[1], 3);
    }

    /// The bound is not a limit on how anyone shards: every index of the largest supported rotation
    /// is still enumerated.
    #[test]
    fn a_rotation_at_the_bound_still_reports_every_missing_shard() {
        let merged = Merged {
            shard_count: Some(MAX_SHARDS),
            shards_seen: BTreeSet::from([0]),
            ..Merged::default()
        };

        assert_eq!(merged.missing_shards().len(), MAX_SHARDS as usize - 1);
    }
}
