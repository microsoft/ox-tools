// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs;

use ohno::app_err;
use tempfile::TempDir;

use super::{
    CheckStage, WriteBackStep, catalog_check, catalog_check_with_hook, workspace_manifest_resolved_with, write_back, write_back_with_fault,
};
use crate::detect::parse_manifest;

#[test]
fn survivor_ancestor_search_does_not_reopen_the_supplied_package_manifest() {
    let input = std::path::Path::new("input-member/Cargo.toml");
    let canonical = std::path::Path::new("workspace/member/Cargo.toml");
    let enclosing = std::path::Path::new("workspace/Cargo.toml");
    let mut reads = Vec::new();
    let mut inspected = Vec::new();
    let result = workspace_manifest_resolved_with(
        input,
        |_| panic!("injected package documents are never workspaces"),
        |_| Ok(canonical.to_path_buf()),
        |path| {
            reads.push(path.to_path_buf());
            if path == canonical {
                return Err(app_err!("the package manifest disappeared after its first read"));
            }
            parse_manifest("[package]\nname='member'\nversion='0.1.0'\n", path)
        },
        |path| {
            inspected.push(path.to_path_buf());
            path == canonical || path == enclosing
        },
    )
    .unwrap();
    assert_eq!(result, input);
    assert_eq!(reads, [input, enclosing]);
    assert_eq!(inspected, [enclosing, std::path::Path::new("Cargo.toml")]);
}

fn write_member(path: &std::path::Path, name: &str, body: &str) {
    fs::create_dir_all(path.join("src")).expect("create member source directory");
    fs::write(path.join("src/lib.rs"), "").expect("write member source");
    fs::write(
        path.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n{body}"),
    )
    .expect("write member manifest");
}

#[test]
fn check_propagates_root_read_parse_and_catalog_errors() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let manifest = dir.path().join("Cargo.toml");

    let read_error = catalog_check(&manifest, false, false).expect_err("a missing root manifest must fail");
    assert!(read_error.to_string().contains("failed to read"), "unexpected error: {read_error}");

    fs::write(&manifest, "[workspace").expect("write malformed root manifest");
    let parse_error = catalog_check(&manifest, false, false).expect_err("malformed TOML must fail");
    assert!(
        parse_error.to_string().contains("failed to parse"),
        "unexpected error: {parse_error}"
    );

    fs::write(&manifest, "[workspace]\ndependencies = \"invalid\"\n").expect("write invalid catalog");
    let catalog_error = catalog_check(&manifest, false, false).expect_err("an invalid catalog must fail");
    assert!(
        catalog_error.to_string().contains("[workspace.dependencies] must be a table"),
        "unexpected error: {catalog_error}"
    );
}

#[test]
fn check_propagates_member_enumeration_errors() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let manifest = dir.path().join("Cargo.toml");
    fs::write(
        &manifest,
        "[workspace]\nmembers = [\"missing\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
    )
    .expect("write workspace");

    let error = catalog_check(&manifest, false, false).expect_err("invalid workspace membership must fail");

    assert!(
        error.to_string().contains("failed to enumerate the workspace members"),
        "unexpected error: {error}"
    );
}

#[test]
fn check_propagates_member_read_errors() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let manifest = dir.path().join("Cargo.toml");
    let member = dir.path().join("member");
    fs::write(
        &manifest,
        "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
    )
    .expect("write workspace");
    write_member(&member, "member", "");

    let error = catalog_check_with_hook(&manifest, false, false, |stage| {
        if stage == CheckStage::MembersEnumerated {
            fs::remove_file(member.join("Cargo.toml")).expect("remove member manifest");
        }
    })
    .expect_err("a disappearing member manifest must fail");

    assert!(error.to_string().contains("failed to read"), "unexpected error: {error}");
}

#[test]
fn check_propagates_membership_changes_before_fixing() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let manifest = dir.path().join("Cargo.toml");
    let member = dir.path().join("member");
    let newcomer = dir.path().join("newcomer");
    fs::write(
        &manifest,
        "[workspace]\nmembers = [\"*\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
    )
    .expect("write workspace");
    write_member(&member, "member", "");

    let error = catalog_check_with_hook(&manifest, true, false, |stage| {
        if stage == CheckStage::InheritanceCollected {
            write_member(&newcomer, "newcomer", "");
        }
    })
    .expect_err("changed workspace membership must abort the fix");

    assert!(
        error
            .to_string()
            .contains("workspace membership changed while the check was running"),
        "unexpected error: {error}"
    );
}

