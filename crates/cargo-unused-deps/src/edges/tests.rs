// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

const TARGET: &str = "wasm32-unknown-unknown";

fn variant(package: &str, kinds: &[&str]) -> Variant {
    Variant {
        target: Target {
            package: package.into(),
            kind: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            crate_types: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            name: package.into(),
            source: format!("{package}/src/lib.rs"),
        },
        platform: None,
        profile: "dev".into(),
        plan_profile: "dev".into(),
        mode: "build".into(),
        features: BTreeSet::new(),
    }
}

fn edge(alias: &str, producer: &str) -> Edge {
    Edge {
        alias: alias.into(),
        producer: variant(producer, &["lib"]),
        public: false,
        no_prelude: false,
        no_unused: false,
    }
}

fn declaration(name: &str, kind: Kind) -> Declaration {
    Declaration {
        owner: "app".into(),
        manifest: "app/Cargo.toml".into(),
        name: name.into(),
        kind,
        target: None,
        package: name.into(),
        optional: false,
        activators: BTreeSet::new(),
        default_features: true,
        features: BTreeSet::new(),
        requirement: "*".into(),
        exclusion: None,
        missing_lib: false,
    }
}

fn resolved(declaration: usize, producer: &str, alias: &str) -> Resolution {
    Resolution {
        declaration,
        producer: producer.into(),
        alias: alias.into(),
    }
}

fn job(kinds: &[&str], edges: Vec<Edge>) -> Job {
    Job {
        consumer: variant("app", kinds),
        edges,
    }
}

fn observation(phase: Phase, kinds: &[&str], test_compilation: bool) -> Observation {
    Observation {
        id: "job".into(),
        phase,
        job: job(kinds, Vec::new()),
        test_harness: false,
        test_compilation,
        lint_unused: BTreeSet::new(),
        slots: Vec::new(),
    }
}

fn platforms() -> Platforms {
    let context = |tuple: &str, cfg: &str| PlatformContext {
        tuple: tuple.into(),
        cfg: vec![cfg.parse().unwrap()],
    };
    // Pairing `windows` with a wasm32 triple is intentional: it proves cfg matching uses the
    // probed cfg rather than the spelling of the target triple.
    BTreeMap::from([
        (None, context("x86_64-unknown-linux-gnu", "unix")),
        (Some(TARGET.into()), context(TARGET, "windows")),
    ])
}

fn applicability<'a>(declarations: &'a [Declaration], resolve: &'a [Resolution], platforms: &'a Platforms) -> Applicability<'a> {
    Applicability {
        declarations,
        resolve,
        platforms: Some(platforms),
    }
}

fn error<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn roles_admit_only_their_dependency_kinds() {
    for (role, admitted) in [
        (Role::Ordinary, [true, false, false]),
        (Role::Development, [true, true, false]),
        (Role::Doctest, [true, true, false]),
        (Role::Build, [false, false, true]),
    ] {
        let actual = [Kind::Normal, Kind::Dev, Kind::Build].map(|kind| role.admits(kind));
        assert_eq!(actual, admitted, "{role:?}");
    }
}

#[test]
fn consumer_roles_follow_target_kind_phase_and_test_compilation() {
    for (phase, kinds, test_compilation, expected) in [
        (Phase::Plain, &["lib"][..], false, Role::Ordinary),
        (Phase::Plain, &[], false, Role::Ordinary),
        (Phase::Plain, &["custom-build"], false, Role::Build),
        (Phase::AllTargets, &["custom-build"], false, Role::Build),
        (Phase::Doctests, &["lib"], false, Role::Doctest),
        (Phase::AllTargets, &["example"], false, Role::Development),
        (Phase::AllTargets, &["lib"], true, Role::Development),
    ] {
        let observation = observation(phase, kinds, test_compilation);
        assert_eq!(observation.role().unwrap(), expected, "{phase:?} {kinds:?} {test_compilation}");
    }
}

