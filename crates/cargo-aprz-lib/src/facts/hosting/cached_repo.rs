// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Raw hosting records used for caller-local issue classification.

use jiff::Timestamp;

use super::bug_labels::BugLabelMatcher;

/// A compact issue or pull request record before metric aggregation.
#[derive(Debug, Clone)]
pub struct CachedIssue {
    pub created_at: Timestamp,
    pub closed_at: Option<Timestamp>,
    pub is_open: bool,
    pub is_pr: bool,
    pub merged_at: Option<Timestamp>,
    pub labels: Vec<String>,
}

impl CachedIssue {
    /// Returns whether any configured pattern classifies this issue as a bug.
    #[must_use]
    pub fn is_bug(&self, bug_labels: &BugLabelMatcher) -> bool {
        self.labels.iter().any(|label| bug_labels.is_match(label))
    }
}

/// Raw repository facts converted from one hosting response.
#[derive(Debug, Clone)]
pub struct CachedRepo {
    pub stars: u64,
    pub forks: u64,
    pub subscribers: u64,
    pub issues: Vec<CachedIssue>,
}
