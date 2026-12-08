// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! CLI behavior with explicit terminal capabilities and immutable input files.

use std::path::PathBuf;
use std::process::ExitCode;

use cargo_spellotron_lib::commands;
use cargo_spellotron_lib::host::BufferHost;

fn project() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("project")
}

fn run(host: &mut BufferHost, arguments: &[&str]) -> ExitCode {
    let root = project();
    let root = root.to_str().expect("checked-in fixture paths must be UTF-8");
    let source = project().join("src.rs");
    let source = source.to_str().expect("checked-in fixture paths must be UTF-8");
    let mut args = vec!["spellotron", "--directory", root, "--no-user-config"];
    args.extend(
        arguments
            .iter()
            .map(|argument| if *argument == "src.rs" { source } else { argument }),
    );
    commands::main(host, args)
}

#[test]
fn cargo_subcommand_invocation_runs_the_checker() {
    let mut host = BufferHost::new();
    let root = project();
    let source = root.join("src.rs");
    let code = commands::main(
        &mut host,
        [
            "cargo-spellotron",
            "spellotron",
            "check",
            "--no-user-config",
            "--directory",
            root.to_str().expect("checked-in fixture paths must be UTF-8"),
            source.to_str().expect("checked-in fixture paths must be UTF-8"),
        ],
    );
    assert!(
        host.output().contains("`wrold` is a known misspelling of `world`"),
        "{}",
        host.output()
    );
    assert_eq!(code, ExitCode::from(1));
}

#[test]
fn a_report_is_uncolored_without_a_terminal() {
    let mut host = BufferHost::new();
    assert_eq!(run(&mut host, &["check", "src.rs"]), ExitCode::from(1));
    assert!(
        host.output().contains("`wrold` is a known misspelling of `world`"),
        "{}",
        host.output()
    );
    assert!(!host.output().contains('\u{1b}'), "{}", host.output());
}

#[test]
fn an_unanswered_question_ends_the_run_without_modifying_input() {
    let mut host = BufferHost::new();
    let _code = run(&mut host, &["fix", "--interactive", "--dry-run", "src.rs"]);
    assert!(host.output().contains("0 misspellings"), "{}", host.output());
    assert_eq!(
        std::fs::read_to_string(project().join("src.rs")).expect("the immutable fixture exists"),
        "// the wrold\n"
    );
}

#[test]
fn help_and_usage_errors_use_the_expected_streams() {
    let mut help = BufferHost::new();
    let mut error = BufferHost::new();
    assert_eq!(run(&mut help, &["--help"]), ExitCode::SUCCESS);
    assert_ne!(run(&mut error, &["nonsense"]), ExitCode::SUCCESS);
    assert!(help.output().contains("spellotron"), "{}", help.output());
    assert_ne!(error.errors(), "");
}

#[test]
fn a_report_on_a_terminal_is_colored() {
    let mut host = BufferHost::new().with_terminal_width(80).with_color(true);
    assert_eq!(run(&mut host, &["check", "src.rs"]), ExitCode::from(1));
    assert!(host.output().contains('\u{1b}'), "{}", host.output());
}

#[test]
fn a_terminal_that_requests_no_color_gets_none() {
    let mut host = BufferHost::new().with_terminal_width(80).with_color(true);
    let _code = run(&mut host, &["--color", "never", "check", "src.rs"]);
    assert!(!host.output().contains('\u{1b}'), "{}", host.output());
}

#[test]
fn a_terminal_that_closes_without_answering_ends_the_run() {
    let mut host = BufferHost::new().with_terminal_width(80);
    let _code = run(&mut host, &["fix", "--interactive", "--dry-run", "src.rs"]);
    assert!(host.output().contains("0 misspellings"), "{}", host.output());
}

#[test]
fn a_question_asked_of_a_terminal_accepts_a_scripted_choice() {
    let mut host = BufferHost::new().with_answers(["1"]);
    let _code = run(&mut host, &["fix", "--interactive", "--dry-run", "src.rs"]);
    assert!(host.output().contains("1 misspelling"), "{}", host.output());
}

#[test]
fn the_correction_menu_accepts_a_line_after_its_selection_key() {
    let mut host = BufferHost::new().with_answers(["c", "planet", "o"]);
    let _code = run(&mut host, &["fix", "--interactive", "--dry-run", "src.rs"]);
    assert!(host.output().contains("enter correction:"), "{}", host.output());
    assert!(host.output().contains("O) Apply Once"), "{}", host.output());
    assert!(host.output().contains("1 misspelling"), "{}", host.output());
}
