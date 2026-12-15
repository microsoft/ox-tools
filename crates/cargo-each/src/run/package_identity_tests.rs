// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! In-process identity regressions with controlled metadata, input, and execution.

#![cfg_attr(coverage_nightly, coverage(off))]

use std::collections::HashSet;
use std::path::PathBuf;

use cargo_metadata::Metadata;
use clap::Parser as _;
use clap::error::ErrorKind;
use serde_json::{Value, from_str, from_value, json};

use super::*;
use crate::cli::CargoCli;
use crate::error::{InvalidPackageFileLineError, UnknownSelectorError};

fn checkout_path(checkout: &str) -> PathBuf {
    PathBuf::from(if cfg!(windows) { r"C:\checkouts" } else { "/checkouts" }).join(checkout)
}

/// Construct expected selectors independently of production URL conversion.
fn expected_selector(checkout: &str, package: &str) -> String {
    let prefix = if cfg!(windows) {
        "file:///C:/checkouts"
    } else {
        "file:///checkouts"
    };
    let checkout = checkout.replace(' ', "%20");
    match package {
        "alpha" => format!("{prefix}/{checkout}/local%20alpha#alpha@0.1.0"),
        "root-package" => format!("{prefix}/{checkout}#root-package@0.1.0"),
        unexpected => panic!("unexpected package: {unexpected}"),
    }
}

fn expected_invocation(package: &str) -> Invocation {
    Invocation {
        label: Some(package.to_owned()),
        argv: vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "--offline".to_owned(),
            "-p".to_owned(),
            match package {
                "alpha" => "literal-local-id".to_owned(),
                "root-package" => "literal-root-id".to_owned(),
                unexpected => panic!("unexpected package: {unexpected}"),
            },
            format!("legacy={package}@0.1.0"),
        ],
        work_dir: None,
    }
}

fn workspace(checkout: &str, member_id: &str) -> Workspace {
    let metadata: Metadata = from_value(workspace_metadata(checkout, member_id)).expect("controlled collision metadata");
    Workspace::from_metadata(&metadata)
}

/// Model a local/registry collision, an actual root default member, and a custom library target.
fn workspace_metadata(checkout: &str, member_id: &str) -> Value {
    let root = checkout_path(checkout);
    let mut metadata: Value = from_str(include_str!("../../tests/fixtures/doctest-metadata.json")).expect("checked-in metadata fixture");
    let mut local = metadata["packages"][0].clone();
    local["name"] = json!("alpha");
    local["id"] = json!(member_id);
    local["manifest_path"] = json!(root.join("local alpha").join("Cargo.toml"));
    local["targets"] = json!([local["targets"][0]]);
    local["targets"][0]["name"] = json!("custom_library_name");
    local["targets"][0]["src_path"] = json!(root.join("local alpha").join("src").join("lib.rs"));

    let mut registry = local.clone();
    registry["id"] = json!("registry+https://github.com/rust-lang/crates.io-index#alpha@0.1.0");
    registry["source"] = json!("registry+https://github.com/rust-lang/crates.io-index");
    registry["manifest_path"] = json!(root.join("vendor").join("alpha").join("Cargo.toml"));

    let mut root_package = local.clone();
    root_package["name"] = json!("root-package");
    root_package["id"] = json!("literal-root-id");
    root_package["manifest_path"] = json!(root.join("Cargo.toml"));
    root_package["targets"][0]["name"] = json!("root_package");
    root_package["targets"][0]["src_path"] = json!(root.join("src").join("lib.rs"));
    root_package["dependencies"] = json!([{
        "name": "alpha",
        "source": "registry+https://github.com/rust-lang/crates.io-index",
        "req": "=0.1.0",
        "kind": null,
        "rename": null,
        "optional": false,
        "uses_default_features": true,
        "features": [],
        "target": null,
        "registry": null,
    }]);
    metadata["packages"] = json!([root_package, local, registry]);
    metadata["workspace_members"] = json!(["literal-root-id", member_id]);
    metadata["workspace_default_members"] = json!(["literal-root-id"]);
    metadata["workspace_root"] = json!(root);
    metadata["target_directory"] = json!(root.join("target"));
    metadata
}

fn args(options: &[&str]) -> EachArgs {
    let CargoCli::Each(args) =
        CargoCli::try_parse_from(["cargo", "each"].into_iter().chain(options.iter().copied())).expect("identity arguments");
    args
}

