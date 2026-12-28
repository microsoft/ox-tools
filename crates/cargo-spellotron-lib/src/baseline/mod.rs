// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Baseline filtering: suppress findings that already appeared in a prior run.
//!
//! A baseline is a snapshot of known findings against which new results are compared, so that a
//! project adopting the checker can focus on new regressions without being overwhelmed by the
//! existing backlog.

#[expect(
    clippy::module_inception,
    reason = "the file holds the module's eponymous significant type, `Baseline`, per the one-type-per-file convention"
)]
mod baseline;
mod entry;
mod exclude;
mod recorder;
#[cfg(test)]
mod tests;

pub use baseline::Baseline;
pub(crate) use exclude::exclude;
pub use recorder::Recorder;

/// The file a baseline is written to and looked for when nobody says otherwise.
pub const FILE_NAME: &str = "spellotron-baseline.txt";
