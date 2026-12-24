// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Fact Service retrieval and local aggregation for the frontend.

pub mod advisories;
pub(crate) mod codebase;
mod collector;
pub(crate) mod coverage;
mod crate_facts;
mod crate_ref;
mod crate_spec;
pub(crate) mod crates;
pub mod docs;
pub mod hosting;
mod progress;
mod provider_result;
mod repo_spec;

pub use collector::Collector;
pub use crate_facts::CrateFacts;
pub use crate_ref::CrateRef;
pub use crate_spec::CrateSpec;
#[cfg_attr(
    not(any(test, feature = "internals")),
    expect(unused_imports, reason = "CratesData remains part of the hidden crate-internal report contract")
)]
pub use crates::CratesData;
pub use hosting::BugLabelMatcher;
pub use progress::Progress;
pub use provider_result::ProviderResult;
pub use repo_spec::RepoSpec;
