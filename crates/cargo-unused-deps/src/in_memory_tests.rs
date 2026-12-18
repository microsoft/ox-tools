// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Cases that touch neither the filesystem nor child processes, so they also run under Miri.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::{PackageSelection, SUBCOMMAND, Section, dependency_section, dependency_table, dispatch_with, doctests, evidence, verdict};

#[test]
fn dispatch_preserves_wrapper_precedence_arguments_and_subcommand_escape() {
    for (marker, subcommand, expected) in [
        (evidence::WRAPPER_VAR, "rustc", "compiler"),
        (doctests::RUSTDOC_WRAPPER_VAR, "input.rs", "rustdoc"),
        (doctests::CAPTURE_VAR, "input.rs", "shim"),
        (doctests::CAPTURE_VAR, SUBCOMMAND, "run"),
        ("unrelated", SUBCOMMAND, "run"),
    ] {
        let args = ["binary", subcommand, "last"].map(OsString::from);
        let status = dispatch_with(
            &args,
            |key| (key == marker).then(|| "capture".into()),
            |forwarded| {
                assert_eq!(expected, "compiler");
                assert_eq!(forwarded, &args[1..]);
                Ok(ExitCode::SUCCESS)
            },
            |forwarded| {
                assert_eq!(expected, "rustdoc");
                assert_eq!(forwarded, &args[1..]);
                Ok(ExitCode::SUCCESS)
            },
            |forwarded, capture| {
                assert_eq!(expected, "shim");
                assert_eq!(forwarded, &args[1..]);
                assert_eq!(capture, Path::new("capture"));
                Ok(ExitCode::SUCCESS)
            },
            || {
                assert_eq!(expected, "run");
                Ok(ExitCode::SUCCESS)
            },
        )
        .expect("the selected dispatch branch succeeds");
        assert_eq!(status, ExitCode::SUCCESS);
    }
}

#[test]
fn rustdoc_test_runs_take_precedence_over_an_inherited_compiler_wrapper() {
    for (markers, flag, expected) in [
        (
            &[evidence::WRAPPER_VAR, doctests::RUSTDOC_WRAPPER_VAR][..],
            "--test-run-directory",
            "rustdoc",
        ),
        (
            &[evidence::WRAPPER_VAR, doctests::RUSTDOC_WRAPPER_VAR][..],
            "--crate-name",
            "compiler",
        ),
        (&[evidence::WRAPPER_VAR][..], "--test-run-directory", "compiler"),
    ] {
        let args = ["binary", "input.rs", flag, "last"].map(OsString::from);
        let status = dispatch_with(
            &args,
            |key| markers.contains(&key).then(|| "set".into()),
            |forwarded| {
                assert_eq!(expected, "compiler", "{markers:?} {flag}");
                assert_eq!(forwarded, &args[1..]);
                Ok(ExitCode::SUCCESS)
            },
            |forwarded| {
                assert_eq!(expected, "rustdoc", "{markers:?} {flag}");
                assert_eq!(forwarded, &args[1..]);
                Ok(ExitCode::SUCCESS)
            },
            |_, _| unreachable!("no capture directory is configured"),
            || unreachable!("a wrapper variable is always set"),
        )
        .expect("the selected dispatch branch succeeds");
        assert_eq!(status, ExitCode::SUCCESS);
    }
}

fn package(name: &str) -> verdict::Package {
    verdict::Package {
        name: name.to_owned(),
        version: "1.2.3".to_owned(),
        manifest_path: PathBuf::from(name).join("Cargo.toml"),
        declared: vec![],
        allowed: BTreeSet::new(),
    }
}

#[test]
fn exclusions_preserve_missing_matches_and_reject_ambiguous_selectors() {
    let packages = [package("fixture")];
    let selection = PackageSelection {
        packages: Vec::new(),
        workspace: true,
        exclude: vec!["missing".into()],
    };
    assert_eq!(
        selection.resolve(&packages).expect("missing excludes are allowed"),
        BTreeSet::from([packages[0].manifest_path.clone()])
    );
    let mut second = package("fixture");
    second.version = "2.0.0".into();
    second.manifest_path = PathBuf::from("second").join("Cargo.toml");
    let packages = [package("fixture"), second];
    let selection = PackageSelection {
        packages: Vec::new(),
        workspace: true,
        exclude: vec!["fixture".into()],
    };
    let error = selection.resolve(&packages).expect_err("ambiguous exclusions must return errors");
    assert!(error.to_string().contains("matched more than one workspace member"), "{error}");
}

#[test]
fn reported_dependency_tables_preserve_every_section_and_target() {
    for (section, name) in [
        (Section::Normal, "dependencies"),
        (Section::Development, "dev-dependencies"),
        (Section::Build, "build-dependencies"),
    ] {
        assert_eq!(dependency_section(section), name);
        assert_eq!(dependency_table(None, dependency_section(section)), format!("[{name}]"));
        assert_eq!(
            dependency_table(Some("cfg(windows)"), dependency_section(section)),
            format!("[target.'cfg(windows)'.{name}]")
        );
    }
}