#[test]
fn check_propagates_write_back_errors() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let manifest = dir.path().join("Cargo.toml");
    let member = dir.path().join("member");
    fs::write(
        &manifest,
        "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
    )
    .expect("write workspace");
    write_member(&member, "member", "");

    let error = catalog_check_with_hook(&manifest, true, false, |stage| {
        if stage == CheckStage::MembersVerified {
            fs::write(
                &manifest,
                "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\ncompeting = \"1\"\n",
            )
            .expect("write competing edit");
        }
    })
    .expect_err("a competing edit must abort the fix");

    assert!(
        error.to_string().contains("changed on disk while the check was running"),
        "unexpected error: {error}"
    );
}

/// The unchanged-input guard cannot be driven from an integration test: the
/// window it protects is between the read and the write of a single run, so
/// forcing a change inside it would mean racing a child process. Exercised
/// directly instead.
#[test]
fn write_back_replaces_a_manifest_that_is_unchanged() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let path = dir.path().join("Cargo.toml");
    fs::write(&path, "original").expect("failed to seed the manifest");

    write_back(&path, "original", &[], "replacement").expect("an unchanged manifest is replaced");

    assert_eq!(fs::read_to_string(&path).expect("failed to read back"), "replacement");
}

#[test]
fn write_back_propagates_each_atomic_replacement_failure() {
    for step in [
        WriteBackStep::Resolve,
        WriteBackStep::Read,
        WriteBackStep::Metadata,
        WriteBackStep::Create,
        WriteBackStep::Write,
        WriteBackStep::Permissions,
        WriteBackStep::Persist,
    ] {
        let dir = TempDir::new().expect("failed to create temp dir");
        let path = dir.path().join("Cargo.toml");
        fs::write(&path, "original").expect("failed to seed the manifest");

        let error =
            write_back_with_fault(&path, "original", &[], "replacement", Some(step)).expect_err("injected I/O failures must be returned");

        assert_eq!(error.to_string(), format!("injected {step:?} failure"));
        assert_eq!(
            fs::read_to_string(&path).expect("failed to read back"),
            "original",
            "{step:?} failure must not replace the manifest"
        );
    }
}

#[test]
fn write_back_returns_real_resolve_and_read_errors() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let missing = dir.path().join("missing.toml");
    let resolve_error = write_back(&missing, "", &[], "replacement").expect_err("missing path must fail");
    assert!(
        resolve_error.to_string().contains("failed to resolve"),
        "unexpected error: {resolve_error}"
    );

    let read_error = write_back(dir.path(), "", &[], "replacement").expect_err("a directory is not a manifest");
    assert!(
        read_error.to_string().contains("failed to re-read"),
        "unexpected error: {read_error}"
    );
}

#[test]
fn write_back_refuses_a_manifest_that_changed_under_it() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let path = dir.path().join("Cargo.toml");
    fs::write(&path, "edited by someone else").expect("failed to seed the manifest");

    let error = write_back(&path, "original", &[], "replacement").expect_err("a changed manifest is refused");

    assert!(
        error.to_string().contains("changed on disk while the check was running"),
        "unexpected error: {error}"
    );
    assert_eq!(
        fs::read_to_string(&path).expect("failed to read back"),
        "edited by someone else",
        "the competing edit must survive"
    );
}

#[test]
fn write_back_refuses_a_member_manifest_that_changed_under_it() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let root = dir.path().join("Cargo.toml");
    let member = dir.path().join("member.toml");
    fs::write(&root, "original").expect("failed to seed the root manifest");
    fs::write(&member, "edited by someone else").expect("failed to seed the member manifest");
    let inputs = [crate::detect::ManifestInput {
        path: member,
        contents: "member original".to_owned(),
    }];

    let error = write_back(&root, "original", &inputs, "replacement").expect_err("a changed member manifest is refused");

    assert!(
        error.to_string().contains("changed on disk while the check was running"),
        "unexpected error: {error}"
    );
    assert_eq!(
        fs::read_to_string(&root).expect("failed to read back"),
        "original",
        "the root manifest must not be replaced"
    );
}

#[test]
fn write_back_refuses_a_member_manifest_that_disappeared() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let root = dir.path().join("Cargo.toml");
    let missing = dir.path().join("missing.toml");
    fs::write(&root, "original").expect("failed to seed the root manifest");
    let inputs = [crate::detect::ManifestInput {
        path: missing.clone(),
        contents: "member original".to_owned(),
    }];

    let error = write_back(&root, "original", &inputs, "replacement").expect_err("an unreadable member manifest is refused");

    assert!(
        error
            .to_string()
            .contains(&format!("failed to re-read {} before writing", missing.display())),
        "unexpected error: {error}"
    );
    assert_eq!(
        fs::read_to_string(&root).expect("failed to read back"),
        "original",
        "the root manifest must not be replaced"
    );
}
