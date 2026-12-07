// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use serde_json::{Value, json};

use super::*;

#[test]
fn classifies_version_precedence_not_api_compatibility() {
    use Classification::{Breaking, Compatible};
    for (old, new, expected) in [
        ("1.2.3", "2.0.0", Some(Breaking)),
        ("1.2.3", "1.3.0", Some(Compatible)),
        ("1.2.3", "1.2.4", Some(Compatible)),
        ("0.1.9", "0.2.0", Some(Breaking)),
        ("0.1.9", "0.1.10", Some(Compatible)),
        ("0.0.9", "0.0.10", Some(Breaking)),
        ("1.0.0-rc.2", "1.0.0-rc.10", Some(Breaking)),
        ("1.0.0-rc.2", "1.0.0", Some(Breaking)),
        ("1.0.0", "1.0.0-alpha", Some(Breaking)),
        ("2.0.0-rc.2", "1.0.0", Some(Breaking)),
        ("1.0.0-rc.10", "1.0.0-rc.2", Some(Breaking)),
        ("1.0.0-rc.2+old", "1.0.0-rc.2+new", None),
        ("1.0.0+build", "1.0.0", None),
    ] {
        assert_eq!(
            classify("peer", Some(&old.parse().unwrap()), &new.parse().unwrap(), "base").unwrap(),
            expected,
            "{old} -> {new}"
        );
    }
    let error = classify("peer", Some(&"1.0.10".parse().unwrap()), &"1.0.9".parse().unwrap(), "HEAD^").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Package 'peer' decreases from 1.0.10 to 1.0.9 against baseline 'HEAD^'")
    );
}

fn package(name: &str, version: &str, path: &str, publish: Option<&[&str]>) -> Value {
    json!({"id": format!("{path}#{name}@{version}"), "name": name, "manifest_path": path, "version": version, "publish": publish})
}

fn workspace(packages: &[Value]) -> Metadata {
    serde_json::from_value(json!({
        "workspace_root": "repo/ws",
        "packages": packages,
        "workspace_members": packages.iter().filter(|p| p["name"] != "dependency").map(|p| &p["id"]).collect::<Vec<_>>(),
    }))
    .unwrap()
}

#[test]
fn selects_publishable_members_by_name_and_preserves_complete_report_fields() {
    let baseline = workspace(&[
        package("one", "1.0.0+old", "repo/ws/before/Cargo.toml", None),
        package("enabled", "1.0.0", "repo/ws/enabled/Cargo.toml", Some(&[])),
        package("removed", "1.0.0", "repo/ws/gone/Cargo.toml", None),
    ]);
    let current = workspace(&[
        package("one", "1.0.1+new", "repo/ws/after/Cargo.toml", Some(&["company"])),
        package("enabled", "1.0.0", "repo/ws/enabled/Cargo.toml", None),
        package("new", "0.1.0", "repo/new/Cargo.toml", None),
        package("private", "2.0.0", "repo/ws/private/Cargo.toml", Some(&[])),
        package("dependency", "1.0.0", "repo/ws/dep/Cargo.toml", None),
    ]);
    let report = serde_json::to_value(select(&current, Some(&baseline), "main").unwrap()).unwrap();
    let candidates = report.as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.contains(&json!({
        "name":"one","manifest_path":"after/Cargo.toml","old_version":"1.0.0+old","new_version":"1.0.1+new","classification":"compatible"
    })));
    assert!(candidates.contains(&json!({
        "name":"new","manifest_path":"../new/Cargo.toml","old_version":null,"new_version":"0.1.0","classification":"new"
    })));
    assert!(select(&current, Some(&current), "HEAD").unwrap().is_empty());
    let initial = select(&current, None, "before-workspace").unwrap();
    assert_eq!(initial.len(), 3);
    assert!(
        initial
            .iter()
            .all(|c| c.classification == Classification::New && c.old_version.is_none())
    );
}

#[test]
#[cfg_attr(miri, ignore = "tests report file replacement on the host filesystem")]
fn empty_report_replaces_previous_output_in_a_new_directory() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("target").join("candidates.json");
    write_report(&path, b"[{\"name\":\"previous\"}]").unwrap();
    write_report(&path, b"[]\n").unwrap();
    assert_eq!(fs::read(path).unwrap(), b"[]\n");
}