fn selection_without_files(args: &EachArgs, workspace: &Workspace) -> Result<Selection, EachError> {
    Selection::from_sources_with_reader(
        workspace,
        &args.packages,
        &args.package_files,
        args.workspace,
        &args.exclude,
        args.none,
        |path| panic!("unexpected package-file read: {}", path.display()),
    )
}

/// Capture the production selection and planning path without executing child commands.
fn dispatch(checkout: &str, options: &[&str]) -> Vec<Invocation> {
    let mut options = options.to_vec();
    options.extend(["--", "cargo", "check", "--offline", "-p", "{cargo-spec}", "legacy={spec}"]);
    let args = args(&options);
    let mut invocations = Vec::new();
    let code = run_workspace_with(
        &args,
        selection_without_files,
        |manifest| {
            assert_eq!(manifest, None);
            Ok(workspace(checkout, "literal-local-id"))
        },
        |plan, keep_going, jobs, timeout| {
            assert!(!keep_going);
            assert_eq!(jobs.get(), 1);
            assert_eq!(timeout, None);
            invocations.clone_from(&plan.invocations);
            Ok(ExitCode::SUCCESS)
        },
    )
    .expect("scripted dispatch");
    assert_eq!(code, ExitCode::SUCCESS);
    invocations
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native dispatch matrix repeats Clap/metadata setup; selection and plan unit tests retain interpreter coverage"
)]
fn dispatch_resolves_only_workspace_packages_and_applies_existing_filters() {
    let checkout = "checkout with spaces";
    for (options, expected) in [
        (vec!["-p", "alpha@0.1.0"], vec!["alpha"]),
        (vec![], vec!["root-package"]),
        (vec!["--workspace"], vec!["alpha", "root-package"]),
        (vec!["--workspace", "--filter", "not dep:alpha"], vec!["alpha"]),
        (vec!["--workspace", "--exclude", "root-package"], vec!["alpha"]),
        (vec!["--none"], vec![]),
        (vec!["--workspace", "--filter", "bin"], vec![]),
    ] {
        let expected = expected.iter().map(|package| expected_invocation(package)).collect::<Vec<_>>();
        assert_eq!(dispatch(checkout, &options), expected, "{options:?}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "native Clap/metadata dispatch matrix")]
fn target_names_do_not_select_packages() {
    let workspace = workspace("checkout with spaces", "literal-local-id");
    let selection = selection_without_files(&args(&["-p", "custom_library_name", "--", "cargo", "check"]), &workspace).expect("selection");
    let error = selection.resolve(&workspace).expect_err("a target name is not a package selector");
    assert_eq!(
        error.to_string(),
        "package selector `custom_library_name` did not match any workspace member"
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native two-mode dispatch matrix repeats Clap/metadata setup; single root and exact-ID dispatch cases remain interpreted"
)]
fn command_dispatch_is_source_qualified_in_both_package_modes() {
    let checkout = "checkout with spaces";
    for (mode, label) in [(vec![], "alpha"), (vec!["--each-target", "lib"], "alpha::custom_library_name")] {
        let mut options = vec!["-p", "alpha@0.1.0", "--chdir", "--keep-going", "--jobs", "2", "--timeout", "3s"];
        options.extend(mode);
        options.extend([
            "--",
            "cargo",
            "check",
            "--offline",
            "-p",
            "{cargo-spec}",
            "legacy={spec}",
            "target={name}",
        ]);
        let args = args(&options);
        let mut executions = 0;
        let code = run_workspace_with(
            &args,
            selection_without_files,
            |manifest| {
                assert_eq!(manifest, None);
                Ok(workspace(checkout, "literal-local-id"))
            },
            |plan, keep_going, jobs, timeout| {
                executions += 1;
                assert!(keep_going);
                assert_eq!(jobs.get(), 2);
                assert_eq!(timeout, Some(Duration::from_secs(3)));
                assert_eq!(
                    plan,
                    &Plan {
                        invocations: vec![Invocation {
                            label: Some(label.to_owned()),
                            argv: vec![
                                "cargo".to_owned(),
                                "check".to_owned(),
                                "--offline".to_owned(),
                                "-p".to_owned(),
                                "literal-local-id".to_owned(),
                                "legacy=alpha@0.1.0".to_owned(),
                                "target=alpha".to_owned(),
                            ],
                            work_dir: Some(checkout_path(checkout).join("local alpha")),
                        }],
                    }
                );
                Ok(ExitCode::from(17))
            },
        )
        .expect("scripted command dispatch");
        assert_eq!(executions, 1);
        assert_eq!(code, ExitCode::from(17));
    }
}

#[test]
#[cfg_attr(miri, ignore = "native Clap/metadata dispatch matrix")]
fn explicit_root_selection_does_not_dispatch_other_default_members() {
    let checkout = "checkout with spaces";
    let args = args(&[
        "-p",
        "root-package@0.1.0",
        "--",
        "cargo",
        "check",
        "--offline",
        "-p",
        "{cargo-spec}",
    ]);
    let mut executions = 0;
    let code = run_workspace_with(
        &args,
        selection_without_files,
        |manifest| {
            assert_eq!(manifest, None);
            let mut metadata = workspace_metadata(checkout, "literal-local-id");
            metadata["workspace_default_members"] = json!(["literal-local-id"]);
            let metadata: Metadata = from_value(metadata).expect("controlled root-package metadata");
            let workspace = Workspace::from_metadata(&metadata);
            assert_eq!(workspace.default_member_names, HashSet::from(["alpha".to_owned()]));
            assert_eq!(
                workspace
                    .members
                    .iter()
                    .find(|member| member.name == "root-package")
                    .expect("root package is a member")
                    .manifest_path,
                workspace.root_manifest_path,
            );
            Ok(workspace)
        },
        |plan, keep_going, jobs, timeout| {
            executions += 1;
            assert!(!keep_going);
            assert_eq!(jobs.get(), 1);
            assert_eq!(timeout, None);
            assert_eq!(
                plan,
                &Plan {
                    invocations: vec![Invocation {
                        label: Some("root-package".to_owned()),
                        argv: vec![
                            "cargo".to_owned(),
                            "check".to_owned(),
                            "--offline".to_owned(),
                            "-p".to_owned(),
                            "literal-root-id".to_owned(),
                        ],
                        work_dir: None,
                    }],
                }
            );
            Ok(ExitCode::SUCCESS)
        },
    )
    .expect("explicit root-package dispatch");
    assert_eq!(executions, 1);
    assert_eq!(code, ExitCode::SUCCESS);
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native relocation matrix repeats Clap/metadata setup; single root and exact-ID dispatch cases remain interpreted"
)]
fn portable_package_file_resolves_against_each_checkout_without_filesystem_mutation() {
    for (checkout, id) in [
        ("original checkout", "original literal ID"),
        ("relocated checkout", "relocated literal ID"),
    ] {
        let manifest = checkout_path(checkout).join("Cargo.toml");
        let args = args(&[
            "--manifest-path",
            manifest.to_str().expect("synthetic UTF-8 path"),
            "--package-file",
            "selection.txt",
            "--",
            "cargo",
            "check",
            "--offline",
            "-p",
            "{cargo-spec}",
            "--manifest-path",
            "{manifest}",
        ]);
        let mut reads = 0;
        let mut executions = 0;
        let code = run_workspace_with(
            &args,
            |args, workspace| {
                Selection::from_sources_with_reader(
                    workspace,
                    &args.packages,
                    &args.package_files,
                    args.workspace,
                    &args.exclude,
                    args.none,
                    |path| {
                        assert_eq!(path, Path::new("selection.txt"));
                        reads += 1;
                        Ok("\u{feff}alpha@0.1.0\r\n".as_bytes().to_vec())
                    },
                )
            },
            |path| {
                assert_eq!(path, Some(manifest.as_path()));
                Ok(workspace(checkout, id))
            },
            |plan, _, _, _| {
                executions += 1;
                assert_eq!(
                    plan,
                    &Plan {
                        invocations: vec![Invocation {
                            label: Some("alpha".to_owned()),
                            argv: vec![
                                "cargo".to_owned(),
                                "check".to_owned(),
                                "--offline".to_owned(),
                                "-p".to_owned(),
                                id.to_owned(),
                                "--manifest-path".to_owned(),
                                checkout_path(checkout).join("local alpha").join("Cargo.toml").display().to_string(),
                            ],
                            work_dir: None,
                        }],
                    }
                );
                Ok(ExitCode::SUCCESS)
            },
        )
        .expect("relocated selection");
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(reads, 1);
        assert_eq!(executions, 1);
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native removed-option matrix exercises Clap diagnostics; argument and selector parsing remain interpreted"
)]
fn aggregate_selection_options_are_not_exposed() {
    for option in ["--list-json", "--metadata-toolchain"] {
        let error = CargoCli::try_parse_from(["cargo", "each", option, "--", "cargo", "check"])
            .expect_err("aggregate selection APIs are outside the CLI surface");
        assert_eq!(error.kind(), ErrorKind::UnknownArgument, "{option}");
    }
    let error = CargoCli::try_parse_from(["cargo", "each"]).expect_err("execution requires a command");
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
}

fn dispatch_source_selection(
    checkout: &str,
    local_id: &str,
    options: &[&str],
    contents: &str,
    command: &[&str],
) -> Result<Vec<Invocation>, AppError> {
    let mut options = options.to_vec();
    options.push("--");
    options.extend_from_slice(command);
    let args = args(&options);
    let mut invocations = Vec::new();
    run_workspace_with(
        &args,
        |args, workspace| {
            Selection::from_sources_with_reader(
                workspace,
                &args.packages,
                &args.package_files,
                args.workspace,
                &args.exclude,
                args.none,
                |path| {
                    assert_eq!(path, Path::new("selection.txt"));
                    Ok(contents.as_bytes().to_vec())
                },
            )
        },
        |_| Ok(workspace(checkout, local_id)),
        |plan, _, _, _| {
            invocations.clone_from(&plan.invocations);
            Ok(ExitCode::SUCCESS)
        },
    )?;
    Ok(invocations)
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native input/output matrix repeats Clap/metadata setup; exact metadata ID cases retain interpreter coverage"
)]
fn source_selection_input_and_output_forms_are_independent() {
    let checkout = "checkout with spaces";
    let former_spec = expected_selector(checkout, "alpha");
    let id = format!("path+{former_spec}");
    for input in ["alpha@0.1.0", former_spec.as_str(), id.as_str()] {
        for (options, contents) in [(vec!["-p", input], ""), (vec!["--package-file", "selection.txt"], input)] {
            let mut once_options = options.clone();
            once_options.push("--once");
            for (token, value) in [("{packages}", "alpha@0.1.0"), ("{cargo-specs}", id.as_str())] {
                let invocations =
                    dispatch_source_selection(checkout, &id, &once_options, contents, &["cargo", "check", token]).expect("once selection");
                assert_eq!(invocations[0].argv, ["cargo", "check", "--package", value]);
            }
            let command = ["report", "{name}", "{spec}", "{cargo-spec}"];
            let invocations = dispatch_source_selection(checkout, &id, &options, contents, &command).expect("per-package selection");
            assert_eq!(invocations[0].argv, ["report", "alpha", "alpha@0.1.0", &id]);
            let mut target_options = options.clone();
            target_options.extend(["--each-target", "lib"]);
            let invocations = dispatch_source_selection(checkout, &id, &target_options, contents, &command).expect("per-target selection");
            assert_eq!(invocations[0].argv, ["report", "alpha", "alpha@0.1.0", &id]);
        }
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native validation matrix repeats Clap/metadata setup; package-file and selector unit tests retain interpreter coverage"
)]
fn opaque_metadata_ids_bypass_only_ordinary_file_selector_validation() {
    for id in ["alpha 0.1.0 (path+file:///old/checkout)", "opaque future metadata ID"] {
        for (options, contents) in [
            (vec!["-p", id, "--once"], ""),
            (vec!["--package-file", "selection.txt", "--once"], id),
        ] {
            let invocations = dispatch_source_selection("checkout", id, &options, contents, &["cargo", "check", "{cargo-specs}"])
                .expect("exact opaque metadata ID");
            assert_eq!(invocations[0].argv, ["cargo", "check", "--package", id]);
        }
        for options in [
            vec!["--package-file", "selection.txt", "--once"],
            vec!["--package-file", "selection.txt", "--none", "--once"],
            vec!["--package-file", "selection.txt", "--workspace", "--once"],
        ] {
            for (invalid, reason) in [
                (
                    "not a current metadata ID",
                    "leading, trailing, and embedded whitespace are not allowed",
                ),
                ("://", "invalid source-qualified URL: relative URL without a base"),
                ("1invalid://checkout", "invalid source-qualified URL: relative URL without a base"),
            ] {
                let error = dispatch_source_selection("checkout", id, &options, invalid, &["cargo", "check", "{cargo-specs}"])
                    .expect_err("malformed non-ID entries are still invalid");
                let cause = error.find_source::<InvalidPackageFileLineError>().expect("file syntax error");
                assert_eq!(cause.path, "selection.txt");
                assert_eq!(cause.line, 1);
                assert_eq!(cause.spec, invalid);
                assert_eq!(cause.reason, reason);
            }
        }
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native selection matrix repeats Clap/metadata setup; selection and plan unit tests retain interpreter coverage"
)]
fn cargo_specs_preserve_selection_policy_and_mixed_input_order() {
    let checkout = "checkout with spaces";
    let former_spec = expected_selector(checkout, "alpha");
    let id = format!("path+{former_spec}");
    let contents = format!("\u{feff}root-package@0.1.0\r\n{id}\r\n{former_spec}\r\nalpha@0.1.0\r\n");
    let command = ["cargo", "check", "{cargo-specs}"];
    let mixed = dispatch_source_selection(checkout, &id, &["--package-file", "selection.txt", "--once"], &contents, &command)
        .expect("mixed package file");
    assert_eq!(mixed[0].argv, ["cargo", "check", "--package", &id, "--package", "literal-root-id"]);
    assert_eq!(
        dispatch_source_selection(checkout, &id, &["--workspace", "--once"], "", &command).expect("workspace")[0].argv,
        ["cargo", "check", "--workspace"],
    );
    for options in [
        vec!["--workspace", "--exclude", id.as_str(), "--once"],
        vec!["--workspace", "--exclude", former_spec.as_str(), "--once"],
    ] {
        assert_eq!(
            dispatch_source_selection(checkout, &id, &options, "", &command).expect("source-qualified exclude")[0].argv,
            ["cargo", "check", "--package", "literal-root-id"],
        );
    }
    assert_eq!(
        dispatch_source_selection(checkout, &id, &["--workspace", "--filter", "not dep:alpha", "--once"], "", &command)
            .expect("filtered workspace")[0]
            .argv,
        ["cargo", "check", "--package", &id],
    );
    for options in [vec!["--none", "--once"], vec!["--package-file", "selection.txt", "--once"]] {
        assert_eq!(
            dispatch_source_selection(checkout, &id, &options, "", &command).expect("empty selection"),
            []
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "native Clap/metadata dispatch matrix")]
fn exact_metadata_id_selections_continue_through_all_inputs() {
    let id = "path+file:///checkout/alpha#alpha@0.1.0";
    for (options, contents) in [
        (vec!["-p", id, "-p", "literal-root-id", "--once"], String::new()),
        (
            vec!["--package-file", "selection.txt", "--once"],
            format!("literal-root-id\n{id}\n"),
        ),
    ] {
        let invocations = dispatch_source_selection("checkout", id, &options, &contents, &["cargo", "check", "{cargo-specs}"])
            .expect("all exact metadata IDs resolve");
        assert_eq!(
            invocations[0].argv,
            ["cargo", "check", "--package", id, "--package", "literal-root-id"],
        );
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "native stale-identity rejection matrix repeats Clap/metadata setup; selector resolution unit tests remain interpreted"
)]
fn source_selection_rejects_registry_and_stale_checkout_identities() {
    let id = "path+file:///original/alpha#alpha@0.1.0";
    for invalid in [
        "registry+https://github.com/rust-lang/crates.io-index#alpha@0.1.0",
        "path+file:///relocated/alpha#alpha@0.1.0",
        "file:///relocated/alpha#alpha@0.1.0",
    ] {
        for (options, contents) in [
            (vec!["-p", invalid, "--once"], ""),
            (vec!["--package-file", "selection.txt", "--once"], invalid),
        ] {
            let error = dispatch_source_selection("original checkout", id, &options, contents, &["cargo", "check", "{cargo-specs}"])
                .expect_err("not a current workspace member");
            let cause = error
                .find_source::<UnknownSelectorError>()
                .expect("workspace identity resolution error");
            assert_eq!(cause.selector, invalid);
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "native Clap/metadata dispatch matrix")]
fn metadata_id_file_inputs_are_not_split_as_name_version_specs() {
    let id = "path+file:///C:/checkout@branch@two/renamed#0.1.0";
    let invocations = dispatch_source_selection(
        "checkout",
        id,
        &["--package-file", "selection.txt", "--once"],
        id,
        &["cargo", "check", "{cargo-specs}"],
    )
    .expect("opaque metadata ID");
    assert_eq!(invocations[0].argv, ["cargo", "check", "--package", id]);
}
