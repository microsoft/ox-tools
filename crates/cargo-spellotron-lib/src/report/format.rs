// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Which presentation a run uses.

use camino::Utf8Path;

use super::{GitHubReporter, JUnitReporter, JsonReporter, Reporter, SarifReporter, TextReporter};

/// The presentation to use for a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Format {
    /// For a person: a snippet of the offending line with the word underlined.
    #[default]
    Text,

    /// For a program: one JSON document describing the whole run.
    Json,

    /// For a code scanning service: one SARIF 2.1.0 log describing the whole run.
    Sarif,

    /// For a CI test-report viewer: one `JUnit` XML document describing the whole run.
    Junit,

    /// For GitHub Actions: one workflow annotation per finding.
    GitHub,
}

impl Format {
    /// Builds the reporter for this format.
    ///
    /// `root` is the directory the formats that name files for someone else — SARIF, `JUnit`, and the
    /// annotations — express their paths relative to. A finding carries the path the run reached
    /// it by, which is absolute, and a service reading the report has only the repository.
    #[must_use]
    pub(crate) fn reporter(self, root: &Utf8Path) -> Box<dyn Reporter> {
        match self {
            Self::Text => Box::new(TextReporter::new()),
            Self::Json => Box::new(JsonReporter::new()),
            Self::Sarif => Box::new(SarifReporter::new(root.to_owned())),
            Self::Junit => Box::new(JUnitReporter::new(root.to_owned())),
            Self::GitHub => Box::new(GitHubReporter::new(root.to_owned())),
        }
    }
}
