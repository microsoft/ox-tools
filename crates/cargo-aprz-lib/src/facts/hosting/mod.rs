// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod age_stats;
mod aggregation;
mod bug_labels;
mod cached_repo;
mod hosting_data;
mod protocol_adapter;
mod time_window_stats;

pub use age_stats::AgeStats;
pub use bug_labels::BugLabelMatcher;
pub use hosting_data::HostingData;
#[cfg(not(feature = "internals"))]
pub(crate) use protocol_adapter::hosting_data_from_payload_at;
#[cfg(feature = "internals")]
pub use protocol_adapter::{hosting_data_from_payload, hosting_data_from_payload_at};
pub use time_window_stats::TimeWindowStats;
