// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Turning findings into something to look at.

pub mod diff;

mod finding;
mod format;
mod github;
mod json;
mod junit;
mod location;
mod reporter;
mod sanitize;
mod sarif;
mod spool;
mod summary;
mod text;
mod uri;

pub(crate) use finding::DomainFinding;
pub use finding::{Failure, FileFindings, Finding, FindingReason};
pub use format::Format;
pub use github::GitHubReporter;
pub use json::JsonReporter;
pub use junit::JUnitReporter;
pub use location::{LineIndex, Location};
pub use reporter::Reporter;
pub use sarif::SarifReporter;
pub use summary::Summary;
pub use text::TextReporter;
