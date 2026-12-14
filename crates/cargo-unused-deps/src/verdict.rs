// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Judging: folding compile evidence into one verdict per declaration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::detect::{Declared, Section};
#[cfg(test)]
use crate::doctests::DoctestEvidence;
#[cfg(test)]
use crate::evidence::{Evidence, Scope};

pub(super) fn native_doctest_candidates(
    app: &crate::edges::Applicability<'_>,
    phases: &[(crate::plan::CheckEvidence, crate::edges::Platforms)],
    checks: &[crate::Check],
) -> BTreeSet<usize> {
    use crate::edges::Kind;
    let mut positive = BTreeSet::new();
    for job in phases.iter().flat_map(|(phase, _)| &phase.observed) {
        for slot in &job.slots {
            if !slot.unused {
                positive.extend(slot.members.iter().map(|member| (*member, &slot.edge.producer.target.package)));
            }
        }
    }
    let mut pending = BTreeSet::new();
    for (index, declaration) in app.declarations.iter().enumerate() {
        if declaration.exclusion.is_some()
            || declaration.kind == Kind::Build
            || declaration.kind == Kind::Dev && !crate::Check::Unused.wanted(checks)
        {
            continue;
        }
        if app
            .resolve
            .iter()
            .any(|resolved| resolved.declaration == index && !positive.contains(&(index, &resolved.producer)))
        {
            pending.insert(index);
        }
    }
    pending
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Use {
    Plain,
    OrdinaryDevConfig,
    Development,
    Build,
}

pub(super) fn judge_matrix<'a>(
    declarations: &[crate::edges::Declaration],
    legs: impl IntoIterator<Item = (&'a str, &'a [String], impl Iterator<Item = &'a crate::edges::Observation>)>,
    checks: &[crate::Check],
) -> crate::Result<bool> {
    use crate::edges::Applicability;

    let mut active = BTreeSet::new();
    let mut used: BTreeMap<(usize, String), BTreeSet<Use>> = BTreeMap::new();
    for (native, cfg, observations) in legs {
        let cfg = crate::audit::parse_cfg(cfg)?;
        let app = Applicability {
            declarations,
            resolve: &[],
            native,
            cfg: &cfg,
            platforms: None,
        };
        for (index, declaration) in declarations.iter().enumerate() {
            if !declaration.optional && app.active(declaration)? {
                active.insert(index);
            }
        }
        record_uses(observations, &mut active, &mut used)?;
    }
    Ok(report_findings(declarations, checks, &active, &used))
}

pub(super) fn judge_ordinary(
    app: &crate::edges::Applicability<'_>,
    phases: &[(crate::plan::CheckEvidence, crate::edges::Platforms)],
    docs: &[crate::doctests::Coverage],
    mut active: BTreeSet<usize>,
    checks: &[crate::Check],
) -> crate::Result<bool> {
    use crate::edges::{Applicability, Kind, Role};

    for (index, declaration) in app.declarations.iter().enumerate() {
        if declaration.optional || active.contains(&index) {
            continue;
        }
        let mut has_consumer = false;
        let mut eligible = false;
        let mut fallback = declaration.target.is_none();
        for (phase, platforms) in phases {
            let app = Applicability {
                platforms: Some(platforms),
                ..*app
            };
            if declaration.kind == Kind::Build {
                fallback |= app.active_for(declaration, None)?;
            }
            for observation in phase
                .observed
                .iter()
                .filter(|row| row.job.consumer.target.package == declaration.owner)
            {
                let role = observation.role()?;
                let platform = observation.job.consumer.platform.as_deref();
                if role.admits(declaration.kind) {
                    has_consumer = true;
                    eligible |= app.active_for(declaration, platform)?;
                } else if declaration.kind != Kind::Build && role != Role::Build {
                    fallback |= app.active_for(declaration, platform)?;
                }
            }
        }
        if eligible || !has_consumer && fallback {
            active.insert(index);
        }
    }

    let mut used = BTreeMap::new();
    record_uses(
        phases
            .iter()
            .flat_map(|(phase, _)| &phase.observed)
            .chain(docs.iter().flat_map(|row| &row.observed)),
        &mut active,
        &mut used,
    )?;
    Ok(report_findings(app.declarations, checks, &active, &used))
}

fn record_uses<'a>(
    observations: impl Iterator<Item = &'a crate::edges::Observation>,
    active: &mut BTreeSet<usize>,
    used: &mut BTreeMap<(usize, String), BTreeSet<Use>>,
) -> crate::Result<()> {
    use crate::edges::{Phase, Role};

    for observation in observations {
        let role = observation.role()?;
        for slot in &observation.slots {
            for &index in &slot.members {
                active.insert(index);
                let evidence = used.entry((index, slot.edge.producer.target.package.clone())).or_default();
                if !slot.unused {
                    evidence.insert(match (observation.phase, role) {
                        (Phase::Plain, Role::Ordinary) => Use::Plain,
                        (_, Role::Ordinary) => Use::OrdinaryDevConfig,
                        (_, Role::Development | Role::Doctest) => Use::Development,
                        (_, Role::Build) => Use::Build,
                    });
                }
            }
        }
    }
    Ok(())
}

