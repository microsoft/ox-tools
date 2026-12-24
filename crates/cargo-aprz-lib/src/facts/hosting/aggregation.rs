// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Local aggregation of raw hosting records.

use jiff::{Timestamp, ToSpan};

use super::cached_repo::{CachedIssue, CachedRepo};
use super::{AgeStats, BugLabelMatcher, HostingData, TimeWindowStats};

const SECONDS_PER_DAY: f64 = 86400.0;
fn compute_age_stats(seconds_iter: impl Iterator<Item = f64>) -> AgeStats {
    let mut seconds: Vec<f64> = seconds_iter.filter(|&s| s.is_finite() && s >= 0.0).collect();

    compute_age_stats_from_vec(&mut seconds)
}

/// Compute age statistics from a pre-collected vector of durations in seconds.
/// Sorts the vector in place to compute percentiles.
#[expect(clippy::cast_precision_loss, reason = "acceptable for statistics")]
#[expect(clippy::cast_possible_truncation, reason = "acceptable for day conversion")]
#[expect(clippy::cast_sign_loss, reason = "values are filtered to be non-negative")]
fn compute_age_stats_from_vec(seconds: &mut [f64]) -> AgeStats {
    seconds.sort_by(|a, b| a.partial_cmp(b).expect("no NaN values should be present"));
    // #[gamma::skip(literal.int_decrement, tag = "equivalent", reason = "for nonempty input max(0) and max(1) agree; for empty input both 0/1 and NaN from 0/0 cast to the same zero-valued day statistics")]
    let sample_count = seconds.len().max(1) as f64;

    AgeStats {
        avg: (seconds.iter().sum::<f64>() / sample_count / SECONDS_PER_DAY) as u32,
        p50: (percentile(seconds, 50.0) / SECONDS_PER_DAY) as u32,
        p75: (percentile(seconds, 75.0) / SECONDS_PER_DAY) as u32,
        p90: (percentile(seconds, 90.0) / SECONDS_PER_DAY) as u32,
        p95: (percentile(seconds, 95.0) / SECONDS_PER_DAY) as u32,
    }
}

fn percentile(sorted_data: &[f64], percentile: f64) -> f64 {
    if sorted_data.is_empty() {
        return 0.0;
    }

    #[expect(clippy::cast_possible_truncation, reason = "index calculation")]
    #[expect(clippy::cast_sign_loss, reason = "value is clamped to non-negative range")]
    #[expect(clippy::cast_precision_loss, reason = "index fits in usize")]
    let idx = (percentile / 100.0 * (sorted_data.len() - 1) as f64)
        .round()
        .clamp(0.0, (sorted_data.len() - 1) as f64) as usize;
    sorted_data[idx]
}

/// Aggregates one family of issues (all issues, or the bug subset).
#[derive(Default)]
struct IssueFamilyAccumulator {
    open: u64,
    opened: TimeWindowStats,
    closed: TimeWindowStats,
    open_ages: Vec<f64>,
    closed_ages: AgeBuckets,
}

impl IssueFamilyAccumulator {
    #[expect(clippy::cast_precision_loss, reason = "acceptable for duration")]
    fn push(&mut self, issue: &CachedIssue, now: Timestamp, cutoffs: Cutoffs) {
        // #[gamma::skip(call_result.default, tag = "equivalent", reason = "increment_window returns unit and still updates every counter before unit is replaced with unit")]
        increment_window(&mut self.opened, issue.created_at, cutoffs);

        if let Some(closed_at) = issue.closed_at {
            // #[gamma::skip(call_result.default, tag = "equivalent", reason = "increment_window returns unit and still updates every counter before unit is replaced with unit")]
            increment_window(&mut self.closed, closed_at, cutoffs);

            // Age statistics partition issues by current state, so a reopened issue
            // contributes only to the open-age statistics.
            if !issue.is_open {
                self.closed_ages
                    .push((closed_at - issue.created_at).as_secs() as f64, closed_at, cutoffs);
            }
        }

        if issue.is_open {
            self.open += 1;
            self.open_ages.push((now - issue.created_at).as_secs() as f64);
        }
    }

    fn finish(self) -> IssueFamilyStats {
        let open_age = compute_age_stats(self.open_ages.into_iter());
        let (closed_age, closed_age_last_365_days, closed_age_last_180_days, closed_age_last_90_days) = self.closed_ages.finish();

        IssueFamilyStats {
            open: self.open,
            opened: self.opened,
            closed: self.closed,
            open_age,
            closed_age,
            closed_age_last_90_days,
            closed_age_last_180_days,
            closed_age_last_365_days,
        }
    }
}