#[test]
fn contradictory_consumer_roles_are_rejected() {
    let build_doctest = observation(Phase::Doctests, &["custom-build"], false);
    assert!(error(build_doctest.role()).contains("is not a test consumer"));
    let build_test = observation(Phase::AllTargets, &["custom-build"], true);
    assert!(error(build_test.role()).contains("is not a test consumer"));
    let plain_test = observation(Phase::Plain, &["test"], false);
    assert!(error(plain_test.role()).contains("reported in plain phase"));
    let mut harness = observation(Phase::AllTargets, &["lib"], false);
    harness.test_harness = true;
    assert!(error(harness.role()).contains("is not a test compilation"));
}

#[test]
fn target_specific_declarations_follow_the_probed_platform() {
    let platforms = platforms();
    let untargeted = declaration("any", Kind::Normal);
    let windows = Declaration {
        target: Some("cfg(windows)".into()),
        ..declaration("windows", Kind::Normal)
    };
    let app = applicability(&[], &[], &platforms);
    assert!(app.active_for(&untargeted, None).unwrap());
    assert!(!app.active_for(&windows, None).unwrap());
    assert!(app.active_for(&windows, Some(TARGET)).unwrap());
    let unprobed = Applicability { platforms: None, ..app };
    assert!(unprobed.active_for(&untargeted, None).unwrap());
}

#[test]
fn target_specific_declarations_reject_missing_or_unsupported_platforms() {
    let platforms = platforms();
    let app = applicability(&[], &[], &platforms);
    let untargeted = declaration("any", Kind::Normal);
    assert!(error(app.active_for(&untargeted, Some("riscv64gc-unknown-none-elf"))).contains("missing Cargo compiler cfg probe"));
    let malformed = Declaration {
        target: Some("cfg(".into()),
        ..declaration("malformed", Kind::Normal)
    };
    assert!(error(app.active_for(&malformed, None)).contains("unsupported Cargo platform"));
    let windows = Declaration {
        target: Some("cfg(windows)".into()),
        ..declaration("windows", Kind::Normal)
    };
    let unprobed = Applicability { platforms: None, ..app };
    assert!(error(unprobed.active_for(&windows, None)).contains("missing Cargo compiler platforms"));
}

#[test]
fn membership_keeps_only_declarations_applicable_to_the_consumer() {
    let platforms = platforms();
    let declarations = [
        Declaration {
            owner: "other".into(),
            ..declaration("foreign", Kind::Normal)
        },
        declaration("dev_only", Kind::Dev),
        Declaration {
            target: Some("cfg(windows)".into()),
            ..declaration("windows_only", Kind::Normal)
        },
        Declaration {
            optional: true,
            activators: BTreeSet::from(["off".to_owned()]),
            ..declaration("disabled", Kind::Normal)
        },
        declaration("serde", Kind::Normal),
        Declaration {
            optional: true,
            activators: BTreeSet::from(["on".to_owned()]),
            ..declaration("enabled", Kind::Normal)
        },
    ];
    let resolve = [resolved(4, "serde", "serde"), resolved(5, "enabled", "enabled")];
    let app = applicability(&declarations, &resolve, &platforms);
    let mut job = job(
        &["lib"],
        vec![edge("serde", "serde"), edge("enabled", "enabled"), edge("app", "app")],
    );
    job.consumer.features.insert("on".into());
    let membership = app.membership(&job, Role::Ordinary).unwrap();
    assert_eq!(
        membership,
        BTreeMap::from([(edge("enabled", "enabled"), vec![5]), (edge("serde", "serde"), vec![4])])
    );
}

