// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_aprz_protocol::HostingPayload;
use jiff::Timestamp;

use super::aggregation::compute_hosting_data_at;
use super::cached_repo::{CachedIssue, CachedRepo};
use super::{BugLabelMatcher, HostingData};
use crate::Result;

/// Converts raw protocol records into local metrics using the caller's current time.
#[cfg(feature = "internals")]
pub fn hosting_data_from_payload(payload: &HostingPayload, bug_labels: &BugLabelMatcher) -> Result<HostingData> {
    hosting_data_from_payload_at(payload, bug_labels, Timestamp::now())
}

/// Converts raw protocol records with an explicit clock for deterministic callers.
pub fn hosting_data_from_payload_at(payload: &HostingPayload, bug_labels: &BugLabelMatcher, now: Timestamp) -> Result<HostingData> {
    let mut records = Vec::with_capacity(payload.issues.len() + payload.pull_requests.len());

    for issue in &payload.issues {
        let labels = issue
            .l
            .iter()
            .map(|&index| {
                payload
                    .label_table
                    .get(index)
                    .cloned()
                    .ok_or_else(|| ohno::app_err!("hosting payload label index {index} is out of range"))
            })
            .collect::<Result<Vec<_>>>()?;
        records.push(CachedIssue {
            created_at: timestamp(issue.c, "issue created_at")?,
            closed_at: optional_timestamp(issue.x, "issue closed_at")?,
            is_open: issue.o,
            is_pr: false,
            merged_at: None,
            labels,
        });
    }

    for pull_request in &payload.pull_requests {
        records.push(CachedIssue {
            created_at: timestamp(pull_request.c, "pull request created_at")?,
            closed_at: optional_timestamp(pull_request.x, "pull request closed_at")?,
            is_open: pull_request.o,
            is_pr: true,
            merged_at: optional_timestamp(pull_request.m, "pull request merged_at")?,
            labels: Vec::new(),
        });
    }

    let cached = CachedRepo {
        stars: payload.stars,
        forks: payload.forks,
        subscribers: payload.subscribers,
        issues: records,
    };
    Ok(compute_hosting_data_at(&cached, bug_labels, now))
}

fn timestamp(value: i64, field: &str) -> Result<Timestamp> {
    Timestamp::from_second(value).map_err(|cause| ohno::app_err!("hosting payload {field} is out of range: {cause}"))
}

fn optional_timestamp(value: Option<i64>, field: &str) -> Result<Option<Timestamp>> {
    value.map(|value| timestamp(value, field)).transpose()
}
