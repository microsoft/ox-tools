// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![doc(hidden)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

//! Platform calls that [`cargo-gamma`](https://crates.io/crates/cargo-gamma) cannot make safely
//! are concentrated behind an interface that is safe to call. This crate is an implementation
//! detail of the tool; you should never need to depend on it directly.
//!
//! Two things the tool does have no safe expression in `std`: killing a whole process subtree (a
//! process group on Unix, a job object on Windows) and bounding what that subtree allocates (a
//! cgroup leaf on Linux, the same job object on Windows, physical-footprint readings on macOS).
//! Neither is a case of reaching for `unsafe` to go faster — there is no safe version to prefer.
//!
//! Concentrating those calls here is what lets every other crate in the workspace carry
//! `#![forbid(unsafe_code)]`, which turns "we reviewed the unsafe code" into a property the
//! compiler checks on every build. `cargo-gamma-rt` is the one exception, and only because it is
//! injected into the dependency graph of the crate under test and so can depend on nothing at
//! all.
//!
//! Policy does not live here. What a memory ceiling *should* be is arithmetic on a baseline
//! measurement, and it stays in `cargo-gamma-lib` where it can be tested without a kernel. This
//! crate answers "what can the platform do, and do it"; its caller answers "what should we ask
//! for".

#[cfg(target_os = "linux")]
pub mod cgroup;
#[cfg(target_os = "macos")]
pub mod footprint;
#[cfg(unix)]
pub mod group;
#[cfg(unix)]
pub mod identity;
#[cfg(unix)]
pub mod interrupt;
#[cfg(windows)]
pub mod job;

#[cfg(all(windows, test))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod native_faults;
mod platform_error;
#[cfg(target_os = "linux")]
pub mod process;
mod situation;
mod support;

#[doc(inline)]
pub use platform_error::PlatformError;
#[doc(inline)]
pub use situation::Situation;
#[doc(inline)]
pub use support::support;

/// Deterministic concurrency models selected by the dedicated Loom test target.
#[cfg(loom)]
#[doc(hidden)]
pub mod loom_models {
    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    pub use crate::cgroup::loom_models::{
        a_reaper_claim_handed_back_can_be_taken_again, concurrent_leaf_creations_never_share_a_name, only_one_caller_ever_starts_the_reaper,
    };
    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    pub use crate::interrupt::loom_models::{
        a_cleanup_window_never_strands_a_stopped_process, extracted_cgroup_writes_finish_before_descriptor_close_and_reuse,
    };
    #[cfg(unix)]
    #[doc(hidden)]
    pub use crate::interrupt::loom_models::{
        a_spawn_window_never_leaves_an_unwatched_child, a_terminal_signal_always_has_a_reraise_owner,
        claim_versus_sweep_never_orphans_the_claimed_group, extracted_kills_finish_before_release_reap_and_reuse,
        only_the_final_cleanup_owner_can_take_fatal_responsibility,
    };
}

/// There are no Unix signal-registry models on non-Unix targets.
#[cfg(all(loom, not(unix)))]
#[doc(hidden)]
pub const fn run_loom_models() {}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod unwind_contracts {
    use core::panic::{RefUnwindSafe, UnwindSafe};

    use crate::Situation;
    #[cfg(target_os = "linux")]
    use crate::cgroup::Cgroup;

    fn assert_unwind_safe<T: UnwindSafe + RefUnwindSafe>() {}

    #[test]
    fn public_value_types_are_unwind_safe() {
        assert_unwind_safe::<Situation>();

        #[cfg(target_os = "linux")]
        assert_unwind_safe::<Cgroup>();
    }
}
