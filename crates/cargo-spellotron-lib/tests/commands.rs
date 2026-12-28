// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tests written against what the crate exposes.

mod commands_completions {
    use cargo_spellotron_lib::commands::{Cli, Outcome, dispatch};
    use cargo_spellotron_lib::host::BufferHost;
    use clap::Parser as _;

    fn script(shell: &str) -> String {
        let cli = Cli::try_parse_from(["spellotron", "completions", shell]).expect("the arguments parse");
        let mut host = BufferHost::new();

        assert_eq!(dispatch(&mut host, cli).expect("generation cannot fail"), Outcome::Success);

        host.output().to_owned()
    }

    #[test]
    fn a_bash_script_is_produced() {
        let text = script("bash");

        assert!(text.contains("spellotron"), "{text}");
        assert_ne!(text.len(), 0);
    }

    #[test]
    fn every_supported_shell_produces_something() {
        for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
            assert!(!script(shell).is_empty(), "{shell} produced nothing");
        }
    }

    #[test]
    fn the_script_mentions_the_subcommands_it_completes() {
        // Generated from the parser, so this also catches a subcommand that was added without
        // being wired into the top-level command.
        let text = script("bash");

        for subcommand in ["check", "config", "syntaxes", "dict", "lsp", "completions"] {
            assert!(text.contains(subcommand), "`{subcommand}` is missing from the completion script");
        }
    }
}

mod commands_check {
    use std::fs;

    use camino::Utf8PathBuf;
    use cargo_spellotron_lib::commands::{Cli, dispatch};
    use cargo_spellotron_lib::host::BufferHost;
    use clap::Parser as _;
    use serde_json::Value;
    use tempfile::TempDir;

    #[test]
    fn sarif_check_writes_tool_and_run_properties() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("en_US.aff"), "SET UTF-8\n").expect("affix");
        fs::write(root.join("en_US.dic"), "2\nthe\nword\n").expect("dictionary");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("configuration");
        fs::write(root.join("source.rs"), "// the wrod\n").expect("source");
        fs::write(root.join("unreadable.rs"), [0xff]).expect("invalid UTF-8 source");
        let report_path = root.join("report.sarif");
        let cli = Cli::try_parse_from([
            "spellotron",
            "check",
            "--sarif",
            report_path.as_str(),
            "--directory",
            root.as_str(),
            "--no-user-config",
        ])
        .expect("arguments parse");
        let mut host = BufferHost::new();

        let error = dispatch(&mut host, cli).expect_err("the unreadable source makes the check incomplete");
        let report: Value = serde_json::from_str(&fs::read_to_string(report_path).expect("report file")).expect("SARIF JSON");

        assert!(error.to_string().contains("1 file could not be checked"), "{error}");
        assert_eq!(report["runs"][0]["tool"]["driver"]["name"], "spellotron");
        assert_eq!(report["runs"][0]["properties"]["filesChecked"], 3);
        assert_ne!(report["runs"][0]["results"].as_array().expect("results").len(), 0);
        assert_ne!(
            report["runs"][0]["invocations"][0]["toolExecutionNotifications"]
                .as_array()
                .expect("notifications")
                .len(),
            0
        );
    }
}

mod commands_lsp {
    use cargo_spellotron_lib::commands::Cli;
    use clap::Parser as _;

    // The session itself, over an in-memory connection, is tested beside the command.

    #[test]
    fn the_subcommand_takes_no_positional_arguments() {
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "somefile.rs"]).expect_err("lsp takes no paths");
    }

    #[test]
    fn the_subcommand_accepts_the_shared_configuration_flags() {
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "--directory", "/project"]).expect("a global option");
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "--config", "/project/spellotron.toml"]).expect("a global option");
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "--no-user-config"]).expect("a global option");
    }
}

mod commands_outcome {
    use std::process::ExitCode;

    use cargo_spellotron_lib::commands::{EXIT_FAILURE, Outcome};

    #[test]
    fn finding_misspellings_is_distinguishable_from_being_unable_to_run() {
        assert_eq!(Outcome::Success.exit_code(), ExitCode::from(0));
        assert_eq!(Outcome::Findings.exit_code(), ExitCode::from(1));
        assert_eq!(ExitCode::from(EXIT_FAILURE), ExitCode::from(2));
    }
}
