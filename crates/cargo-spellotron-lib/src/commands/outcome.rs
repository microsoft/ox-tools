// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What a run came to, and what the shell is told about it.

use std::process::ExitCode;

/// What a run came to, and what the shell should be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing was found, or the command was not one that finds things.
    Success,

    /// The command ran and found misspellings.
    Findings,
}

impl Outcome {
    /// The exit status this outcome deserves.
    ///
    /// Three statuses, not two: a script needs to tell "there are misspellings" from "the tool
    /// could not run", because the first is a result and the second is a bug to fix.
    #[must_use]
    pub const fn exit_code(self) -> ExitCode {
        match self {
            Self::Success => ExitCode::SUCCESS,
            Self::Findings => ExitCode::FAILURE,
        }
    }
}

/// The exit status used when the tool could not do its job at all.
pub const EXIT_FAILURE: u8 = 2;

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use super::{EXIT_FAILURE, Outcome};

    #[test]
    fn every_outcome_has_its_documented_literal_status() {
        assert_eq!(Outcome::Success.exit_code(), ExitCode::from(0));
        assert_eq!(Outcome::Findings.exit_code(), ExitCode::from(1));
        assert_eq!(ExitCode::from(EXIT_FAILURE), ExitCode::from(2));
    }
}
