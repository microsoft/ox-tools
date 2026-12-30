// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Preserve the original campaign selection when reporting a resumed run.

use core::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Partition, RunArgs, RunInfo};

/// Records what `merge` needs to know about this run.
///
/// The shard identity travels in the report rather than in the filename, because a filename is a
/// convention and this has to survive being copied into an artifact bucket by someone who does not
/// know the convention.
pub(super) fn run_info_at(args: &RunArgs, partition: Option<Partition<'_>>, now: SystemTime) -> RunInfo {
    RunInfo {
        tests: None,
        started_at: seconds_since_epoch(now),
        mutant_id_version: Some(crate::model::MUTANT_ID_VERSION),
        merged: false,
        population_complete: args.select.in_diff.is_none()
            && args.select.mutators.is_none()
            && partition.is_none()
            && args.select.name_patterns.is_empty()
            && args.mutants.is_empty()
            && !args.only_survivors,
        name_filtered: !args.select.name_patterns.is_empty(),
        shard: partition.map(Partition::into_info),
        // Filled in by `build` from the plan it is given, so that it cannot disagree with the
        // mutants in the same report.
        not_built: None,
        dropped_test_packages: Vec::new(),
        merge_provenance: None,
    }
}

pub(super) fn report_info(retained: &RunInfo, tests: Option<usize>, dropped: &[String]) -> RunInfo {
    let mut info = retained.clone();
    info.tests = tests;
    info.dropped_test_packages = dropped.to_vec();
    info
}

pub(super) fn resumed_report_info(retained: Option<&RunInfo>) -> RunInfo {
    retained.cloned().unwrap_or_else(|| RunInfo {
        started_at: 0,
        mutant_id_version: Some(crate::model::MUTANT_ID_VERSION),
        merged: true,
        population_complete: false,
        name_filtered: false,
        shard: None,
        tests: None,
        not_built: None,
        dropped_test_packages: Vec::new(),
        merge_provenance: None,
    })
}

pub(super) fn seconds_since_epoch(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(Duration::ZERO.as_secs(), |since| since.as_secs())
}