/// Final statistics for one family of issues.
struct IssueFamilyStats {
    open: u64,
    opened: TimeWindowStats,
    closed: TimeWindowStats,
    open_age: AgeStats,
    closed_age: AgeStats,
    closed_age_last_90_days: AgeStats,
    closed_age_last_180_days: AgeStats,
    closed_age_last_365_days: AgeStats,
}

/// Aggregates pull request statistics.
#[derive(Default)]
struct PullRequestAccumulator {
    open: u64,
    opened: TimeWindowStats,
    merged: TimeWindowStats,
    closed: TimeWindowStats,
    open_ages: Vec<f64>,
    merged_ages: AgeBuckets,
}

impl PullRequestAccumulator {
    #[expect(clippy::cast_precision_loss, reason = "acceptable for duration")]
    fn push(&mut self, pull: &CachedIssue, now: Timestamp, cutoffs: Cutoffs) {
        // #[gamma::skip(call_result.default, tag = "equivalent", reason = "increment_window returns unit and still updates every counter before unit is replaced with unit")]
        increment_window(&mut self.opened, pull.created_at, cutoffs);

        if let Some(closed_at) = pull.closed_at {
            // #[gamma::skip(call_result.default, tag = "equivalent", reason = "increment_window returns unit and still updates every counter before unit is replaced with unit")]
            increment_window(&mut self.closed, closed_at, cutoffs);
        }

        if let Some(merged_at) = pull.merged_at {
            // #[gamma::skip(call_result.default, tag = "equivalent", reason = "increment_window returns unit and still updates every counter before unit is replaced with unit")]
            increment_window(&mut self.merged, merged_at, cutoffs);
            self.merged_ages
                .push((merged_at - pull.created_at).as_secs() as f64, merged_at, cutoffs);
        }

        if pull.is_open {
            self.open += 1;
            self.open_ages.push((now - pull.created_at).as_secs() as f64);
        }
    }

    fn finish(self) -> PullRequestStats {
        let open_age = compute_age_stats(self.open_ages.into_iter());
        let (merged_age, merged_age_last_365_days, merged_age_last_180_days, merged_age_last_90_days) = self.merged_ages.finish();

        PullRequestStats {
            open: self.open,
            opened: self.opened,
            merged: self.merged,
            closed: self.closed,
            open_age,
            merged_age,
            merged_age_last_90_days,
            merged_age_last_180_days,
            merged_age_last_365_days,
        }
    }
}

/// Final pull request statistics.
struct PullRequestStats {
    open: u64,
    opened: TimeWindowStats,
    merged: TimeWindowStats,
    closed: TimeWindowStats,
    open_age: AgeStats,
    merged_age: AgeStats,
    merged_age_last_90_days: AgeStats,
    merged_age_last_180_days: AgeStats,
    merged_age_last_365_days: AgeStats,
}

/// Time window cutoffs used when bucketing timestamps.
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_field_names,
    reason = "the shared prefix names the time unit, which each field needs"
)]
struct Cutoffs {
    days_90: Timestamp,
    days_180: Timestamp,
    days_365: Timestamp,
}

impl Cutoffs {
    fn new(now: Timestamp) -> Self {
        Self {
            days_90: now - (90 * 24).hours(),
            days_180: now - (180 * 24).hours(),
            days_365: now - (365 * 24).hours(),
        }
    }
}

/// Increment time window counters for a given timestamp.
fn increment_window(stats: &mut TimeWindowStats, ts: Timestamp, cutoffs: Cutoffs) {
    stats.total += 1;
    if ts >= cutoffs.days_365 {
        stats.last_365_days += 1;
        if ts >= cutoffs.days_180 {
            stats.last_180_days += 1;
            if ts >= cutoffs.days_90 {
                stats.last_90_days += 1;
            }
        }
    }
}

/// Accumulates ages into nested time-window buckets.
///
/// Since `90-day ⊂ 180-day ⊂ 365-day ⊂ all`, each item is pushed to every applicable bucket.
#[derive(Default)]
struct AgeBuckets {
    all: Vec<f64>,
    days_365: Vec<f64>,
    days_180: Vec<f64>,
    days_90: Vec<f64>,
}

impl AgeBuckets {
    fn push(&mut self, age_seconds: f64, event_at: Timestamp, cutoffs: Cutoffs) {
        if !age_seconds.is_finite() || age_seconds < 0.0 {
            return;
        }

        self.all.push(age_seconds);
        if event_at >= cutoffs.days_365 {
            self.days_365.push(age_seconds);
            if event_at >= cutoffs.days_180 {
                self.days_180.push(age_seconds);
                if event_at >= cutoffs.days_90 {
                    self.days_90.push(age_seconds);
                }
            }
        }
    }

