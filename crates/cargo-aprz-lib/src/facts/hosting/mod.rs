// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod age_stats;
mod bug_labels;
mod cached_repo;
mod client;
mod hosting_data;
#[cfg(feature = "internals")]
mod protocol_adapter;
mod provider;
mod time_window_stats;

pub use age_stats::AgeStats;
pub use bug_labels::BugLabelMatcher;
pub use hosting_data::HostingData;
#[cfg(feature = "internals")]
pub use protocol_adapter::{hosting_data_from_payload, hosting_data_from_payload_at};
pub use provider::Provider;
pub use time_window_stats::TimeWindowStats;
