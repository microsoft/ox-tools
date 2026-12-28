// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::env;
use std::process::ExitCode;

use cargo_spellotron_lib::commands;

use crate::terminal::Terminal;

pub fn run() -> ExitCode {
    let mut host = Terminal::new();
    let code = commands::main(&mut host, env::args_os());

    final_code(code, host.flush())
}

fn final_code(code: ExitCode, flushed: std::io::Result<()>) -> ExitCode {
    flushed.map_or_else(|_| ExitCode::from(commands::EXIT_FAILURE), |()| code)
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use cargo_spellotron_lib::commands::EXIT_FAILURE;

    use super::final_code;

    #[test]
    fn a_flush_failure_is_an_operational_failure_rather_than_findings() {
        let failed = || Err(std::io::ErrorKind::BrokenPipe.into());

        assert_eq!(final_code(ExitCode::SUCCESS, failed()), ExitCode::from(EXIT_FAILURE));
        assert_eq!(final_code(ExitCode::from(1), failed()), ExitCode::from(EXIT_FAILURE));
        assert_eq!(final_code(ExitCode::from(EXIT_FAILURE), failed()), ExitCode::from(EXIT_FAILURE));
    }

    #[test]
    fn a_successful_flush_keeps_the_command_status() {
        assert_eq!(final_code(ExitCode::SUCCESS, Ok(())), ExitCode::SUCCESS);
        assert_eq!(final_code(ExitCode::from(7), Ok(())), ExitCode::from(7));
    }
}