#[test]
fn membership_rejects_ambiguous_or_unmatched_externs() {
    let platforms = platforms();
    let declarations = [declaration("serde", Kind::Normal)];
    let resolve = [resolved(0, "serde", "serde")];
    let app = applicability(&declarations, &resolve, &platforms);

    let duplicated = job(&["lib"], vec![edge("serde", "serde"), edge("serde", "serde_fork")]);
    assert!(error(app.membership(&duplicated, Role::Ordinary)).contains("ambiguous planned extern"));
    let wrong_producer = job(&["lib"], vec![edge("serde", "serde_fork")]);
    assert!(error(app.membership(&wrong_producer, Role::Ordinary)).contains("plan has no applicable extern"));
    let undeclared = job(&["lib"], vec![edge("serde", "serde"), edge("extra", "extra")]);
    assert!(error(app.membership(&undeclared, Role::Ordinary)).contains("has no applicable declaration"));

    let targeted = [Declaration {
        target: Some("cfg(windows)".into()),
        ..declaration("serde", Kind::Normal)
    }];
    let unprobed = Applicability {
        declarations: &targeted,
        resolve: &resolve,
        platforms: None,
    };
    let planned = job(&["lib"], vec![edge("serde", "serde")]);
    assert!(error(unprobed.membership(&planned, Role::Ordinary)).contains("missing Cargo compiler platforms"));
}

#[test]
fn declarations_cargo_ignores_for_lacking_a_library_need_no_extern() {
    let platforms = platforms();
    let ignored = Declaration {
        missing_lib: true,
        ..declaration("tool", Kind::Normal)
    };
    let resolve = [resolved(1, "serde", "serde")];
    let job = job(&["lib"], vec![edge("serde", "serde")]);
    // Judging later declarations continues past it, and it joins no extern slot.
    let declarations = [ignored.clone(), declaration("serde", Kind::Normal)];
    let app = applicability(&declarations, &resolve, &platforms);
    assert_eq!(
        app.membership(&job, Role::Ordinary).unwrap(),
        BTreeMap::from([(edge("serde", "serde"), vec![1])])
    );

    // A library producer without its planned extern is still missing compiler evidence.
    let library = [
        Declaration {
            missing_lib: false,
            ..ignored
        },
        declaration("serde", Kind::Normal),
    ];
    let app = applicability(&library, &resolve, &platforms);
    assert!(error(app.membership(&job, Role::Ordinary)).contains("plan has no applicable extern for app/Cargo.toml Normal tool"));
}

#[test]
fn renamed_declarations_of_one_package_bind_to_their_own_externs() {
    let platforms = platforms();
    let declarations = [
        Declaration {
            package: "rand".into(),
            ..declaration("rand_old", Kind::Normal)
        },
        Declaration {
            package: "rand".into(),
            ..declaration("rand_new", Kind::Normal)
        },
    ];
    let resolve = [resolved(0, "rand", "rand_old"), resolved(1, "rand", "rand_new")];
    let app = applicability(&declarations, &resolve, &platforms);
    let job = job(&["lib"], vec![edge("rand_old", "rand"), edge("rand_new", "rand")]);
    assert_eq!(
        app.membership(&job, Role::Ordinary).unwrap(),
        BTreeMap::from([(edge("rand_new", "rand"), vec![1]), (edge("rand_old", "rand"), vec![0])])
    );
}

