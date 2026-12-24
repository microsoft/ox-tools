// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_aprz_protocol::AdvisoryCountsPayload;
use serde::{Deserialize, Serialize};

/// Advisory counts for vulnerabilities and warnings.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[expect(clippy::struct_field_names, reason = "all fields represent counts, suffix improves clarity")]
pub struct AdvisoryCounts {
    pub low_vulnerability_count: u64,
    pub medium_vulnerability_count: u64,
    pub high_vulnerability_count: u64,
    pub critical_vulnerability_count: u64,

    pub notice_warning_count: u64,
    pub unmaintained_warning_count: u64,
    pub unsound_warning_count: u64,
    pub yanked_warning_count: u64,
}

/// Security advisory data for a crate.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdvisoryData {
    /// Advisory counts for the specific version being queried.
    pub per_version: AdvisoryCounts,

    /// Advisory counts across all versions of the crate (historical).
    pub total: AdvisoryCounts,
}

impl From<AdvisoryCountsPayload> for AdvisoryCounts {
    fn from(value: AdvisoryCountsPayload) -> Self {
        Self {
            low_vulnerability_count: value.low_vulnerability_count,
            medium_vulnerability_count: value.medium_vulnerability_count,
            high_vulnerability_count: value.high_vulnerability_count,
            critical_vulnerability_count: value.critical_vulnerability_count,
            notice_warning_count: value.notice_warning_count,
            unmaintained_warning_count: value.unmaintained_warning_count,
            unsound_warning_count: value.unsound_warning_count,
            yanked_warning_count: value.yanked_warning_count,
        }
    }
}
