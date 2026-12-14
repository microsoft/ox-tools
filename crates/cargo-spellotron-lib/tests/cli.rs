// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The command line as a user meets it: arguments in, text and an exit code out.
//!
//! These are integration tests rather than unit tests because they are written against what the
//! tool promises at its edge — which stream output lands on, what the exit code is, and what the
//! text says — rather than against how the subcommands are wired together. Nothing here spawns a
//! process: `BufferHost` captures both streams, which is what makes asserting on them practical.
//!
//! Anything needing a dictionary is deliberately absent. A test that only passes on a machine with
//! `en_US` installed is a test that fails for a contributor and teaches them nothing.

use std::process::ExitCode;

use cargo_spellotron_lib::commands;
use cargo_spellotron_lib::host::BufferHost;
use tempfile::TempDir;

mod regression_commands {
    use std::process::ExitCode;

    use cargo_spellotron_lib::commands;
    use cargo_spellotron_lib::host::BufferHost;

    fn fixture() -> String {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("cargo-spellotron")
            .join("tests")
            .join("fixtures")
            .join("project")
            .to_str()
            .expect("checked-in fixture path is UTF-8")
            .to_owned()
    }

    fn fixture_file(name: &str) -> String {
        std::path::Path::new(&fixture())
            .join(name)
            .to_str()
            .expect("checked-in fixture path is UTF-8")
            .to_owned()
    }

    fn invoke(extra: &[&str]) -> (ExitCode, BufferHost) {
        let root = fixture();
        let config = fixture_file("spellotron.toml");
        let mut args = vec!["spellotron", "--directory", &root, "--config", &config, "--no-user-config"];
        args.extend_from_slice(extra);
        let mut host = BufferHost::new();
        let code = commands::main(&mut host, args);
        (code, host)
    }

