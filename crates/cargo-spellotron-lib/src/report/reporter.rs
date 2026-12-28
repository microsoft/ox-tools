// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The interface every presentation implements.

use std::io;

use camino::Utf8Path;

use super::{FileFindings, Summary};
use crate::host::Host;

/// How a run's findings are presented.
///
/// Files are reported one at a time as they are checked rather than collected and printed at the
/// end, so that a long run says something early. The formats that need to buffer — JSON, which has
/// to close its array — buffer for themselves rather than making every format pay for it.
pub trait Reporter {
    /// Presents the findings for one file.
    ///
    /// # Errors
    ///
    /// Fails if the host's output stream does.
    fn file(&mut self, host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()>;

    /// Presents a file that could not be read or checked.
    ///
    /// # Errors
    ///
    /// Fails if the host's output stream does.
    fn failure(&mut self, host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()>;

    /// Closes the report.
    ///
    /// # Errors
    ///
    /// Fails if the host's output stream does.
    fn finish(&mut self, host: &mut dyn Host, summary: Summary) -> io::Result<()>;
}
