// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Building the mutant schema once and running the test suite against each mutant.
//!
//! A run copies the workspace to a scratch tree, instruments every mutated file, builds the test
//! binaries once, measures a baseline with no mutant active, then runs the suite once per mutant
//! with `GAMMA_ACTIVE` naming the one that is live. Every test process, baseline included, gets
//! `CARGO_GAMMA=1` so a suite that drives cargo itself can opt out of a nested build.
//!
//! Mutants that cannot compile — replacing a return value with `Default::default()` when the type
//! is not `Default`, for instance — are attributed back to the guards that caused them, withdrawn,
//! and the build is retried; a handful of rollback rounds converges.

mod baseline;
mod build;
mod cargo_options;
mod config;
mod copy;
mod events;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod faults;
mod harness_filters;
mod incremental_mode;
mod killers;
mod loader;
mod manifest;
// Exposed to integration tests, which need to ask whether this host can bound memory at all before
// they can say what a run should have done. See `declare_modules!` in `lib.rs` for the convention.
mod measure;
#[cfg(feature = "internals")]
pub mod memory;
#[cfg(not(feature = "internals"))]
mod memory;
mod nextest;
mod process_output;
mod progress;
mod proof_context;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "Only the injected relaunch policy tests run on non-Linux hosts, not the native launch adapters."
    )
)]
pub(crate) mod relaunch;
pub(crate) mod resources;
mod rustc_replay;
mod rustc_wrapper;
mod session;
mod stall;
mod sweep;
mod sync;
mod test_binary;
mod test_environment;
mod test_listing;
mod testing_state;
mod verdict;
mod workspace;

#[cfg(feature = "internals")]
#[doc(hidden)]
pub use build::native_test_util as build_test_util;
#[doc(inline)]
pub use build::{OrderingHints, PackageWithdrawal, Round, Withdrawal};
#[doc(inline)]
pub use cargo_options::{BuildLimits, CargoOptions, DEFAULT_ROLLBACK_ROUNDS};
#[doc(inline)]
pub use config::Config;
pub(crate) use config::{available_parallelism, resolve_jobs};
#[doc(inline)]
pub use events::Events;
#[doc(hidden)]
pub use events::SelectionAttempt;
pub(crate) use events::{SelectionResult, SelectionTier};
#[doc(inline)]
pub use incremental_mode::IncrementalMode;
pub(crate) use killers::Killers;
#[doc(inline)]
pub use loader::UNDER_GAMMA_VAR;
pub(crate) use manifest::RUNTIME_CRATE;
#[doc(inline)]
pub use measure::{Built, Measured, Oracle, measure, run};
pub(crate) use measure::{FailedMeasurement, resume_testing, run_with_locks};
#[doc(inline)]
pub use memory::{DEFAULT_HEADROOM, DEFAULT_MULTIPLIER, Demand, MemoryControl, MemoryPolicy};
// Named for its subject at this level, where `support` alone would say nothing about what is
// supported. The module itself is private unless the `internals` feature exposes it.
pub(crate) use memory::{implied_memory_control, support as memory_support};
#[doc(inline)]
pub use resources::ResourceLimit;
#[doc(hidden)]
pub use rustc_wrapper::run_if_requested as run_rustc_wrapper_if_requested;
#[doc(inline)]
pub use session::{AttemptCost, InitialHints, PackageSweepCost, Phases, Session, SweepAccounting, SweepCost};
#[cfg(feature = "internals")]
#[doc(hidden)]
pub use sweep::run_scheduler_native_smoke;
#[cfg(all(test, windows))]
pub(crate) use sync::native_test_util::junction_for_test;
#[doc(inline)]
pub use test_binary::TestBinary;
pub(crate) use testing_state::{RecordPreparation, TestingState, finish_testing_record, invalidate_testing, partial_testing_record};
#[doc(inline)]
pub use verdict::READERS;
#[cfg(loom)]
pub(crate) use verdict::run_loom_models;
#[cfg(any(test, feature = "internals"))]
pub(crate) use workspace::production_campaign_base;
pub(crate) use workspace::{
    TestingResumeIo, campaign_base_from_state, claim_cache, claim_campaign_state, claim_campaign_state_for, claim_hints_destination,
    claim_testing_state, claim_workspace, locate_testing_state, remember_campaign_base, same_existing_path,
};
#[doc(inline)]
pub use workspace::{Workspace, campaign_base, clean_cache, footprint, gamma_base, scratch_tree};
#[cfg(any(test, feature = "internals"))]
pub(crate) use workspace::{absolute as absolute_test_path, cache_lock_identity};
#[cfg(test)]
pub(crate) use workspace::{create_private_dir_all_for_test, mark_cache_owned_for_test};

#[cfg(feature = "internals")]
#[doc(hidden)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod native_storage_test_util;

#[cfg(feature = "internals")]
#[doc(hidden)]
pub use sync::native_test_util as sync_test_util;
