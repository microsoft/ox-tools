// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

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

fn cli(package: &str) -> Cli {
    Cli::try_parse_from(["cargo", SUBCOMMAND, "--manifest-path", "Cargo.toml", "--package", package]).expect("test CLI arguments are valid")
}

#[test]
fn package_file_reader_rejects_malformed_disk_input_before_checks_or_fixing() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/invalid.packages");
    let cli = Cli::try_parse_from([
        OsString::from("cargo"),
        SUBCOMMAND.into(),
        "--package-file".into(),
        path.as_os_str().to_owned(),
        "--fix".into(),
    ])
    .expect("package-file supports --fix");
    let error = run(cli).expect_err("the second fixture entry contains whitespace");
    assert_eq!(
        error.to_string(),
        format!(
            "invalid package spec in {} at line 2: \"not a package name\"; expected an exact package name or name@version, without whitespace, comments, glob patterns, or command-line tokens",
            path.display()
        )
    );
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
fn package_files_combine_with_direct_selectors_and_reject_unknown_members_before_fixing() {
    for file_spec in ["fixture@1.2.3", "missing"] {
        let result = run_with(
            Cli::try_parse_from([
                "cargo",
                SUBCOMMAND,
                "--package",
                "fixture",
                "--package-file",
                "required.packages",
                "--fix",
            ])
            .expect("direct and file selectors combine"),
            |_| Ok(format!("{file_spec}\n").into_bytes()),
            |_| Ok("resolved.toml".into()),
            |_| Ok(workspace(vec![package("fixture")])),
            |_, fix, _| {
                assert_eq!(file_spec, "fixture@1.2.3", "invalid selectors must stop before fixing");
                assert!(fix);
                Ok(ExitCode::SUCCESS)
            },
            |_, flags, workspace, selected, _| {
                assert_eq!(flags, ["--package", "[f]ixture"].map(OsString::from));
                assert_eq!(selected, &BTreeSet::from([workspace.packages[0].manifest_path.clone()]));
                Ok(false)
            },
        );
        if file_spec == "missing" {
            assert!(
                result
                    .expect_err("unknown file selectors must fail")
                    .to_string()
                    .contains("missing")
            );
        } else {
            assert_eq!(result.expect("file selection runs source checks"), ExitCode::SUCCESS);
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

fn write_manifest(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("fixture manifests have a parent")).expect("fixture directory exists");
    fs::write(path, text).expect("fixture manifest is writable");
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
    let cause = error
        .source()
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .expect("the injected canonicalization error is preserved");
    assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(cause.to_string(), "injected canonicalization failure");
}

#[test]
fn ancestor_resolution_skips_missing_and_nonworkspace_manifests_and_propagates_errors() {
    let directory = tempfile::tempdir().expect("fixture directory exists");
    let root = directory.path().canonicalize().expect("fixture directory is canonical");
    let root_manifest = root.join("Cargo.toml");
    let intermediate = root.join("nested").join("Cargo.toml");
    let member = root.join("nested").join("missing").join("member").join("Cargo.toml");
    write_manifest(&root_manifest, "[workspace]\n");
    write_manifest(&intermediate, "[package]\nname='intermediate'\nversion='0.1.0'\n");
    write_manifest(&member, "[package]\nname='member'\nversion='0.1.0'\n");
    let resolved = workspace_manifest_with(&member, |path| {
        assert_eq!(path, root_manifest);
        Ok(vec![root.join("unrelated").join("Cargo.toml"), member.clone()])
    })
    .expect("a later matching workspace is resolved");
    assert_eq!(resolved, root_manifest);
    let error = workspace_manifest_with(&member, |_| Err(ohno::app_err!("members unavailable")))
        .expect_err("member enumeration failure propagates");
    assert!(error.to_string().contains("members unavailable"), "{error}");
    assert_eq!(
        workspace_manifest_with(&root_manifest, |_| panic!("a root needs no enumeration")).expect("root is accepted"),
        root_manifest
    );
    write_manifest(&intermediate, "not valid toml ]");
    workspace_manifest_with(&member, |_| panic!("invalid ancestor stops enumeration")).expect_err("invalid ancestor propagates");
    workspace_manifest_with(&root.join("absent.toml"), |_| panic!("missing input stops enumeration"))
        .expect_err("missing input propagates");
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
fn empty_catalog_is_successful_without_member_enumeration() {
    let directory = tempfile::tempdir().expect("fixture directory exists");
    let manifest = directory.path().join("Cargo.toml");
    write_manifest(&manifest, "[workspace]\n");
    assert_eq!(
        catalog_check_with_hook(&manifest, false, false, |_| panic!("empty catalogs need no Cargo metadata"))
            .expect("an empty catalog is successful"),
        ExitCode::SUCCESS
    );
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

fn metadata(root: &Path, manifests: &[PathBuf]) -> cargo_metadata::Metadata {
    let packages = manifests.iter().enumerate().map(|(index, path)| serde_json::json!({
                        "name": format!("package{index}"), "version": "1.2.3", "id": format!("path+file:///fixture{index}#package{index}@1.2.3"),
                        "license": null, "license_file": null, "description": null, "source": null, "dependencies": [],
                        "targets": [{"kind":["bin"], "crate_types":["bin"], "name":"binary", "src_path":root.join("main.rs"), "edition":"2024", "doc":true, "doctest":false, "test":true},
                                    {"kind":["rlib", "bin"], "crate_types":["rlib"], "name":"library", "src_path":root.join("lib.rs"), "edition":"2024", "doc":true, "doctest":true, "test":true}],
                        "features": {}, "manifest_path": path, "metadata": {}, "publish": null,
                        "authors": [], "categories": [], "keywords": [], "readme": null, "repository": null,
                        "homepage": null, "documentation": null, "edition":"2024", "links":null, "default_run":null, "rust_version":null
                    })).collect::<Vec<_>>();
    serde_json::from_value(serde_json::json!({
        "workspace_members": packages.iter().map(|package| package["id"].clone()).collect::<Vec<_>>(),
        "workspace_default_members": [], "packages": packages, "resolve":null, "target_directory":root.join("target"),
        "workspace_root": root, "version":1, "metadata":{}
    }))
    .expect("the synthetic metadata follows Cargo's JSON format")
}

#[test]
fn workspace_materialization_preserves_targets_paths_allowlists_and_filesystem_errors() {
    let directory = tempfile::tempdir().expect("fixture directory exists");
    let root = directory.path();
    let manifest = root.join("Cargo.toml");
    let member = root.join("member").join("Cargo.toml");
    write_manifest(
        &manifest,
        "[workspace]\n[workspace.metadata.unused-deps]\nallowed=['root-allowed']\n",
    );
    write_manifest(
        &member,
        "[package]\nname='member'\nversion='1.2.3'\n[package.metadata.unused-deps]\nallowed=['member-allowed']\n[dependencies]\ndep='1'\n",
    );
    let workspace = workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), create_evidence_directory)
        .expect("valid metadata is materialized");
    assert_eq!(
        workspace.evidence_target_dir.path().parent(),
        Some(root.join("target").join("unused-deps").as_path())
    );
    assert!(
        workspace
            .evidence_target_dir
            .path()
            .file_name()
            .expect("run directory has a name")
            .to_string_lossy()
            .starts_with("run-")
    );
    assert_eq!(workspace.allowed, BTreeSet::from(["root-allowed".to_owned()]));
    assert_eq!(workspace.packages.len(), 1);
    assert_eq!(workspace.packages[0].manifest_path, member);
    assert_eq!(workspace.packages[0].declared[0].name, "dep");
    assert_eq!(workspace.packages[0].allowed, BTreeSet::from(["member-allowed".to_owned()]));
    workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), |_| {
        Err(std::io::Error::other("run directory unavailable"))
    })
    .err()
    .expect("run directory failure propagates");
    write_manifest(&member, "[package.metadata.unused-deps]\nallowed=123\n");
    workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), create_evidence_directory)
        .err()
        .expect("invalid package allowlist propagates");
    fs::remove_file(&member).expect("member fixture can be removed");
    workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), create_evidence_directory)
        .err()
        .expect("missing member manifest propagates");
    write_manifest(&manifest, "[workspace.metadata.unused-deps]\nallowed=123\n");
    workspace_from(&manifest, metadata(root, &[]), create_evidence_directory)
        .err()
        .expect("invalid root catalog propagates");
    fs::remove_file(&manifest).expect("root fixture can be removed");
    workspace_from(&manifest, metadata(root, &[]), create_evidence_directory)
        .err()
        .expect("missing root manifest propagates");
    write_manifest(&manifest, "[workspace]\n");
    fs::remove_dir_all(root.join("target")).expect("target fixture can be removed");
    fs::write(root.join("target"), "").expect("blocking target file exists");
    workspace_from(&manifest, metadata(root, &[]), create_evidence_directory)
        .err()
        .expect("evidence root creation failure propagates");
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

