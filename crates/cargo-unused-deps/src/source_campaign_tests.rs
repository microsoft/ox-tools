// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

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

fn write_manifest(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("fixture manifests have a parent")).expect("fixture directory exists");
    fs::write(path, text).expect("fixture manifest is writable");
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