    /// Returns age statistics for the all-time, 365-day, 180-day, and 90-day buckets.
    fn finish(mut self) -> (AgeStats, AgeStats, AgeStats, AgeStats) {
        (
            compute_age_stats_from_vec(&mut self.all),
            compute_age_stats_from_vec(&mut self.days_365),
            compute_age_stats_from_vec(&mut self.days_180),
            compute_age_stats_from_vec(&mut self.days_90),
        )
    }
}

/// Compute the full set of hosting metrics from raw cached repository data.
pub(super) fn compute_hosting_data_at(repo: &CachedRepo, bug_labels: &BugLabelMatcher, now: Timestamp) -> HostingData {
    aggregate_hosting_data_at(repo, bug_labels, now, || {})
}

fn aggregate_hosting_data_at<F>(repo: &CachedRepo, bug_labels: &BugLabelMatcher, now: Timestamp, mut visit_record: F) -> HostingData
where
    F: FnMut(),
{
    let cutoffs = Cutoffs::new(now);
    let mut issue_accumulator = IssueFamilyAccumulator::default();
    let mut bug_accumulator = IssueFamilyAccumulator::default();
    let mut pull_accumulator = PullRequestAccumulator::default();
    let mut issue_count = 0_u64;
    let mut labeled_issue_count = 0_u64;

    for record in &repo.issues {
        visit_record();
        if record.is_pr {
            pull_accumulator.push(record, now, cutoffs);
            continue;
        }

        issue_count += 1;
        labeled_issue_count += u64::from(!record.labels.is_empty());
        issue_accumulator.push(record, now, cutoffs);
        if record.is_bug(bug_labels) {
            bug_accumulator.push(record, now, cutoffs);
        }
    }

    let issue_stats = issue_accumulator.finish();
    let bug_stats = bug_accumulator.finish();
    let pr_stats = pull_accumulator.finish();
    let labeled_issue_ratio = labeled_issue_ratio(labeled_issue_count, issue_count);

    HostingData {
        stars: repo.stars,
        forks: repo.forks,
        subscribers: repo.subscribers,

        open_issues: issue_stats.open,
        open_issue_age: issue_stats.open_age,
        issues_opened: issue_stats.opened,
        issues_closed: issue_stats.closed,
        closed_issue_age: issue_stats.closed_age,
        closed_issue_age_last_90_days: issue_stats.closed_age_last_90_days,
        closed_issue_age_last_180_days: issue_stats.closed_age_last_180_days,
        closed_issue_age_last_365_days: issue_stats.closed_age_last_365_days,

        open_bugs: bug_stats.open,
        open_bug_age: bug_stats.open_age,
        bugs_opened: bug_stats.opened,
        bugs_closed: bug_stats.closed,
        closed_bug_age: bug_stats.closed_age,
        closed_bug_age_last_90_days: bug_stats.closed_age_last_90_days,
        closed_bug_age_last_180_days: bug_stats.closed_age_last_180_days,
        closed_bug_age_last_365_days: bug_stats.closed_age_last_365_days,
        labeled_issue_ratio,

        open_prs: pr_stats.open,
        open_pr_age: pr_stats.open_age,
        prs_opened: pr_stats.opened,
        prs_merged: pr_stats.merged,
        prs_closed: pr_stats.closed,
        merged_pr_age: pr_stats.merged_age,
        merged_pr_age_last_90_days: pr_stats.merged_age_last_90_days,
        merged_pr_age_last_180_days: pr_stats.merged_age_last_180_days,
        merged_pr_age_last_365_days: pr_stats.merged_age_last_365_days,
    }
}

/// Compute the share of issues carrying at least one label, as a percentage (0-100).
#[expect(clippy::cast_precision_loss, reason = "issue counts are far below f64 precision limits")]
#[expect(clippy::cast_possible_truncation, reason = "value is clamped to 0-100")]
#[expect(clippy::cast_sign_loss, reason = "value is non-negative")]
fn labeled_issue_ratio(labeled: u64, issue_count: u64) -> u32 {
    // #[gamma::skip(literal.int_decrement, tag = "equivalent", reason = "with no issues labeled is also zero, so 0/1 and NaN from 0/0 both cast to zero; nonempty denominators are unchanged")]
    ((labeled as f64 / issue_count.max(1) as f64) * 100.0).round().clamp(0.0, 100.0) as u32
}
