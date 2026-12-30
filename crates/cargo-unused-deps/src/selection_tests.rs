// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::Parser;

use super::{Check, Cli, PackageSelection, package_specs, resolve_selectors, verdict, verify_members_unchanged};

#[test]
fn membership_comparison_ignores_order() {
    let [alpha, beta] = ["alpha/Cargo.toml", "beta/Cargo.toml"].map(PathBuf::from);
    let reordered = vec![beta.clone(), alpha.clone()];
    verify_members_unchanged(&[alpha, beta], Ok(reordered)).unwrap();
}

#[test]
fn membership_comparison_rejects_a_new_member() {
    let error = verify_members_unchanged(&[], Ok(vec![PathBuf::from("new/Cargo.toml")])).unwrap_err();
    assert_eq!(
        error.message(),
        "workspace membership changed while the check was running; not writing"
    );
}

#[test]
fn membership_lookup_failure_is_returned_instead_of_panicking() {
    let error = verify_members_unchanged(&[], Err(ohno::app_err!("metadata lookup failed"))).unwrap_err();
    assert_eq!(error.message(), "metadata lookup failed");
}

#[test]
fn package_files_accept_line_endings_bom_and_multiple_inputs_without_trimming_specs() {
    let files = ["first.packages", "second.packages"].map(PathBuf::from);
    let packages = package_specs(vec!["direct".into()], &files, |path| {
        Ok(if path == files[0] {
            "\u{feff}alpha\r\n\r\nbeta@1.2.3\r\n".as_bytes().to_vec()
        } else {
            assert_eq!(path, files[1]);
            b"\ngamma-delta\ngamma_delta\n".to_vec()
        })
    })
    .expect("valid file sources combine");
    assert_eq!(packages, ["direct", "alpha", "beta@1.2.3", "gamma-delta", "gamma_delta"]);
}

#[test]
fn package_file_errors_identify_the_input_and_malformed_line() {
    let files = [PathBuf::from("required.packages")];
    for spec in [
        " ",
        "\t",
        " alpha",
        "alpha ",
        "alpha beta",
        "#comment",
        "--workspace",
        "alpha*",
        "alpha?",
        "@1",
        "alpha@",
        "alpha@1@2",
        "alpha@1.2.3 ",
        "alpha@1. 2.3",
        "alpha@1.2.3\u{a0}",
        "alpha\u{a0}",
        "\u{feff}alpha",
    ] {
        let error =
            package_specs(Vec::new(), &files, |_| Ok(format!("valid\n{spec}\n").into_bytes())).expect_err("malformed lines must fail");
        assert_eq!(
            error.to_string(),
            format!(
                "invalid package spec in required.packages at line 2: {spec:?}; expected an exact package name or name@version, without whitespace, comments, glob patterns, or command-line tokens"
            )
        );
    }
    let error = package_specs(Vec::new(), &files, |_| Ok(vec![0xff])).expect_err("invalid UTF-8 must fail");
    assert_eq!(
        error.to_string().split(" (at ").next(),
        Some(
            "invalid utf-8 sequence of 1 bytes from index 0\n> package file required.packages is not valid UTF-8; save it as UTF-8 with one package spec per line"
        )
    );
    for kind in [std::io::ErrorKind::NotFound, std::io::ErrorKind::PermissionDenied] {
        let error = package_specs(Vec::new(), &files, |path| {
            assert_eq!(path, Path::new("required.packages"));
            Err(std::io::Error::new(kind, "injected read failure"))
        })
        .expect_err("missing and unreadable files must fail");
        assert_eq!(
            error.to_string().split(" (at ").next(),
            Some(
                "injected read failure\n> failed to read package file required.packages; supply a readable UTF-8 file with one package spec per line"
            )
        );
        assert_eq!(error.message(), "injected read failure");
    }
}

#[test]
fn package_file_cli_preserves_workspace_conflicts_and_requires_a_path() {
    Cli::try_parse_from([
        "cargo",
        "unused-deps",
        "--package-file",
        "first.packages",
        "--package-file",
        "second.packages",
        "-p",
        "direct",
    ])
    .expect("package files are repeatable and combine with direct packages");
    for (args, kind, argument) in [
        (
            vec!["--package-file", "required.packages", "--workspace"],
            clap::error::ErrorKind::ArgumentConflict,
            "--package-file <PATH>",
        ),
        (
            vec!["--package-file"],
            clap::error::ErrorKind::InvalidValue,
            "--package-file <PATH>",
        ),
    ] {
        let error =
            Cli::try_parse_from(["cargo", "unused-deps"].into_iter().chain(args)).expect_err("invalid selector combinations must fail");
        assert_eq!(error.kind(), kind);
        assert_eq!(
            error.get(clap::error::ContextKind::InvalidArg),
            Some(&clap::error::ContextValue::String(argument.into()))
        );
    }
}

