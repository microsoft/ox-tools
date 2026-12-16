// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

fn package(name: &str) -> Package {
    Package {
        name: name.to_owned(),
        version: "1.0.0".to_owned(),
        manifest_path: PathBuf::from(name).join("Cargo.toml"),
        declared: Vec::new(),
        allowed: BTreeSet::new(),
    }
}

#[test]
fn cargo_specs_are_exact_workspace_patterns() {
    assert_eq!(package("fixture").cargo_spec(), "[f]ixture");
    assert_eq!(package("café").cargo_spec(), "[c]afé");
}
