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

#[test]
fn linux_development_usage_cannot_cover_a_windows_only_member() {
    use crate::edges::{Declaration, Edge, Job, Kind, Observation, Phase, Slot, Target, Variant};

    let variant = |package: &str| Variant {
        target: Target {
            package: package.into(),
            kind: vec!["lib".into()],
            name: package.into(),
            source: "src/lib.rs".into(),
        },
        platform: None,
        profile: String::new(),
        plan_profile: String::new(),
        mode: "check".into(),
        features: BTreeSet::new(),
    };
    let edge = Edge {
        alias: "shared".into(),
        producer: variant("dep"),
        public: false,
        no_prelude: false,
        no_unused: false,
    };
    let observation = |phase, test_harness, members, unused| Observation {
        id: "0".into(),
        phase,
        test_harness,
        test_compilation: test_harness,
        job: Job {
            consumer: variant("owner"),
            edges: vec![edge.clone()],
        },
        lint_unused: if unused {
            BTreeSet::from(["shared".into()])
        } else {
            BTreeSet::new()
        },
        slots: vec![Slot {
            edge: edge.clone(),
            members,
            unused,
        }],
    };
    let common = Declaration {
        owner: "owner".into(),
        manifest: "Cargo.toml".into(),
        name: "shared".into(),
        kind: Kind::Normal,
        target: None,
        package: "dep".into(),
        optional: false,
        default_features: true,
        activators: BTreeSet::new(),
        features: BTreeSet::new(),
        requirement: "*".into(),
        exclusion: None,
    };
    let scoped = Declaration {
        target: Some("cfg(windows)".into()),
        ..common.clone()
    };
    let windows = ["windows".into()];
    let linux = ["unix".into()];
    let linux_jobs = [observation(Phase::AllTargets, true, vec![0], false)];
    for (plain_unused, expected_failure) in [(false, false), (true, true)] {
        let windows_jobs = [observation(Phase::Plain, false, vec![0, 1], plain_unused)];
        let failed = super::judge_matrix(
            &[common.clone(), scoped.clone()],
            [
                ("aarch64-pc-windows-msvc", windows.as_slice(), windows_jobs.iter()),
                ("x86_64-unknown-linux-gnu", linux.as_slice(), linux_jobs.iter()),
            ],
            &[crate::Check::Unused],
        )
        .unwrap();
        assert_eq!(failed, expected_failure);
    }
}