fn report_findings(
    declarations: &[crate::edges::Declaration],
    checks: &[crate::Check],
    active: &BTreeSet<usize>,
    used: &BTreeMap<(usize, String), BTreeSet<Use>>,
) -> bool {
    let findings = matrix_findings(declarations, checks, active, used);
    if !findings.is_empty() {
        eprintln!(
            "Found {} dependency {}:",
            findings.len(),
            if findings.len() == 1 { "problem" } else { "problems" }
        );
        for finding in &findings {
            eprintln!("{finding}");
        }
    }
    !findings.is_empty()
}

fn matrix_findings(
    declarations: &[crate::edges::Declaration],
    checks: &[crate::Check],
    active: &BTreeSet<usize>,
    used: &BTreeMap<(usize, String), BTreeSet<Use>>,
) -> Vec<String> {
    use crate::edges::Kind;
    let mut findings = Vec::new();
    for (index, declaration) in declarations.iter().enumerate() {
        let table = crate::dependency_table(
            declaration.target.as_deref(),
            crate::dependency_section(match declaration.kind {
                Kind::Normal => Section::Normal,
                Kind::Dev => Section::Development,
                Kind::Build => Section::Build,
            }),
        );
        let owner = declaration
            .owner
            .rsplit_once('#')
            .and_then(|(_, id)| id.rsplit_once('@'))
            .map_or(declaration.owner.as_str(), |(name, _)| name);
        let label = format!("{owner} {table} {}", declaration.name);
        if declaration.exclusion.is_some() {
            continue;
        }
        if !active.contains(&index) {
            println!("{label}: outside the audited matrix.");
            continue;
        }
        let mut covered = used.iter().filter(|((member, _), _)| *member == index).peekable();
        if covered.peek().is_none() && crate::Check::Unused.wanted(checks) {
            findings.push(format!(
                "{label}: no applicable compiled consumer loaded it ({}).",
                declaration.manifest
            ));
        }
        for ((_, producer), use_) in covered {
            let verdict = match declaration.kind {
                Kind::Normal if use_.contains(&Use::Plain) => None,
                Kind::Normal if use_.contains(&Use::OrdinaryDevConfig) => {
                    println!("{label} ({producer}): used only in the all-targets ordinary configuration; no plain production witness.");
                    None
                }
                Kind::Normal if use_.contains(&Use::Development) => Some(Verdict::Misplaced),
                Kind::Dev if use_.contains(&Use::Development) => None,
                Kind::Build if use_.contains(&Use::Build) => None,
                _ => Some(Verdict::Unused),
            };
            match verdict {
                Some(Verdict::Unused) if crate::Check::Unused.wanted(checks) => {
                    findings.push(format!(
                        "{label}: no compiled unit loaded it ({}; {producer}); review whether to remove it from {table}.",
                        declaration.manifest
                    ));
                }
                Some(Verdict::Misplaced) if crate::Check::Misplaced.wanted(checks) => {
                    findings.push(format!(
                        "{label}: only development units load it; review the normal scope ({}; {producer}).",
                        declaration.manifest
                    ));
                }
                _ => {}
            }
        }
    }
    findings
}

/// What the evidence says about one declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// No unit that could have loaded it did.
    Unused,

    /// Declared as a normal dependency, but only development units use it.
    Misplaced,
}

/// One thing worth telling the user about.
#[derive(Debug, Clone)]
#[cfg(test)]
pub struct Finding {
    /// Package that declares it.
    pub package: String,

    /// Manifest that declares it.
    pub manifest_path: PathBuf,

    /// The declaration's key.
    pub name: String,

    /// Which table declared it.
    pub section: Section,

    /// Target-table predicate, or none for an unconditional declaration.
    pub target: Option<String>,

    /// What the evidence says.
    pub verdict: Verdict,
}

/// A package, as far as judging is concerned.
pub struct Package {
    /// Package name, for reporting.
    pub name: String,

    /// Package version, for resolving qualified selectors.
    pub version: String,

    /// Its manifest.
    pub manifest_path: PathBuf,

    /// Everything it declares.
    pub declared: Vec<Declared>,

    /// Package-local source-finding suppressions.
    pub allowed: BTreeSet<String>,

    /// Whether it has a library or proc-macro target, and so can have doctests.
    #[cfg(test)]
    pub has_doctests: bool,
}

impl Package {
    /// Cargo package pattern that selects only this workspace member.
    pub fn cargo_spec(&self) -> String {
        let first = self
            .name
            .chars()
            .next()
            .expect("Cargo metadata guarantees workspace package names are nonempty");
        let rest = &self.name[first.len_utf8()..];
        format!("[{first}]{rest}")
    }
}