fn workspace(packages: Vec<verdict::Package>) -> Workspace {
    Workspace {
        packages,
        allowed: BTreeSet::new(),
        evidence_target_dir: tempfile::tempdir().expect("evidence directory exists"),
    }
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
fn run_preserves_all_error_boundaries_and_combines_catalog_and_source_findings() {
    for failing_stage in 0..5 {
        let result = run_with(
            cli(if failing_stage == 2 { "missing" } else { "fixture" }),
            |_| panic!("no package file was supplied"),
            |_| {
                if failing_stage == 0 {
                    Err(ohno::app_err!("root failed"))
                } else {
                    Ok("resolved.toml".into())
                }
            },
            |path| {
                assert_eq!(path, Path::new("resolved.toml"));
                if failing_stage == 1 {
                    Err(ohno::app_err!("workspace failed"))
                } else {
                    Ok(workspace(vec![package("fixture")]))
                }
            },
            |path, fix, require| {
                assert_eq!(path, Path::new("resolved.toml"));
                assert!(!fix);
                assert!(!require);
                if failing_stage == 3 {
                    Err(ohno::app_err!("catalog failed"))
                } else {
                    Ok(ExitCode::SUCCESS)
                }
            },
            |path, flags, workspace, selected, checks| {
                assert_eq!(path, Path::new("resolved.toml"));
                assert_eq!(flags, [OsString::from("--package"), OsString::from("[f]ixture"),]);
                assert_eq!(selected, &BTreeSet::from([workspace.packages[0].manifest_path.clone()]));
                assert_eq!(checks, []);
                Err(ohno::app_err!("source failed"))
            },
        );
        let error = result.expect_err("every injected stage failure propagates");
        let expected = ["root failed", "workspace failed", "missing", "catalog failed", "source failed"][failing_stage];
        assert!(error.to_string().contains(expected), "{error}");
    }
    for catalog_failed in [false, true] {
        for source_failed in [false, true] {
            let result = run_with(
                cli("fixture"),
                |_| panic!("no package file was supplied"),
                |_| Ok("resolved.toml".into()),
                |_| Ok(workspace(vec![package("fixture")])),
                |_, _, _| Ok(if catalog_failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }),
                |_, _, _, _, _| Ok(source_failed),
            )
            .expect("both check stages complete");
            assert_eq!(
                result,
                if catalog_failed || source_failed {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            );
        }
    }
}
