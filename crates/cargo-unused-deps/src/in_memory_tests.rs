// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Cases that touch neither the filesystem nor child processes, so they also run under Miri.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;

use super::{
    Cli, PackageSelection, SUBCOMMAND, Section, canonical_manifest, dependency_section, dependency_table, detect, dispatch_with, doctests,
    evidence, run_with, verdict, workspace_manifest_resolved_with, workspace_of_with,
};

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

#[test]
fn empty_package_files_preserve_catalog_results_and_fix_without_compiling() {
    for fix in [false, true] {
        for status in [ExitCode::SUCCESS, ExitCode::FAILURE] {
            let mut args = vec!["cargo", SUBCOMMAND, "--package-file", "required.packages", "--require-workspace"];
            if fix {
                args.push("--fix");
            }
            let result = run_with(
                Cli::try_parse_from(args).expect("package-file supports catalog options"),
                |path| {
                    assert_eq!(path, Path::new("required.packages"));
                    Ok(Vec::new())
                },
                |_| Ok("resolved.toml".into()),
                |_| panic!("empty package files must not load compiler workspace context"),
                |path, actual_fix, require_workspace| {
                    assert_eq!(path, Path::new("resolved.toml"));
                    assert_eq!(actual_fix, fix);
                    assert!(require_workspace);
                    Ok(status)
                },
                |_, _, _, _, _| panic!("empty package files must not compile packages"),
            )
            .expect("the global catalog check completes");
            assert_eq!(result, status);
        }
    }
}

#[test]
fn blank_line_only_package_files_fail_before_any_check_or_fix() {
    for contents in ["\n", "\r\n\r\n"] {
        let result = run_with(
            Cli::try_parse_from(["cargo", SUBCOMMAND, "--package-file", "required.packages", "--fix"])
                .expect("package-file supports --fix"),
            |_| Ok(contents.as_bytes().to_vec()),
            |_| panic!("invalid package files must stop before reading manifests"),
            |_| panic!("invalid package files must not load compiler context"),
            |_, _, _| panic!("invalid package files must not check or fix the catalog"),
            |_, _, _, _, _| panic!("invalid package files must not compile packages"),
        );
        let error = result.expect_err("nonempty whitespace-only files must not become empty selections");
        assert!(
            error
                .to_string()
                .contains("required.packages contains whitespace but no package specs"),
            "{error}"
        );
    }
}

#[test]
fn workspace_resolution_returns_canonicalization_errors_after_reading_a_valid_package() {
    let manifest = Path::new("fixture/Cargo.toml");
    let read = std::cell::Cell::new(false);
    let error = workspace_manifest_resolved_with(
        manifest,
        |_| panic!("failed canonicalization must stop before workspace membership queries"),
        |path| {
            assert_eq!(path, manifest);
            assert!(read.get(), "the valid package must be read before canonicalization");
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected canonicalization failure",
            ))
        },
        |path| {
            assert_eq!(path, manifest);
            assert!(!read.replace(true), "the supplied manifest is read exactly once");
            detect::parse_manifest("[package]\nname='fixture'\nversion='0.1.0'\n", path)
        },
        |_| panic!("failed canonicalization must stop before ancestor classification"),
    )
    .unwrap_err();
    assert_eq!(error.message(), "injected canonicalization failure");
    assert!(
        error.to_string().contains(&format!("failed to resolve {}", manifest.display())),
        "{error}"
    );
    // Checks today's immediate source only to prove the injected I/O error is preserved;
    // its type and position in the chain are not part of the caller contract.
    let cause = error
        .source()
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .expect("the injected canonicalization error is preserved");
    assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(cause.to_string(), "injected canonicalization failure");
}

#[test]
fn a_link_to_a_workspace_uses_the_manifest_that_cargo_can_open() {
    let link = Path::new("outer/linked/Cargo.toml");
    let root = Path::new("actual/workspace/Cargo.toml");
    for (target, expected) in [(root, root), (Path::new("config/workspace.toml"), link)] {
        let resolved = workspace_manifest_resolved_with(
            link,
            |_| panic!("a supplied workspace must not enumerate an enclosing workspace"),
            |path| {
                assert_eq!(path, link);
                Ok(target.to_path_buf())
            },
            |path| {
                assert_eq!(path, link);
                detect::parse_manifest("[workspace]\n", path)
            },
            |_| panic!("a supplied workspace must not search its ancestors"),
        )
        .unwrap();
        assert_eq!(resolved, expected);
    }
}

#[test]
fn workspace_metadata_and_canonicalization_failures_preserve_manifest_context() {
    let manifest = Path::new("Cargo.toml");
    let error = workspace_of_with(manifest, || {
        Err(cargo_metadata::Error::Io(std::io::Error::other("metadata unavailable")))
    })
    .err()
    .expect("metadata errors must propagate instead of panicking");
    assert!(
        error
            .to_string()
            .contains("failed to enumerate the workspace members of Cargo.toml"),
        "{error}"
    );
    let error = canonical_manifest(manifest, Err(std::io::Error::other("canonicalization unavailable")))
        .expect_err("canonicalization errors must propagate instead of panicking");
    assert!(error.to_string().contains("failed to resolve Cargo.toml"), "{error}");
}
