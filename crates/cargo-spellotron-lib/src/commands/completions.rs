// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use clap::CommandFactory as _;
use clap_complete::Shell;

use crate::Error;
use crate::commands::{Cli, Outcome};
use crate::host::Host;

/// Writes a completion script for `shell`.
///
/// Completions are generated from the same command definition the tool parses with, so they cannot
/// drift from the flags that actually exist — which is the failure mode of every hand-written
/// completion script.
///
/// # Errors
///
/// Never fails; the signature matches the other subcommands so that dispatch stays uniform.
#[expect(
    clippy::unnecessary_wraps,
    reason = "every subcommand has the same signature so dispatch stays uniform"
)]
pub(crate) fn run(host: &mut dyn Host, shell: Shell) -> Result<Outcome, Error> {
    let mut command = Cli::command();
    let name = command.get_name().to_owned();

    clap_complete::generate(shell, &mut command, name, &mut host.out());

    Ok(Outcome::Success)
}