#[test]
fn one_extern_needs_consistent_names_and_lint_exemptions() {
    let platforms = platforms();
    let resolve = [resolved(0, "serde", "serde"), resolved(1, "serde", "serde")];
    let exempt = Edge {
        no_unused: true,
        ..edge("serde", "serde")
    };
    let excluded = |kind| Declaration {
        exclusion: Some(Exclusion::PackageAllowed),
        ..declaration("serde", kind)
    };
    let job_for = |edge: Edge| job(&["test"], vec![edge]);

    let renamed = [declaration("serde", Kind::Normal), declaration("serde_dev", Kind::Dev)];
    let app = applicability(&renamed, &resolve, &platforms);
    assert!(error(app.membership(&job_for(edge("serde", "serde")), Role::Development)).contains("different manifest aliases"));

    let partly_excluded = [excluded(Kind::Normal), declaration("serde", Kind::Dev)];
    let app = applicability(&partly_excluded, &resolve, &platforms);
    assert!(error(app.membership(&job_for(exempt.clone()), Role::Development)).contains("exempt from the compiler lint"));

    let not_excluded = [declaration("serde", Kind::Normal)];
    let app = applicability(&not_excluded, &resolve[..1], &platforms);
    assert!(error(app.membership(&job_for(exempt.clone()), Role::Ordinary)).contains("exempt from the compiler lint"));

    let all_excluded = [excluded(Kind::Normal), excluded(Kind::Dev)];
    let app = applicability(&all_excluded, &resolve, &platforms);
    assert_eq!(
        app.membership(&job_for(exempt.clone()), Role::Development).unwrap(),
        BTreeMap::from([(exempt, vec![0, 1])])
    );
}

#[test]
fn validation_matches_slots_and_unused_diagnostics_to_the_plan() {
    let platforms = platforms();
    let declarations = [declaration("extra", Kind::Normal), declaration("serde", Kind::Normal)];
    let resolve = [resolved(0, "extra", "extra"), resolved(1, "serde", "serde")];
    let app = applicability(&declarations, &resolve, &platforms);
    let valid = Observation {
        job: job(&["lib"], vec![edge("serde", "serde"), edge("extra", "extra")]),
        lint_unused: BTreeSet::from(["extra".to_owned()]),
        slots: vec![
            Slot {
                edge: edge("extra", "extra"),
                members: vec![0],
                unused: true,
            },
            Slot {
                edge: edge("serde", "serde"),
                members: vec![1],
                unused: false,
            },
        ],
        ..observation(Phase::Plain, &["lib"], false)
    };
    app.validate(&valid).unwrap();

    let mut missing_slot = valid.clone();
    missing_slot.slots.pop();
    assert!(error(app.validate(&missing_slot)).contains("extern slots or declaration membership"));

    let mut unknown_name = valid.clone();
    unknown_name.lint_unused.insert("ghost".into());
    assert!(error(app.validate(&unknown_name)).contains("unused extern diagnostics"));

    let mut unreported = valid.clone();
    unreported.lint_unused.clear();
    assert!(error(app.validate(&unreported)).contains("unused extern diagnostics"));

    let mut overreported = valid.clone();
    overreported.slots[1].unused = true;
    assert!(error(app.validate(&overreported)).contains("unused extern diagnostics"));

    let mut unplanned = valid;
    unplanned.job.edges.push(edge("rogue", "rogue"));
    assert!(error(app.validate(&unplanned)).contains("has no applicable declaration"));
}

#[test]
fn only_proc_macro_consumers_may_report_the_proc_macro_crate_unused() {
    let platforms = platforms();
    let app = applicability(&[], &[], &platforms);
    let reporting = |kinds: &[&str], name: &str| Observation {
        lint_unused: BTreeSet::from([name.to_owned()]),
        ..observation(Phase::Plain, kinds, false)
    };
    app.validate(&reporting(&["proc-macro"], "proc_macro")).unwrap();
    // A proc-macro example keeps the kind `example`; its crate type makes it a proc-macro crate.
    let mut example = Observation {
        phase: Phase::AllTargets,
        ..reporting(&["example"], "proc_macro")
    };
    assert!(error(app.validate(&example)).contains("unused extern diagnostics"));
    example.job.consumer.target.crate_types = vec!["proc-macro".into()];
    app.validate(&example).unwrap();
    for (kinds, name) in [(&["proc-macro"][..], "ghost"), (&["lib"], "proc_macro"), (&[], "proc_macro")] {
        let rejected = error(app.validate(&reporting(kinds, name)));
        assert!(rejected.contains("unused extern diagnostics"), "{kinds:?} {name}: {rejected}");
    }
}
