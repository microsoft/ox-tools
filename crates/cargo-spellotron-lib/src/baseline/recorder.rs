// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;
use std::io;

use camino::{Utf8Path, Utf8PathBuf};

use super::entry::Entry;
use crate::host::Host;
use crate::profile::relative_to;
use crate::report::{FileFindings, Reporter, Summary};
use crate::sanitize::present;

/// A reporter that writes a baseline file instead of a report.
///
/// Recording through the reporter rather than through a second walk of the tree is what guarantees
/// that a baseline describes exactly what a check would have said. Two traversals would be two
/// chances to disagree about which files are looked at and which settings apply to them, and a
/// baseline that disagrees with the checker withdraws the wrong findings.
#[derive(Debug)]
pub struct Recorder {
    root: Utf8PathBuf,
    entries: Vec<Entry>,

    /// Files that could not be read, which are not findings and must not be silently frozen.
    failures: Vec<String>,
}

impl Recorder {
    /// A recorder that names files relative to `root`.
    #[must_use]
    pub const fn new(root: Utf8PathBuf) -> Self {
        Self {
            root,
            entries: Vec::new(),
            failures: Vec::new(),
        }
    }

    /// How many findings were recorded.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing was recorded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The files that could not be read during the run.
    #[must_use]
    pub(crate) fn failures(&self) -> &[String] {
        &self.failures
    }

    /// The text of the baseline file.
    ///
    /// Sorted, one entry per line, path first, so that the file diffs cleanly and a reviewer can
    /// see what a change to it means without decoding anything.
    #[must_use]
    pub(crate) fn render(&self) -> String {
        let mut entries = self.entries.clone();

        entries.sort();
        entries.dedup();

        let mut out = String::from(
            "# Findings this project has agreed to carry, written by `spellotron baseline`.\n\
             #\n\
             # Each line is a path, the word that was reported, a fingerprint of the line it was\n\
             # on, and which identical occurrence it was. Moving the line does not resurrect the\n\
             # finding; editing it does.\n",
        );

        for entry in &entries {
            let _ignored = writeln!(
                out,
                "{} {} {:08x} #{}",
                entry.written_path(),
                entry.word,
                entry.fingerprint,
                entry.occurrence
            );
        }

        out
    }
}

impl Reporter for Recorder {
    fn file(&mut self, _host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        self.entries.extend(
            file.findings
                .iter()
                .map(|finding| Entry::of(&self.root, file.path, file.source, finding.word(), finding.span().start)),
        );

        Ok(())
    }

    fn failure(&mut self, _host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        self.failures
            .push(present(&format!("{}: {message}", relative_to(&self.root, path)), false));

        Ok(())
    }

    // #[gamma::skip(parameter.default_shadow, tag = "equivalent", reason = "Recorder::finish ignores _summary and returns Ok(()); replacing the unused summary argument with its default cannot change entries, failures, host interactions, or the result.")]
    fn finish(&mut self, _host: &mut dyn Host, _summary: Summary) -> io::Result<()> {
        Ok(())
    }
}