/// Judge every declaration of every package against the evidence.
///
/// Two runs are needed, and they answer different questions. `plain` built
/// default targets only, so it can show production use even when Cargo compiled
/// one target with different feature sets. `all` built everything, and answers
/// "did anything use it".
///
/// `allowed` names are dropped before judging, so an allow-listed dependency
/// produces no finding of any kind.
#[cfg(test)]
pub fn judge(
    packages: &[Package],
    selected: &BTreeSet<PathBuf>,
    plain: &Evidence,
    all: &Evidence,
    doctests: &DoctestEvidence,
    allowed: &BTreeSet<String>,
) -> Vec<Finding> {
    let mut findings = Vec::new();

    for package in packages {
        // Transitive workspace dependencies can also produce artifacts. Only
        // roots resolved from the caller's package selectors are judged.
        if !selected.contains(&package.manifest_path) {
            continue;
        }

        let mut declarations_per_scope = BTreeMap::new();
        for declared in &package.declared {
            *declarations_per_scope
                .entry((declared.extern_name(), declared.section == Section::Build))
                .or_insert(0usize) += 1;
        }

        for declared in &package.declared {
            // Rustc reports the extern name, not the manifest declaration that
            // put it in scope. Normal and development declarations share the
            // same runtime extern in development units; build declarations use
            // a separate build-script target and can be judged independently.
            if declarations_per_scope.get(&(declared.extern_name(), declared.section == Section::Build)) != Some(&1) {
                continue;
            }
            if declared.feature_referenced || allowed.contains(&declared.name) || package.allowed.contains(&declared.name) {
                continue;
            }

            if let Some(verdict) = judge_one(package, declared, plain, all, doctests) {
                findings.push(Finding {
                    package: package.name.clone(),
                    manifest_path: package.manifest_path.clone(),
                    name: declared.name.clone(),
                    section: declared.section,
                    target: declared.target.clone(),
                    verdict,
                });
            }
        }
    }

    findings
}

/// Judge one declaration.
#[cfg(test)]
fn judge_one(package: &Package, declared: &Declared, plain: &Evidence, all: &Evidence, doctests: &DoctestEvidence) -> Option<Verdict> {
    let name = declared.extern_name();
    let manifest = package.manifest_path.as_path();
    let used_by_doctest = doctests.used(&package.manifest_path, &name);

    match declared.section {
        Section::Normal => {
            let always_in_scope = !declared.optional && declared.target.is_none();
            if plain.used_by_plain_unit(manifest, &name, always_in_scope) {
                None
            } else if used_by_doctest || all.used_by_any_unit(manifest, &name, Scope::Always) {
                Some(Verdict::Misplaced)
            } else {
                Some(Verdict::Unused)
            }
        }

        Section::Development => (used_by_doctest || all.used_by_any_unit(manifest, &name, Scope::DevelopmentOnly))
            .then_some(())
            .map_or(Some(Verdict::Unused), |()| None),

        Section::Build => all
            .used_by_build_script(manifest, &name)
            .then_some(())
            .map_or(Some(Verdict::Unused), |()| None),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn declaration(name: &str, section: Section) -> Declared {
        Declared {
            name: name.to_owned(),
            section,
            target: None,
            optional: false,
            feature_referenced: false,
        }
    }

    fn package(name: &str, declared: Vec<Declared>) -> Package {
        Package {
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            manifest_path: PathBuf::from(name).join("Cargo.toml"),
            declared,
            allowed: BTreeSet::new(),
            has_doctests: false,
        }
    }

    #[test]
    fn cargo_specs_are_exact_workspace_patterns() {
        assert_eq!(package("fixture", Vec::new()).cargo_spec(), "[f]ixture");
        assert_eq!(package("café", Vec::new()).cargo_spec(), "[c]afé");
    }

    #[test]
    fn skipped_packages_and_declarations_never_stop_later_findings() {
        let unselected = package("unselected", vec![declaration("first", Section::Normal)]);
        let selected = package(
            "selected",
            vec![
                declaration("ambiguous", Section::Normal),
                declaration("ambiguous", Section::Development),
                declaration("last", Section::Normal),
            ],
        );
        let selection = BTreeSet::from([selected.manifest_path.clone()]);
        let findings = judge(
            &[unselected, selected],
            &selection,
            &Evidence::default(),
            &Evidence::default(),
            &DoctestEvidence::default(),
            &BTreeSet::new(),
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].package, "selected");
        assert_eq!(findings[0].name, "last");
        assert_eq!(findings[0].verdict, Verdict::Unused);
    }

    #[test]
    fn each_exemption_skips_only_its_own_declaration() {
        for exemption in ["feature", "workspace", "package"] {
            let mut fixture = package(
                "fixture",
                vec![declaration("exempt", Section::Normal), declaration("last", Section::Normal)],
            );
            let mut allowed = BTreeSet::new();
            match exemption {
                "feature" => fixture.declared[0].feature_referenced = true,
                "workspace" => {
                    allowed.insert("exempt".to_owned());
                }
                "package" => {
                    fixture.allowed.insert("exempt".to_owned());
                }
                _ => unreachable!("the exemption table contains only supported exemptions"),
            }
            let selection = BTreeSet::from([fixture.manifest_path.clone()]);
            let findings = judge(
                &[fixture],
                &selection,
                &Evidence::default(),
                &Evidence::default(),
                &DoctestEvidence::default(),
                &allowed,
            );
            assert_eq!(findings.len(), 1, "{exemption}");
            assert_eq!(findings[0].name, "last", "{exemption}");
        }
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
}
