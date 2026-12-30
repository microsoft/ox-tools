// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Judging: folding compile evidence into verdicts for each declaration and each
//! producer it resolved to.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::detect::{Declared, Section};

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

pub(super) fn judge_ordinary(
    app: &crate::edges::Applicability<'_>,
    phases: &[(crate::plan::CheckEvidence, crate::edges::Platforms)],
    docs: &[crate::doctests::Coverage],
    mut active: BTreeSet<usize>,
    checks: &[crate::Check],
) -> crate::Result<bool> {
    use crate::edges::{Applicability, Kind, Role};

    for (index, declaration) in app.declarations.iter().enumerate() {
        // Optional declarations activate through their extern slots, except those Cargo passes no extern for: these
        // activate where an admitting consumer enables one of their features.
        if declaration.optional && !declaration.missing_lib || active.contains(&index) {
            continue;
        }
        let mut has_consumer = false;
        let mut eligible = false;
        // Fallback activity applies only when no observed consumer admits the declaration's kind;
        // an admitting consumer takes precedence. Build dependencies use host-platform evidence,
        // others the platforms of non-build consumers that do not admit them.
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
                let role = observation.classify_role();
                let platform = observation.job.consumer.platform.as_deref();
                if role.admits(declaration.kind) {
                    has_consumer = true;
                    let enabled = !declaration.optional || !declaration.activators.is_disjoint(&observation.job.consumer.features);
                    eligible |= enabled && app.active_for(declaration, platform)?;
                } else if declaration.kind != Kind::Build && role != Role::Build {
                    fallback |= app.active_for(declaration, platform)?;
                }
            }
        }
        if eligible || !declaration.optional && !has_consumer && fallback {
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
    );
    Ok(report_findings(app.declarations, checks, &active, &used))
}

fn record_uses<'a>(
    observations: impl Iterator<Item = &'a crate::edges::Observation>,
    active: &mut BTreeSet<usize>,
    used: &mut BTreeMap<(usize, String), BTreeSet<Use>>,
) {
    use crate::edges::{Phase, Role};

    for observation in observations {
        let role = observation.classify_role();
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
}

fn report_findings(
    declarations: &[crate::edges::Declaration],
    checks: &[crate::Check],
    active: &BTreeSet<usize>,
    used: &BTreeMap<(usize, String), BTreeSet<Use>>,
) -> bool {
    let findings = findings(declarations, checks, active, used);
    eprint!("{}", summary(&findings));
    !findings.is_empty()
}

/// The stderr report for `findings`, empty when there are none.
fn summary(findings: &[String]) -> String {
    if findings.is_empty() {
        return String::new();
    }
    let noun = if findings.len() == 1 { "problem" } else { "problems" };
    let mut report = format!("Found {} dependency {noun}:\n", findings.len());
    for finding in findings {
        report.push_str(finding);
        report.push('\n');
    }
    report
}

fn findings(
    declarations: &[crate::edges::Declaration],
    checks: &[crate::Check],
    active: &BTreeSet<usize>,
    used: &BTreeMap<(usize, String), BTreeSet<Use>>,
) -> Vec<String> {
    use crate::edges::Kind;
    let mut findings = Vec::new();
    for (index, declaration) in declarations.iter().enumerate() {
        let section = crate::dependency_section(match declaration.kind {
            Kind::Normal => Section::Normal,
            Kind::Dev => Section::Development,
            Kind::Build => Section::Build,
        });
        let table = crate::dependency_table(declaration.target.as_deref(), section);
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
            println!("{label}: not active in the configuration this run compiled.");
            continue;
        }
        let platform_hint = platform_hint(declaration.target.as_deref(), section);
        let mut covered = used.iter().filter(|((member, _), _)| *member == index).peekable();
        if covered.peek().is_none() && crate::Check::Unused.wanted(checks) {
            findings.push(format!(
                "{label}: no applicable compiled consumer loaded it ({}).{platform_hint}",
                declaration.manifest
            ));
        }
        for ((_, producer), use_) in covered {
            let verdict = match declaration.kind {
                Kind::Normal if use_.contains(&Use::Plain) => None,
                Kind::Normal if use_.contains(&Use::OrdinaryDevConfig) => {
                    println!("{label} ({producer}): ordinary use was observed only under --all-targets; no plain production witness.");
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
                        "{label}: no compiled unit loaded it ({}; {producer}); review whether to remove it from {table}.{platform_hint}",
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

/// Remedy for an unconditional declaration that only other platforms may use.
///
/// Evidence is never aggregated across hosts, so a dependency some platforms
/// need belongs in a target-specific table, which the checker then judges only
/// where its predicate is active.
fn platform_hint(target: Option<&str>, section: &str) -> String {
    if target.is_some() {
        return String::new();
    }
    format!(" If only some platforms use it, declare it under [target.'cfg(...)'.{section}] instead.")
}

/// What the evidence says about one declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// No unit that could have loaded it did.
    Unused,

    /// Declared as a normal dependency, but only development units use it.
    Misplaced,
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