#[test]
fn version_qualified_selectors_resolve_and_errors_are_propagated() {
    let packages = [verdict::Package {
        name: "fixture".to_owned(),
        version: "1.2.3".to_owned(),
        manifest_path: PathBuf::from("fixture").join("Cargo.toml"),
        declared: Vec::new(),
        allowed: BTreeSet::new(),
    }];
    assert_eq!(
        resolve_selectors(&packages, &["fixture@1.2.3".to_owned()], false).expect("qualified selector matches"),
        BTreeSet::from([packages[0].manifest_path.clone()])
    );
    let selection = PackageSelection {
        packages: vec!["missing".to_owned()],
        workspace: false,
        exclude: Vec::new(),
    };
    selection.resolve(&packages).expect_err("a missing selected package is an error");
    let selection = PackageSelection {
        packages: Vec::new(),
        workspace: true,
        exclude: vec!["fixture".to_owned()],
    };
    assert!(selection.resolve(&packages).expect("a matching exclusion resolves").is_empty());
}

#[test]
fn check_filtering_selects_only_requested_findings() {
    assert!(Check::Unused.wanted(&[]));
    assert!(Check::Unused.wanted(&[Check::Unused]));
    assert!(!Check::Unused.wanted(&[Check::Misplaced]));
}

#[test]
fn explicit_packages_resolve_once_and_forward_exact_workspace_patterns() {
    let selection = PackageSelection {
        packages: vec!["alpha".to_owned(), "alpha@1.0.0".to_owned(), "café".to_owned()],
        workspace: false,
        exclude: Vec::new(),
    };
    let packages = [
        verdict::Package {
            name: "alpha".to_owned(),
            version: "1.0.0".to_owned(),
            manifest_path: PathBuf::from("alpha").join("Cargo.toml"),
            declared: Vec::new(),
            allowed: BTreeSet::new(),
        },
        verdict::Package {
            name: "café".to_owned(),
            version: "1.0.0".to_owned(),
            manifest_path: PathBuf::from("cafe").join("Cargo.toml"),
            declared: Vec::new(),
            allowed: BTreeSet::new(),
        },
        verdict::Package {
            name: "beta".to_owned(),
            version: "1.0.0".to_owned(),
            manifest_path: PathBuf::from("beta").join("Cargo.toml"),
            declared: Vec::new(),
            allowed: BTreeSet::new(),
        },
    ];
    let selected = selection.resolve(&packages).expect("the selectors resolve");
    assert_eq!(
        selection.flags(&packages, &selected),
        [
            OsString::from("--package"),
            OsString::from("[a]lpha"),
            OsString::from("--package"),
            OsString::from("[c]afé"),
        ]
    );
}

#[test]
fn workspace_and_exclude_flags_are_preserved() {
    let workspace = PackageSelection {
        packages: Vec::new(),
        workspace: true,
        exclude: vec!["beta@1.0.0".to_owned()],
    };
    let packages = [verdict::Package {
        name: "beta".to_owned(),
        version: "1.0.0".to_owned(),
        manifest_path: PathBuf::from("beta").join("Cargo.toml"),
        declared: Vec::new(),
        allowed: BTreeSet::new(),
    }];
    let selected = workspace.resolve(&packages).expect("the workspace selection resolves");
    assert_eq!(
        workspace.flags(&packages, &selected),
        [
            OsString::from("--workspace"),
            OsString::from("--exclude"),
            OsString::from("beta@1.0.0"),
        ]
    );
}

#[test]
fn unmatched_exclude_is_forwarded_unchanged() {
    let workspace = PackageSelection {
        packages: Vec::new(),
        workspace: true,
        exclude: vec!["optional@9.9.9".to_owned()],
    };
    let packages = [verdict::Package {
        name: "fixture".to_owned(),
        version: "1.0.0".to_owned(),
        manifest_path: PathBuf::from("fixture").join("Cargo.toml"),
        declared: Vec::new(),
        allowed: BTreeSet::new(),
    }];
    let selected = workspace.resolve(&packages).expect("a missing exclusion is ignored locally");
    assert_eq!(selected, BTreeSet::from([packages[0].manifest_path.clone()]));
    assert_eq!(
        workspace.flags(&packages, &selected),
        [
            OsString::from("--workspace"),
            OsString::from("--exclude"),
            OsString::from("optional@9.9.9"),
        ]
    );
}

#[test]
fn ambiguous_package_names_require_a_version() {
    let packages = [("one", "1.0.0"), ("two", "2.0.0")].map(|(path, version)| verdict::Package {
        name: "same".to_owned(),
        version: version.to_owned(),
        manifest_path: PathBuf::from(path),
        declared: Vec::new(),
        allowed: BTreeSet::new(),
    });

    let error = resolve_selectors(&packages, &["same".to_owned()], false).expect_err("ambiguous selectors must fail");
    assert!(error.to_string().contains("matched more than one workspace member"));
}

#[test]
fn missing_exclusions_are_ignored_locally_for_cargo_to_warn_about() {
    assert!(
        resolve_selectors(&[], &["optional".to_owned()], true)
            .expect("missing excludes are allowed")
            .is_empty()
    );
}
