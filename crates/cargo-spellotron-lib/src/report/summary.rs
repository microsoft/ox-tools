// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The tally a run keeps as it goes.

/// What a whole run came to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// How many files were looked at.
    pub files_checked: usize,

    /// How many files had something wrong with them.
    pub files_with_findings: usize,

    /// How many misspellings were found in total.
    pub findings: usize,

    /// How many requested files could not be checked completely.
    pub files_failed: usize,
}

impl Summary {
    /// Records the outcome of one file.
    pub const fn record(&mut self, findings: usize) {
        self.record_file(findings, false);
    }

    /// Records one physical file, including any failure after filename checking.
    pub const fn record_file(&mut self, findings: usize, failed: bool) {
        self.files_checked += 1;
        self.findings += findings;

        if findings > 0 {
            self.files_with_findings += 1;
        }
        if failed {
            self.files_failed += 1;
        }
    }

    /// Whether the run found anything, which is what decides the exit status.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.findings == 0
    }

    /// Whether every requested file reached a complete result.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.files_failed == 0
    }
}