    #[test]
    fn regression_config_explain_styles_keys_and_sources_and_aligns_assignments() {
        let (code, plain) = invoke(&["config", "explain", "--color", "never"]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!plain.output().contains('\u{1b}'));
        let columns: Vec<_> = plain.output().lines().filter_map(|line| line.find(" = ")).collect();
        assert!(columns.len() > 10);
        assert!(columns.iter().all(|column| *column == columns[0]), "{}", plain.output());
        let (code, colored) = invoke(&["config", "explain", "--color", "always"]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(colored.output().contains("\u{1b}[1m"), "{}", colored.output());
        assert!(colored.output().contains("\u{1b}[2m"), "{}", colored.output());
    }

    #[test]
    fn regression_why_styles_headline_and_provenance_without_losing_output_error_context() {
        let (code, plain) = invoke(&[
            "why",
            "the",
            "--color",
            "never",
            "--no-builtin-english-dictionary",
            "--no-builtin-english-corrections",
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(plain.output().starts_with("`the` is accepted: the dictionary knows it\n"));
        assert!(!plain.output().contains('\u{1b}'));
        let (code, colored) = invoke(&[
            "why",
            "the",
            "--color",
            "always",
            "--no-builtin-english-dictionary",
            "--no-builtin-english-corrections",
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(colored.output().contains("\u{1b}[1m"), "{}", colored.output());
        // A setting-backed verdict includes the dimmed source as well as the bold headline.
        let (code, plain) = invoke(&[
            "why",
            "the",
            "--min-length",
            "8",
            "--color",
            "never",
            "--no-builtin-english-dictionary",
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!plain.output().contains('\u{1b}'), "{}", plain.output());
        let (code, colored) = invoke(&[
            "why",
            "the",
            "--min-length",
            "8",
            "--color",
            "always",
            "--no-builtin-english-dictionary",
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(colored.output().contains("\u{1b}[2m"), "{}", colored.output());
    }

    #[test]
    fn regression_check_discovery_errors_and_report_write_errors_are_tool_failures() {
        let missing = fixture_file("not-present.rs");
        let (code, host) = invoke(&[
            "check",
            &missing,
            "--no-builtin-english-dictionary",
            "--no-builtin-english-corrections",
            "--jobs",
            "1",
        ]);
        assert_eq!(code, ExitCode::from(2));
        assert!(host.errors().contains("not-present.rs"), "{}", host.errors());

        let output = tempfile::tempdir().expect("native report output directory is available");
        let source = fixture_file("src.rs");
        let (code, host) = invoke(&[
            "check",
            &source,
            "--no-builtin-english-dictionary",
            "--no-builtin-english-corrections",
            "--jobs",
            "1",
            "--json",
            output.path().to_str().expect("UTF-8 output path"),
        ]);
        assert_eq!(code, ExitCode::from(2));
        assert!(host.errors().contains("replace"), "{}", host.errors());
        assert!(output.path().is_dir());
    }

    #[test]
    fn regression_interactive_stdin_diff_is_rejected_but_noninteractive_dry_runs_are_allowed() {
        let source = fixture_file("src.rs");
        let (code, host) = invoke(&[
            "fix",
            &source,
            "--interactive",
            "--in-diff",
            "-",
            "--no-builtin-english-dictionary",
            "--no-builtin-english-corrections",
        ]);
        assert_eq!(code, ExitCode::from(2));
        assert!(
            host.errors().contains("error: the setting `--in-diff` cannot be used:"),
            "{}",
            host.errors()
        );
        let before = std::fs::read(&source).expect("checked-in source fixture is readable");
        let (code, host) = invoke(&[
            "fix",
            &source,
            "--dry-run",
            "--no-builtin-english-dictionary",
            "--no-builtin-english-corrections",
        ]);
        assert_eq!(code, ExitCode::SUCCESS, "{}", host.errors());
        assert!(host.output().contains("summary: would fix 1 misspelling"), "{}", host.output());
        assert_eq!(std::fs::read(&source).expect("checked-in fixture remains readable"), before);
    }

    #[test]
    fn regression_missing_explicit_configuration_is_returned_by_every_command_family() {
        let root = fixture();
        let missing = fixture_file("not-present.toml");
        for extra in [
            vec!["check"],
            vec!["fix"],
            vec!["why", "word"],
            vec!["dict"],
            vec!["dict", "install", "en_US", "--offline"],
            vec!["vocab", "install", "rust-crates", "--offline"],
        ] {
            let mut host = BufferHost::new();
            let mut args = vec!["spellotron", "--directory", &root, "--config", &missing, "--no-user-config"];
            args.extend(extra);
            assert_eq!(commands::main(&mut host, args), ExitCode::from(2));
            assert!(host.errors().contains("not-present.toml"), "{}", host.errors());
            assert!(!host.errors().contains("panicked"));
        }
    }
}

/// The exit code a successful run produces.
fn success() -> ExitCode {
    ExitCode::from(0)
}

/// The exit code a run that could not be carried out produces.
fn failure() -> ExitCode {
    ExitCode::from(2)
}

/// Runs the tool, returning its exit code and everything it wrote.
fn run(args: &[&str]) -> (ExitCode, String, String) {
    let mut host = BufferHost::new();
    let code = commands::main(&mut host, args.iter().copied());

    (code, host.output().to_owned(), host.errors().to_owned())
}

mod checking {
    use std::fs;
    use std::process::ExitCode;

    use super::{BufferHost, TempDir, commands, failure, run};

    fn project() -> TempDir {
        let directory = TempDir::new().expect("a temporary directory");
        let root = directory.path();
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix file");
        fs::write(root.join("xx_XX.dic"), "1\nworld\n").expect("dictionary");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n",
        )
        .expect("configuration");
        fs::write(root.join("main.rs"), "// wrold\n").expect("source");

        directory
    }

    #[test]
    fn a_project_with_a_misspelling_exits_with_status_one() {
        let directory = project();
        let root = directory.path();
        let source = root.join("main.rs");
        let source = source.to_str().expect("a UTF-8 path");
        let root = root.to_str().expect("a UTF-8 path");

        let (code, _out, err) = run(&[
            "spellotron",
            "check",
            source,
            "--directory",
            root,
            "--no-user-config",
            "--jobs",
            "1",
        ]);

        assert_eq!(code, ExitCode::from(1));
        assert!(err.is_empty(), "{err}");
    }

    #[test]
    fn a_warm_check_reports_what_a_cold_check_found_from_the_cache_its_host_chooses() {
        let directory = project();
        let root = directory.path().to_str().expect("a UTF-8 path");
        let source = directory.path().join("main.rs");
        let source = source.to_str().expect("a UTF-8 path");
        let cache = TempDir::new().expect("a temporary cache directory");
        let args = [
            "spellotron",
            "check",
            source,
            "--directory",
            root,
            "--no-user-config",
            "--jobs",
            "1",
        ];
        let check = || {
            let mut host = BufferHost::new().with_cache_directory(cache.path());
            let code = commands::main(&mut host, args.iter().copied());
            (code, host.output().to_owned(), host.errors().to_owned())
        };

        let (cold_code, cold_out, cold_err) = check();
        let shards: Vec<_> = fs::read_dir(cache.path().join("spellotron").join("spellotron-findings-v8"))
            .expect("the cold check created the cache")
            .map(|entry| entry.expect("a listable cache").path())
            .filter(|path| path.is_dir())
            .collect();
        assert_eq!(shards.len(), 1);
        let entries: Vec<_> = fs::read_dir(&shards[0])
            .expect("a listable shard")
            .map(|entry| entry.expect("a listable shard").path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
            .collect();
        assert_eq!(entries.len(), 1);
        let warm = check();
        fs::write(&entries[0], "[]").expect("the cached findings are replaced");
        let (emptied_code, emptied_out, emptied_err) = check();

        assert_eq!(cold_code, ExitCode::from(1));
        assert!(cold_out.contains("wrold"), "{cold_out}");
        assert!(cold_err.is_empty(), "{cold_err}");
        assert_eq!(warm, (cold_code, cold_out, cold_err));
        assert_eq!(emptied_code, ExitCode::SUCCESS);
        assert!(!emptied_out.contains("wrold"), "{emptied_out}");
        assert!(emptied_err.is_empty(), "{emptied_err}");
    }

    #[test]
    fn an_empty_diff_exits_with_tool_failure() {
        let directory = project();
        let root = directory.path();
        let root = root.to_str().expect("a UTF-8 path");
        let patch = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("empty.patch");

        let (code, out, err) = run(&[
            "spellotron",
            "check",
            "--directory",
            root,
            "--no-user-config",
            "--in-diff",
            patch.to_str().expect("a UTF-8 path"),
        ]);

        assert_eq!(code, failure());
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("selects no added or replacement lines"), "{err}");
    }

    #[test]
    fn a_malformed_diff_exits_with_tool_failure() {
        let directory = project();
        let root = directory.path();
        let patch = root.join("broken.patch");
        fs::write(&patch, "--- a/main.rs\n+++ b/main.rs\n@@ broken @@\n+text\n").expect("patch");

        let (code, out, err) = run(&[
            "spellotron",
            "check",
            "--directory",
            root.to_str().expect("UTF-8"),
            "--no-user-config",
            "--in-diff",
            patch.to_str().expect("UTF-8"),
        ]);

        assert_eq!(code, failure());
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("malformed hunk header"), "{err}");
    }

    #[test]
    fn invalid_zero_start_and_overflowing_diff_ranges_exit_with_tool_failure() {
        let directory = project();
        let root = directory.path();

        for ranges in ["-0,1 +1", "-1 +18446744073709551615,2"] {
            let patch = root.join("broken-range.patch");
            fs::write(&patch, format!("--- a/main.rs\n+++ b/main.rs\n@@ {ranges} @@\n+text\n")).expect("patch");

            let (code, out, err) = run(&[
                "spellotron",
                "check",
                "--directory",
                root.to_str().expect("UTF-8"),
                "--no-user-config",
                "--in-diff",
                patch.to_str().expect("UTF-8"),
            ]);

            assert_eq!(code, failure(), "{ranges}");
            assert!(out.is_empty(), "{ranges}: {out}");
            assert!(err.contains("malformed hunk header"), "{ranges}: {err}");
        }
    }

    #[test]
    fn an_unrelated_diff_exits_with_tool_failure() {
        let directory = project();
        let root = directory.path();
        let patch = root.join("unrelated.patch");
        fs::write(&patch, "--- a/other.rs\n+++ b/other.rs\n@@ -1 +1 @@\n-old\n+new\n").expect("patch");

        let (code, out, err) = run(&[
            "spellotron",
            "check",
            "--directory",
            root.to_str().expect("UTF-8"),
            "--no-user-config",
            "--in-diff",
            patch.to_str().expect("UTF-8"),
        ]);

        assert_eq!(code, failure());
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("selected project file"), "{err}");
    }
}

mod usage {
    use super::{TempDir, failure, run, success};

    #[test]
    fn help_goes_to_standard_output_and_succeeds() {
        let (code, out, err) = run(&["spellotron", "--help"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", success()));
        assert!(out.contains("Spell checking for source code and prose"), "{out}");
        assert!(err.is_empty(), "{err}");
    }

    #[test]
    fn baseline_and_why_reach_dispatch_before_reporting_missing_configuration() {
        let guard = TempDir::new().expect("temporary directory");
        let root = guard.path().to_str().expect("UTF-8 path");
        let (baseline, _, _) = run(&["spellotron", "baseline", "--directory", root, "--no-user-config"]);
        let (_why, why_out, why_err) = run(&["spellotron", "why", "word", "--directory", root, "--no-user-config"]);

        assert_eq!(baseline, success());
        assert!(!why_out.is_empty() || !why_err.is_empty());
    }

    #[test]
    fn a_usage_mistake_goes_to_standard_error_and_fails() {
        let (code, out, err) = run(&["spellotron", "nonsense"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", failure()));
        assert!(err.contains("nonsense"), "{err}");
        assert!(out.is_empty(), "{out}");
    }

    #[test]
    fn the_version_is_reported_without_a_subcommand() {
        let (code, out, _) = run(&["spellotron", "--version"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", success()));
        assert!(out.contains(env!("CARGO_PKG_VERSION")), "{out}");
    }

    #[test]
    fn the_cargo_subcommand_form_is_accepted() {
        let (code, out, _) = run(&["cargo", "spellotron", "syntaxes"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", success()));
        assert!(out.contains("rust"), "{out}");
    }
}

mod syntaxes {
    use super::{run, success};

    #[test]
    fn every_syntax_is_listed_one_per_line() {
        let (code, out, _) = run(&["spellotron", "syntaxes"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", success()));

        for expected in ["rust", "python", "markdown", "yaml"] {
            assert!(
                out.lines()
                    .any(|line| { line.split_once('|').is_some_and(|(syntax, _)| syntax.trim() == expected) }),
                "{expected} missing from {out}"
            );
        }
    }

    #[test]
    fn extensions_are_always_shown_beneath_a_header() {
        let (_, out, _) = run(&["spellotron", "syntaxes"]);
        let lines: Vec<&str> = out.lines().collect();
        let separators: Vec<usize> = lines
            .iter()
            .skip(2)
            .map(|line| line.find('|').expect("a column separator"))
            .collect();

        assert!(lines[0].starts_with("Syntax"));
        assert!(lines[0].ends_with("| File Extension(s)"));
        assert_eq!(lines[1].find('+'), lines[0].find('|'));
        assert!(lines[1].chars().all(|character| matches!(character, '-' | '+')));
        assert!(separators.iter().all(|position| Some(*position) == lines[0].find('|')));
        assert!(
            lines.iter().any(|line| {
                let Some((syntax, extensions)) = line.split_once('|') else {
                    return false;
                };
                syntax.trim() == "rust" && extensions.trim() == "rs"
            }),
            "{out}"
        );
    }

    #[test]
    fn extensions_option_is_rejected() {
        let (code, _, _) = run(&["spellotron", "syntaxes", "--extensions"]);

        assert_ne!(format!("{code:?}"), format!("{:?}", success()));
    }
}

mod config {
    use std::fs;

    use tempfile::TempDir;

    use super::{failure, run, success};

    #[test]
    fn init_writes_a_file_that_parses_and_changes_nothing() {
        let directory = TempDir::new().expect("a temporary directory");
        let path = directory.path().join("spellotron.toml");
        let text = path.to_str().expect("a UTF-8 path");

        let (code, _, _) = run(&["spellotron", "config", "init", "--output", text]);

        assert_eq!(format!("{code:?}"), format!("{:?}", success()));

        let written = fs::read_to_string(&path).expect("the file was written");

        assert!(written.contains("[dictionary]"), "{written}");

        // The template must describe the defaults without imposing them, so the settings it
        // resolves to are the ones a run with no configuration at all would use.
        let elsewhere = TempDir::new().expect("a temporary directory");
        let elsewhere = elsewhere.path().to_str().expect("a UTF-8 path");

        let (plain_code, plain, plain_err) = run(&["spellotron", "config", "show", "--no-user-config", "--directory", elsewhere]);
        let here = directory.path().to_str().expect("a UTF-8 path");
        let (template_code, from_template, template_err) = run(&[
            "spellotron",
            "config",
            "show",
            "--no-user-config",
            "--directory",
            here,
            "--config",
            text,
        ]);

        assert_eq!(format!("{plain_code:?}"), format!("{:?}", success()), "{plain_err}");
        assert_eq!(format!("{template_code:?}"), format!("{:?}", success()), "{template_err}");
        assert_eq!(plain, from_template);
    }

    #[test]
    fn init_refuses_to_overwrite_without_force() {
        let directory = TempDir::new().expect("a temporary directory");
        let path = directory.path().join("spellotron.toml");
        let text = path.to_str().expect("a UTF-8 path");

        let (first, _, _) = run(&["spellotron", "config", "init", "--output", text]);
        let (second, _, err) = run(&["spellotron", "config", "init", "--output", text]);

        assert_eq!(format!("{first:?}"), format!("{:?}", success()));
        assert_eq!(format!("{second:?}"), format!("{:?}", failure()));
        assert!(err.contains("--force"), "{err}");
    }

    #[test]
    fn force_overwrites() {
        let directory = TempDir::new().expect("a temporary directory");
        let path = directory.path().join("spellotron.toml");
        let text = path.to_str().expect("a UTF-8 path");

        let (_, _, _) = run(&["spellotron", "config", "init", "--output", text]);
        let (code, _, _) = run(&["spellotron", "config", "init", "--output", text, "--force"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", success()));
    }

    #[test]
    fn explain_names_the_file_that_decided_a_setting() {
        let directory = TempDir::new().expect("a temporary directory");
        let path = directory.path().join("spellotron.toml");
        let text = path.to_str().expect("a UTF-8 path");

        fs::write(&path, "[options]\nmin-length = 7\n").expect("the file is written");

        let (code, out, _) = run(&["spellotron", "config", "explain", "--no-user-config", "--config", text]);

        assert_eq!(format!("{code:?}"), format!("{:?}", success()));

        let line = out
            .lines()
            .find(|line| line.starts_with("options.min-length"))
            .expect("the setting is reported");

        assert!(line.contains('7'), "{line}");
        assert!(line.contains("spellotron.toml"), "{line}");
    }

    #[test]
    fn a_named_configuration_file_that_does_not_exist_is_an_error() {
        let (code, _, err) = run(&["spellotron", "config", "show", "--config", "/nowhere/spellotron.toml"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", failure()));
        assert!(err.contains("spellotron.toml"), "{err}");
    }

    #[test]
    fn an_override_applies_to_the_path_it_names() {
        let directory = TempDir::new().expect("a temporary directory");
        let path = directory.path().join("spellotron.toml");
        let text = path.to_str().expect("a UTF-8 path");

        fs::write(
            &path,
            "[options]\nmin-length = 3\n\n[[overrides]]\npaths = [\"docs/**\"]\noptions.min-length = 9\n",
        )
        .expect("the file is written");

        let target = directory.path().join("docs").join("guide.md");
        let target = target.to_str().expect("a UTF-8 path");

        let (_, ordinary, _) = run(&["spellotron", "config", "show", "--no-user-config", "--config", text]);
        let (_, overridden, _) = run(&[
            "spellotron",
            "config",
            "show",
            "--no-user-config",
            "--config",
            text,
            "--path",
            target,
        ]);

        assert!(
            ordinary
                .lines()
                .any(|line| line.starts_with("options.min-length") && line.contains('3'))
        );
        assert!(
            overridden
                .lines()
                .any(|line| line.starts_with("options.min-length") && line.contains('9'))
        );
    }
}

mod completions {
    use super::{run, success};

    #[test]
    fn a_script_is_printed_for_each_supported_shell() {
        for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
            let (code, out, _) = run(&["spellotron", "completions", shell]);

            assert_eq!(format!("{code:?}"), format!("{:?}", success()), "{shell}");
            assert!(out.contains("spellotron"), "{shell} produced {out}");
        }
    }

    #[test]
    fn an_unknown_shell_is_a_usage_error() {
        let (code, _, err) = run(&["spellotron", "completions", "csh"]);

        assert_eq!(format!("{code:?}"), format!("{:?}", super::failure()));
        assert!(err.contains("csh"), "{err}");
    }
}

mod dict {
    use std::fs;

    use super::run;

    #[test]
    fn the_search_paths_are_reported_whether_or_not_a_dictionary_is_found() {
        let directory = super::TempDir::new().expect("a temporary directory");
        let path = directory.path().join("spellotron.toml");
        let text = path.to_str().expect("a UTF-8 path");

        fs::write(&path, "[dictionary]\nlanguage = \"zz_ZZ\"\n").expect("the file is written");

        let (_, out, _) = run(&["spellotron", "dict", "--no-user-config", "--config", text]);

        // Whether the dictionary was found depends on the machine; that the directories tried are
        // named does not, and it is the part a user needs.
        assert!(out.contains("search paths, in order:"), "{out}");
        assert!(out.contains("zz_ZZ"), "{out}");
    }
}

mod views {
    use std::fs;
    use std::process::ExitCode;

    use tempfile::TempDir;

    use super::{failure, run};

    /// A project whose dictionary knows the plain words used below, so only the deliberate
    /// misspelling `wrold` is ever a finding.
    fn project(config: &str, files: &[(&str, &str)]) -> TempDir {
        let directory = TempDir::new().expect("a temporary directory");
        let root = directory.path();
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix file");
        fs::write(root.join("xx_XX.dic"), "4\nworld\nhello\nthe\nlist\n").expect("dictionary");
        fs::write(root.join("spellotron.toml"), config).expect("configuration");
        for (name, contents) in files {
            fs::write(root.join(name), contents).expect("a source file");
        }
        directory
    }

    fn check(root: &std::path::Path, name: &str) -> (ExitCode, String, String) {
        let source = root.join(name);
        run(&[
            "spellotron",
            "check",
            source.to_str().expect("UTF-8"),
            "--directory",
            root.to_str().expect("UTF-8"),
            "--no-user-config",
            "--jobs",
            "1",
        ])
    }

    const JSON_VIEW: &str = "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n\n[[views]]\npaths = [\"**/*.json\"]\n[[views.select]]\npath = \"info.description\"\nkind = \"prose\"\n";

    #[test]
    fn a_selected_json_value_is_checked() {
        let directory = project(JSON_VIEW, &[("api.json", "{\"info\":{\"description\":\"the wrold\"}}")]);
        let (code, _out, err) = check(directory.path(), "api.json");

        assert_eq!(code, ExitCode::from(1), "{err}");
    }

    #[test]
    fn an_unselected_json_value_is_not_checked() {
        // The view names only `info.description`; everything else in the file is out of view, so a
        // typo elsewhere is not a finding — the view replaces whole-file scanning.
        let directory = project(JSON_VIEW, &[("api.json", "{\"info\":{\"title\":\"the wrold\"}}")]);
        let (code, _out, err) = check(directory.path(), "api.json");

        assert_eq!(code, ExitCode::from(0), "{err}");
    }

    #[test]
    fn a_selected_yaml_value_is_checked() {
        let config = "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n\n[[views]]\npaths = [\"**/*.yaml\"]\n[[views.select]]\npath = \"paths.*.*.description\"\nkind = \"prose\"\n";
        let directory = project(
            config,
            &[("api.yaml", "paths:\n  /pets:\n    get:\n      description: the wrold\n")],
        );
        let (code, _out, err) = check(directory.path(), "api.yaml");

        assert_eq!(code, ExitCode::from(1), "{err}");
    }

    #[test]
    fn a_malformed_selected_document_is_a_visible_failure() {
        let config = "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n\n[[views]]\npaths = [\"**/*.yaml\"]\n[[views.select]]\npath = \"a\"\nkind = \"prose\"\n";
        let directory = project(config, &[("broken.yaml", "a: [unclosed\n")]);
        let (code, _out, err) = check(directory.path(), "broken.yaml");

        assert_eq!(code, failure(), "a malformed selected file must fail visibly: {err}");
        assert!(err.contains("broken.yaml"), "the failure names the file: {err}");
        assert!(err.contains("yaml"), "the failure names the format: {err}");
    }

    #[test]
    fn a_fix_corrects_a_selected_value_and_leaves_valid_json() {
        let config = "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n\n[vocabulary]\nreplacements = { wrold = \"world\" }\n\n[[views]]\npaths = [\"**/*.json\"]\n[[views.select]]\npath = \"info.description\"\nkind = \"prose\"\n";
        let directory = project(config, &[("api.json", "{\"info\":{\"description\":\"the wrold\"}}")]);
        let root = directory.path();
        let source = root.join("api.json");

        let (_code, _out, err) = run(&[
            "spellotron",
            "fix",
            source.to_str().expect("UTF-8"),
            "--directory",
            root.to_str().expect("UTF-8"),
            "--no-user-config",
            "--certain",
        ]);
        assert!(err.is_empty(), "{err}");

        let fixed = fs::read_to_string(&source).expect("the file is readable");
        assert_eq!(
            fixed, "{\"info\":{\"description\":\"the world\"}}",
            "only the word changed, quotes and braces intact"
        );
    }

    #[test]
    fn a_kind_governs_whether_scope_checks_a_value() {
        // `operationId` is tagged `identifier`, which the default scope excludes, so the typo in it
        // is not checked until the scope is widened to include identifiers.
        let base = "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n";
        let view = "\n[[views]]\npaths = [\"**/*.json\"]\n[[views.select]]\npath = \"operationId\"\nkind = \"identifier\"\n";

        let default_scope = project(&format!("{base}{view}"), &[("api.json", "{\"operationId\":\"wrold\"}")]);
        assert_eq!(
            check(default_scope.path(), "api.json").0,
            ExitCode::from(0),
            "identifier is out of the default scope"
        );

        let widened = format!("{base}[options]\nscope = [\"prose\", \"identifier\"]\n{view}");
        let with_identifier = project(&widened, &[("api.json", "{\"operationId\":\"wrold\"}")]);
        assert_eq!(
            check(with_identifier.path(), "api.json").0,
            ExitCode::from(1),
            "widening the scope checks the identifier"
        );
    }

    #[test]
    fn config_explain_lists_the_views_in_force() {
        let directory = project(JSON_VIEW, &[]);
        let config = directory.path().join("spellotron.toml");

        let (_code, out, _err) = run(&[
            "spellotron",
            "config",
            "explain",
            "--no-user-config",
            "--config",
            config.to_str().expect("UTF-8"),
        ]);

        let line = out.lines().find(|line| line.starts_with("views")).expect("views are reported");
        assert!(line.contains("info.description"), "{line}");
        assert!(line.contains("prose"), "{line}");
    }

    #[test]
    fn a_bad_selector_in_configuration_is_a_load_error() {
        let config = "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n\n[[views]]\npaths = [\"**/*.json\"]\n[[views.select]]\npath = \"a..b\"\nkind = \"prose\"\n";
        let directory = project(config, &[]);
        let path = directory.path().join("spellotron.toml");

        let (code, _out, err) = run(&[
            "spellotron",
            "config",
            "show",
            "--no-user-config",
            "--config",
            path.to_str().expect("UTF-8"),
        ]);

        assert_eq!(code, failure(), "an uncompilable selector must fail at load: {err}");
        assert!(err.contains("a..b"), "the message echoes the offending selector: {err}");
    }

    #[test]
    fn an_unknown_view_kind_is_a_load_error() {
        let config = "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\".\"]\n\n[[views]]\npaths = [\"**/*.json\"]\n[[views.select]]\npath = \"a\"\nkind = \"comment\"\n";
        let directory = project(config, &[]);
        let path = directory.path().join("spellotron.toml");

        let (code, _out, err) = run(&[
            "spellotron",
            "config",
            "show",
            "--no-user-config",
            "--config",
            path.to_str().expect("UTF-8"),
        ]);

        assert_eq!(code, failure(), "comment is not a view kind: {err}");
        assert!(err.contains("comment"), "{err}");
    }
}
