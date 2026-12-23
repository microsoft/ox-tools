// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::Check;
use crate::edges::{
    Applicability, Declaration, Edge, Exclusion, Job, Kind, Observation, Phase, PlatformContext, Platforms, Resolution, Slot, Target,
    Variant,
};
use crate::plan::CheckEvidence;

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

const OWNER: &str = "path+file:///ws#app@0.1.0";
const WINDOWS: &str = "x86_64-pc-windows-msvc";

fn declaration(name: &str, kind: Kind, target: Option<&str>) -> Declaration {
    Declaration {
        owner: OWNER.into(),
        manifest: "app/Cargo.toml".into(),
        name: name.into(),
        kind,
        target: target.map(Into::into),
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

fn variant(package: &str, kind: &str, platform: Option<&str>) -> Variant {
    Variant {
        target: Target {
            package: package.into(),
            kind: vec![kind.into()],
            crate_types: vec![kind.into()],
            name: kind.into(),
            source: "src/lib.rs".into(),
        },
        platform: platform.map(Into::into),
        profile: "dev".into(),
        plan_profile: "dev".into(),
        mode: "check".into(),
        features: BTreeSet::new(),
    }
}

fn slot(producer: &str, members: &[usize], unused: bool) -> Slot {
    Slot {
        edge: Edge {
            alias: producer.into(),
            producer: variant(producer, "lib", None),
            public: false,
            no_prelude: false,
            no_unused: false,
        },
        members: members.to_vec(),
        unused,
    }
}

fn observation(owner: &str, phase: Phase, kind: &str, platform: Option<&str>, slots: Vec<Slot>) -> Observation {
    Observation {
        id: "0".into(),
        phase,
        job: Job {
            consumer: variant(owner, kind, platform),
            edges: Vec::new(),
        },
        test_harness: false,
        test_compilation: false,
        lint_unused: BTreeSet::new(),
        slots,
    }
}

fn evidence(observed: Vec<Observation>) -> CheckEvidence {
    CheckEvidence {
        phase: Phase::Plain,
        expected: Vec::new(),
        harnesses: Vec::new(),
        observed,
    }
}

fn platforms() -> Platforms {
    BTreeMap::from([
        (
            None,
            PlatformContext {
                tuple: "x86_64-unknown-linux-gnu".into(),
                cfg: vec!["unix".parse().unwrap()],
            },
        ),
        (
            Some(WINDOWS.into()),
            PlatformContext {
                tuple: WINDOWS.into(),
                cfg: vec!["windows".parse().unwrap()],
            },
        ),
    ])
}

/// Judge one declaration and report whether it produced a finding.
fn judged(declaration: Declaration, observed: Vec<Observation>, docs: Vec<Observation>, active: &[usize]) -> bool {
    judge(&[declaration], observed, docs, active).unwrap()
}

fn judge(declarations: &[Declaration], observed: Vec<Observation>, docs: Vec<Observation>, active: &[usize]) -> crate::Result<bool> {
    let app = Applicability {
        declarations,
        resolve: &[],
        platforms: None,
    };
    let docs = [crate::doctests::Coverage {
        job: Job {
            consumer: variant(OWNER, "lib", None),
            edges: Vec::new(),
        },
        observed: docs,
    }];
    judge_ordinary(
        &app,
        &[(evidence(observed), platforms())],
        &docs,
        active.iter().copied().collect(),
        &[],
    )
}

#[test]
fn ordinary_judgment_skips_settled_declarations_but_judges_the_rest() {
    let lib = || vec![observation(OWNER, Phase::Plain, "lib", None, Vec::new())];
    let mut optional = declaration("optional", Kind::Normal, None);
    optional.optional = true;
    // An optional declaration without evidence must not stop judging later declarations.
    assert!(judge(&[optional, declaration("dep", Kind::Normal, None)], Vec::new(), Vec::new(), &[]).unwrap());

    // An already active declaration is not re-judged, so its target is never evaluated.
    let malformed = |kind| declaration("dep", kind, Some("cfg("));
    assert!(judged(malformed(Kind::Normal), lib(), Vec::new(), &[0]));
    // Otherwise a malformed target is reported for admitting and fallback consumers alike.
    for kind in [Kind::Normal, Kind::Dev] {
        let error = judge(&[malformed(kind)], lib(), Vec::new(), &[]).unwrap_err().to_string();
        assert!(error.contains("unsupported Cargo platform cfg("), "{error}");
    }
}

#[test]
fn the_summary_counts_findings_and_is_silent_without_any() {
    assert_eq!(summary(&[]), "");
    assert_eq!(summary(&["a".to_owned()]), "Found 1 dependency problem:\na\n");
    assert_eq!(summary(&["a".to_owned(), "b".to_owned()]), "Found 2 dependency problems:\na\nb\n");
}

#[test]
fn ordinary_judgment_activates_declarations_only_where_an_applicable_consumer_was_planned() {
    let unix = Some("cfg(unix)");
    let windows = Some("cfg(windows)");
    let lib = |platform| observation(OWNER, Phase::Plain, "lib", platform, Vec::new());
    let test = |platform| observation(OWNER, Phase::AllTargets, "test", platform, Vec::new());
    let build = || observation(OWNER, Phase::Plain, "custom-build", None, Vec::new());

    // Unconditional declarations without any consumer still apply.
    assert!(judged(declaration("dep", Kind::Normal, None), Vec::new(), Vec::new(), &[]));
    // An admitting consumer decides by its own platform.
    assert!(judged(declaration("dep", Kind::Normal, unix), vec![lib(None)], Vec::new(), &[]));
    assert!(!judged(declaration("dep", Kind::Normal, windows), vec![lib(None)], Vec::new(), &[]));
    assert!(judged(
        declaration("dep", Kind::Normal, windows),
        vec![lib(Some(WINDOWS))],
        Vec::new(),
        &[]
    ));
    // Without an admitting consumer, a non-build consumer's platform is the fallback.
    assert!(judged(declaration("dep", Kind::Dev, unix), vec![lib(None)], Vec::new(), &[]));
    assert!(!judged(declaration("dep", Kind::Dev, windows), vec![lib(None)], Vec::new(), &[]));
    assert!(!judged(declaration("dep", Kind::Dev, unix), vec![build()], Vec::new(), &[]));
    // Any admitting consumer overrides the fallback.
    assert!(!judged(
        declaration("dep", Kind::Dev, unix),
        vec![lib(None), test(Some(WINDOWS))],
        Vec::new(),
        &[]
    ));
    // Consumers of other packages are irrelevant.
    let foreign = observation("path+file:///ws#other@0.1.0", Phase::AllTargets, "test", None, Vec::new());
    assert!(!judged(declaration("dep", Kind::Dev, unix), vec![foreign], Vec::new(), &[]));
    // Build dependencies follow the host platform, never ordinary consumers.
    assert!(judged(declaration("dep", Kind::Build, unix), Vec::new(), Vec::new(), &[]));
    assert!(!judged(
        declaration("dep", Kind::Build, windows),
        vec![lib(Some(WINDOWS))],
        Vec::new(),
        &[]
    ));
    assert!(!judged(declaration("dep", Kind::Build, windows), vec![build()], Vec::new(), &[]));

    // Optional declarations need evidence or a prior activation.
    let mut optional = declaration("dep", Kind::Normal, None);
    optional.optional = true;
    assert!(!judged(optional.clone(), Vec::new(), Vec::new(), &[]));
    assert!(judged(optional.clone(), Vec::new(), Vec::new(), &[0]));
    let unused = vec![observation(OWNER, Phase::Plain, "lib", None, vec![slot("dep", &[0], true)])];
    assert!(judged(optional.clone(), unused, Vec::new(), &[]));
    let used = vec![observation(OWNER, Phase::Plain, "lib", None, vec![slot("dep", &[0], false)])];
    assert!(!judged(optional, used, Vec::new(), &[]));

    // Doctest evidence counts as development use.
    let doc = observation(OWNER, Phase::Doctests, "lib", None, vec![slot("dep", &[0], false)]);
    assert!(!judged(declaration("dep", Kind::Dev, None), Vec::new(), vec![doc], &[]));
}

#[test]
fn optional_declarations_without_an_extern_activate_where_a_consumer_enables_them() {
    let mut ignored = declaration("dep", Kind::Normal, None);
    ignored.optional = true;
    ignored.missing_lib = true;
    ignored.activators = BTreeSet::from(["dep".to_owned()]);
    let lib = |platform, features: &[&str]| {
        let mut row = observation(OWNER, Phase::Plain, "lib", platform, Vec::new());
        row.job.consumer.features = features.iter().map(|feature| (*feature).to_owned()).collect();
        row
    };

    // Cargo passes no extern, so an enabled declaration is unused rather than silently inactive.
    assert!(judged(ignored.clone(), vec![lib(None, &["other", "dep"])], Vec::new(), &[]));
    // A consumer without any activator, or on another platform, leaves it inactive.
    assert!(!judged(ignored.clone(), vec![lib(None, &["other"])], Vec::new(), &[]));
    let mut windows_only = ignored.clone();
    windows_only.target = Some("cfg(windows)".into());
    assert!(!judged(windows_only, vec![lib(None, &["dep"])], Vec::new(), &[]));
    // Without an enabling consumer, the unconditional fallback never activates an optional declaration.
    assert!(!judged(ignored.clone(), Vec::new(), Vec::new(), &[]));
    // An optional declaration Cargo does pass an extern for still activates only through its slots.
    ignored.missing_lib = false;
    assert!(!judged(ignored, vec![lib(None, &["dep"])], Vec::new(), &[]));
}

const NONE: [String; 0] = [];

fn findings_for(declaration: &Declaration, checks: &[Check], active: bool, consumers: Vec<(&str, Vec<Use>)>) -> Vec<String> {
    let used = consumers
        .into_iter()
        .map(|(producer, uses)| ((0, producer.to_owned()), uses.into_iter().collect()))
        .collect();
    let active = if active { BTreeSet::from([0]) } else { BTreeSet::new() };
    findings(std::slice::from_ref(declaration), checks, &active, &used)
}

#[test]
fn findings_classify_each_declaration_kind_by_its_strongest_use() {
    let normal = declaration("dep", Kind::Normal, None);
    let hint = " If only some platforms use it, declare it under [target.'cfg(...)'.dependencies] instead.";
    let unused = format!(
        "app [dependencies] dep: no compiled unit loaded it (app/Cargo.toml; producer); review whether to remove it from [dependencies].{hint}"
    );
    let misplaced = "app [dependencies] dep: only development units load it; review the normal scope (app/Cargo.toml; producer).";
    let one = |uses: Vec<Use>| vec![("producer", uses)];

    assert_eq!(findings_for(&normal, &[], true, one(vec![Use::Plain, Use::Development])), NONE);
    assert_eq!(
        findings_for(&normal, &[], true, one(vec![Use::OrdinaryDevConfig, Use::Development])),
        NONE
    );
    assert_eq!(findings_for(&normal, &[], true, one(vec![Use::Development])), [misplaced]);
    assert_eq!(findings_for(&normal, &[Check::Unused], true, one(vec![Use::Development])), NONE);
    assert_eq!(findings_for(&normal, &[], true, one(vec![Use::Build])), [unused.as_str()]);
    assert_eq!(findings_for(&normal, &[Check::Misplaced], true, one(Vec::new())), NONE);
    assert_eq!(
        findings_for(
            &normal,
            &[Check::Unused],
            true,
            vec![("other", vec![Use::Plain]), ("producer", Vec::new())]
        ),
        [unused]
    );

    let dev = declaration("dep", Kind::Dev, None);
    assert_eq!(findings_for(&dev, &[], true, one(vec![Use::Development])), NONE);
    assert_eq!(findings_for(&dev, &[], true, one(vec![Use::Plain])).len(), 1);
    let build = declaration("dep", Kind::Build, Some("cfg(unix)"));
    assert_eq!(findings_for(&build, &[], true, one(vec![Use::Build])), NONE);
    assert_eq!(
        findings_for(&build, &[], true, one(vec![Use::Development])),
        [
            "app [target.'cfg(unix)'.build-dependencies] dep: no compiled unit loaded it (app/Cargo.toml; producer); \
             review whether to remove it from [target.'cfg(unix)'.build-dependencies]."
        ]
    );
}

#[test]
fn findings_report_unloaded_declarations_unless_excluded_or_inactive() {
    let mut dev = declaration("dep", Kind::Dev, None);
    assert_eq!(
        findings_for(&dev, &[], true, Vec::new()),
        [
            "app [dev-dependencies] dep: no applicable compiled consumer loaded it (app/Cargo.toml). \
          If only some platforms use it, declare it under [target.'cfg(...)'.dev-dependencies] instead."
        ]
    );
    assert_eq!(findings_for(&dev, &[Check::Misplaced], true, Vec::new()), NONE);
    assert_eq!(findings_for(&dev, &[], false, Vec::new()), NONE);
    dev.exclusion = Some(Exclusion::PackageAllowed);
    assert_eq!(findings_for(&dev, &[], true, Vec::new()), NONE);

    let mut owned = declaration("dep", Kind::Normal, Some("cfg(unix)"));
    owned.owner = "path+file:///ws/app#0.1.0".into();
    assert_eq!(
        findings_for(&owned, &[], true, Vec::new()),
        ["path+file:///ws/app#0.1.0 [target.'cfg(unix)'.dependencies] dep: no applicable compiled consumer loaded it (app/Cargo.toml)."]
    );
    let declarations = [owned.clone(), owned];
    let used = BTreeMap::from([((1, "dep".to_owned()), BTreeSet::from([Use::Plain]))]);
    assert_eq!(findings(&declarations, &[], &BTreeSet::from([0, 1]), &used).len(), 1);
    assert!(report_findings(&declarations, &[], &BTreeSet::from([0, 1]), &used));
    assert!(!report_findings(&declarations, &[], &BTreeSet::new(), &used));
}

#[test]
fn recorded_uses_follow_the_phase_and_consumer_role() {
    let used_slot = |members: &[usize]| vec![slot("dep", members, false)];
    let observations = [
        observation(OWNER, Phase::Plain, "lib", None, used_slot(&[0])),
        observation(OWNER, Phase::AllTargets, "lib", None, used_slot(&[1])),
        observation(OWNER, Phase::AllTargets, "test", None, used_slot(&[2])),
        observation(OWNER, Phase::Doctests, "lib", None, used_slot(&[3])),
        observation(OWNER, Phase::Plain, "custom-build", None, used_slot(&[4])),
        observation(OWNER, Phase::Plain, "lib", None, vec![slot("dep", &[5, 6], true)]),
    ];
    let mut active = BTreeSet::new();
    let mut used = BTreeMap::new();
    record_uses(observations.iter(), &mut active, &mut used);
    assert_eq!(active, (0..7).collect::<BTreeSet<_>>());
    let expected = [
        BTreeSet::from([Use::Plain]),
        BTreeSet::from([Use::OrdinaryDevConfig]),
        BTreeSet::from([Use::Development]),
        BTreeSet::from([Use::Development]),
        BTreeSet::from([Use::Build]),
        BTreeSet::new(),
        BTreeSet::new(),
    ];
    for (index, expected) in expected.into_iter().enumerate() {
        assert!(used[&(index, "dep".to_owned())] == expected, "member {index}");
    }
}

#[test]
fn native_doctest_candidates_are_resolved_declarations_without_positive_ordinary_evidence() {
    let mut excluded = declaration("excluded", Kind::Normal, None);
    excluded.exclusion = Some(Exclusion::WorkspaceAllowed);
    let declarations = [
        declaration("used", Kind::Normal, None),
        declaration("silent", Kind::Normal, None),
        excluded,
        declaration("build", Kind::Build, None),
        declaration("dev", Kind::Dev, None),
        declaration("unresolved", Kind::Normal, None),
        declaration("partial", Kind::Normal, None),
    ];
    let resolve: Vec<_> = [(0, "p"), (1, "p"), (2, "p"), (3, "p"), (4, "p"), (6, "p"), (6, "q")]
        .into_iter()
        .map(|(declaration, producer)| Resolution {
            declaration,
            producer: producer.into(),
            alias: producer.into(),
        })
        .collect();
    let app = Applicability {
        declarations: &declarations,
        resolve: &resolve,
        platforms: None,
    };
    let observed = vec![observation(
        OWNER,
        Phase::Plain,
        "lib",
        None,
        vec![slot("p", &[0, 6], false), slot("q", &[0], false), slot("p", &[1], true)],
    )];
    let phases = [(evidence(observed), Platforms::new())];
    assert_eq!(native_doctest_candidates(&app, &phases, &[]), BTreeSet::from([1, 4, 6]));
    assert_eq!(
        native_doctest_candidates(&app, &phases, &[Check::Unused]),
        BTreeSet::from([1, 4, 6])
    );
    assert_eq!(
        native_doctest_candidates(&app, &phases, &[Check::Misplaced]),
        BTreeSet::from([1, 6])
    );
}

#[test]
fn platform_hints_apply_only_to_unconditional_declarations() {
    assert_eq!(platform_hint(Some("cfg(unix)"), "dependencies"), "");
    assert_eq!(
        platform_hint(None, "build-dependencies"),
        " If only some platforms use it, declare it under [target.'cfg(...)'.build-dependencies] instead."
    );
}
