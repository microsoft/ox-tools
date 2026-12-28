// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The `mutation-testing-elements` report schema.
//!
//! This is the interchange format the Stryker report viewers consume, and emitting it is what
//! gives cargo-gamma a report UI, an Azure DevOps extension and a GitHub integration without
//! writing any of them. The schema is a published artifact of another project, so the mapping is
//! spelled out here rather than left implicit: drift is silent and shows up as a blank page in
//! someone's browser rather than as a failing build.

mod digest;
mod publication;
mod report;

#[cfg(feature = "internals")]
#[doc(hidden)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod native_test_util {
    pub fn remove_if_unchanged_locked(destination: &camino::Utf8Path, path: &camino::Utf8Path, expected: &str) -> crate::Result<()> {
        super::publication::remove_if_unchanged_locked(destination, path, expected).map(|_| ())
    }
}

pub(crate) use digest::surviving_mutants;
#[doc(inline)]
pub use digest::{Digest, FileDigest, FrameworkDigest, MutantDigest, settled_mutants};
pub(crate) use publication::{
    Publication, remove_if_unchanged, remove_if_unchanged_locked, write_if_unchanged, write_if_unchanged_locked, write_streamed,
};
#[cfg(test)]
pub(crate) use publication::{before_next_publication, fail_next_directory_sync, next_scratch_path};
#[doc(inline)]
pub use publication::{publish, write};
#[doc(inline)]
pub use report::{
    FileResult, Framework, Location, MergeProvenance, MutantResult, Position, Report, RunInfo, ShardInfo, SourceProvenance, Thresholds,
    VerdictProvenance, build, to_json, write_json,
};
pub(crate) use report::{build_from, is_flaky_status, is_not_built_status, supported_schema_version, validate_schema};
