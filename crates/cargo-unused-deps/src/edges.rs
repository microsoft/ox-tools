// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Portable identities and the per-consumer applicability rules.

use std::collections::{BTreeMap, BTreeSet};

use cargo_platform::{Cfg, Platform};
use ohno::IntoAppError;
use serde::{Deserialize, Serialize};

use crate::Result;

pub(super) fn canonical_set<'de, D, T>(deserializer: D) -> std::result::Result<BTreeSet<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Ord,
{
    let rows = Vec::<T>::deserialize(deserializer)?;
    if !rows.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(serde::de::Error::custom("expected a strictly ordered set"));
    }
    Ok(rows.into_iter().collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Kind {
    Normal,
    Dev,
    Build,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Role {
    Ordinary,
    Development,
    Build,
    Doctest,
}

impl Role {
    pub(super) fn admits(self, kind: Kind) -> bool {
        match self {
            Self::Ordinary => kind == Kind::Normal,
            Self::Development | Self::Doctest => matches!(kind, Kind::Normal | Kind::Dev),
            Self::Build => kind == Kind::Build,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Phase {
    Plain,
    AllTargets,
    Doctests,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub package: String,
    pub kind: Vec<String>,
    pub name: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Variant {
    pub target: Target,
    pub platform: Option<String>,
    pub profile: String,
    pub plan_profile: String,
    pub mode: String,
    #[serde(deserialize_with = "canonical_set")]
    pub features: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edge {
    pub alias: String,
    pub producer: Variant,
    pub public: bool,
    pub no_prelude: bool,
    pub no_unused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Job {
    pub consumer: Variant,
    pub edges: Vec<Edge>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Declaration {
    pub owner: String,
    pub manifest: String,
    pub name: String,
    pub kind: Kind,
    pub target: Option<String>,
    pub package: String,
    pub optional: bool,
    #[serde(deserialize_with = "canonical_set")]
    pub activators: BTreeSet<String>,
    pub default_features: bool,
    #[serde(deserialize_with = "canonical_set")]
    pub features: BTreeSet<String>,
    pub requirement: String,
    pub exclusion: Option<Exclusion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Exclusion {
    FeatureReference,
    PackageAllowed,
    WorkspaceAllowed,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Resolution {
    pub declaration: usize,
    pub producer: String,
    pub alias: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Slot {
    pub edge: Edge,
    pub members: Vec<usize>,
    pub unused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    pub id: String,
    pub phase: Phase,
    pub job: Job,
    pub test_harness: bool,
    pub test_compilation: bool,
    #[serde(deserialize_with = "canonical_set")]
    pub lint_unused: BTreeSet<String>,
    pub slots: Vec<Slot>,
}

impl Observation {
    pub(super) fn role(&self) -> Result<Role> {
        let name = &self.job.consumer.target.name;
        if self.test_harness && !self.test_compilation {
            ohno::bail!("test harness {name} is not a test compilation");
        }
        let role = self.classify_role();
        match role {
            Role::Build if self.phase == Phase::Doctests || self.test_compilation => {
                ohno::bail!("build script {name} is not a test consumer");
            }
            Role::Development if self.phase == Phase::Plain => {
                ohno::bail!("development consumer {name} reported in plain phase");
            }
            _ => Ok(role),
        }
    }

    pub(super) fn classify_role(&self) -> Role {
        let kinds = &self.job.consumer.target.kind;
        if kinds.iter().any(|kind| kind == "custom-build") {
            Role::Build
        } else if self.phase == Phase::Doctests {
            Role::Doctest
        } else if self.test_compilation || kinds.iter().any(|kind| matches!(kind.as_str(), "test" | "example" | "bench")) {
            Role::Development
        } else {
            Role::Ordinary
        }
    }
}

pub(super) struct PlatformContext {
    pub tuple: String,
    pub cfg: Vec<Cfg>,
}

pub(super) type Platforms = BTreeMap<Option<String>, PlatformContext>;

pub(super) fn custom_target(path: &str) -> Option<&str> {
    let path = std::path::Path::new(path);
    path.extension().filter(|extension| extension.eq_ignore_ascii_case("json"))?;
    path.file_stem().and_then(std::ffi::OsStr::to_str)
}

pub(super) fn platform_key(target: Option<&str>) -> Result<Option<String>> {
    target
        .map(|target| {
            if custom_target(target).is_some() {
                let path = dunce::canonicalize(target).into_app_err("cannot resolve Cargo custom target specification")?;
                path.into_os_string()
                    .into_string()
                    .map_err(|path| ohno::app_err!("Cargo custom target specification path is not Unicode: {path:?}"))
            } else if target.is_empty() {
                Err(ohno::app_err!("empty Cargo target platform"))
            } else {
                Ok(target.to_owned())
            }
        })
        .transpose()
}

pub(super) fn platform_context<'a>(platforms: &'a Platforms, platform: Option<&str>) -> Result<&'a PlatformContext> {
    platforms.get(&platform_key(platform)?).ok_or_else(|| {
        ohno::app_err!("missing Cargo compiler cfg probe for compile kind {platform:?}; a compiler wrapper may have hidden it")
    })
}

#[derive(Clone, Copy)]
pub(super) struct Applicability<'a> {
    pub declarations: &'a [Declaration],
    pub resolve: &'a [Resolution],
    pub native: &'a str,
    pub cfg: &'a [Cfg],
    pub platforms: Option<&'a Platforms>,
}

impl Applicability<'_> {
    pub(super) fn active(&self, declaration: &Declaration) -> Result<bool> {
        Self::active_on(declaration, self.native, self.cfg)
    }

    pub(super) fn active_for(&self, declaration: &Declaration, platform: Option<&str>) -> Result<bool> {
        if let Some(platforms) = self.platforms {
            let context = platform_context(platforms, platform)?;
            Self::active_on(declaration, &context.tuple, &context.cfg)
        } else {
            self.active(declaration)
        }
    }

    fn active_on(declaration: &Declaration, tuple: &str, cfg: &[Cfg]) -> Result<bool> {
        declaration.target.as_deref().map_or(Ok(true), |target| {
            let platform = target
                .parse::<Platform>()
                .into_app_err(format!("unsupported Cargo platform {target}"))?;
            Ok(platform.matches(tuple, cfg))
        })
    }

    /// Validate applicability from the planned direct edges, not from compiler silence.
    pub(super) fn membership(&self, job: &Job, role: Role) -> Result<BTreeMap<Edge, Vec<usize>>> {
        let mut membership: BTreeMap<Edge, Vec<usize>> = BTreeMap::new();
        let mut aliases = BTreeSet::new();
        for edge in &job.edges {
            if !aliases.insert(&edge.alias) {
                ohno::bail!("ambiguous planned extern {} for {}", edge.alias, job.consumer.target.name);
            }
        }

        for (index, declaration) in self.declarations.iter().enumerate() {
            if declaration.owner != job.consumer.target.package
                || !role.admits(declaration.kind)
                || !self.active_for(declaration, job.consumer.platform.as_deref())?
            {
                continue;
            }
            if declaration.optional && declaration.activators.is_disjoint(&job.consumer.features) {
                continue;
            }
            let matching: Vec<_> = self
                .resolve
                .iter()
                .filter(|resolved| resolved.declaration == index)
                .flat_map(|resolved| {
                    job.edges
                        .iter()
                        .filter(|edge| edge.alias == resolved.alias && edge.producer.target.package == resolved.producer)
                })
                .collect();
            match matching.as_slice() {
                [] => ohno::bail!(
                    "plan has no applicable extern for {} {:?} {} in {}",
                    declaration.manifest,
                    declaration.kind,
                    declaration.name,
                    job.consumer.target.name
                ),
                [edge] => membership.entry((*edge).clone()).or_default().push(index),
                _ => ohno::bail!("ambiguous resolved declaration {} in {}", declaration.name, declaration.manifest),
            }
        }

        for (edge, members) in &membership {
            let first = &self.declarations[members[0]];
            if edge.no_unused && members.iter().any(|index| self.declarations[*index].exclusion.is_none()) {
                ohno::bail!("extern {} in {} is exempt from the compiler lint", edge.alias, first.manifest);
            }
            if members.iter().any(|index| self.declarations[*index].name != first.name) {
                ohno::bail!("different manifest aliases map to extern {} in {}", edge.alias, first.manifest);
            }
        }
        for edge in &job.edges {
            if !membership.contains_key(edge) && edge.producer.target.package != job.consumer.target.package {
                ohno::bail!(
                    "extern {} from {} has no applicable declaration in {}",
                    edge.alias,
                    edge.producer.target.package,
                    job.consumer.target.name
                );
            }
        }
        Ok(membership)
    }

    pub(super) fn validate(&self, observation: &Observation) -> Result<()> {
        let members = self.membership(&observation.job, observation.role()?)?;
        if !observation.slots.iter().map(|slot| (&slot.edge, &slot.members)).eq(members.iter()) {
            ohno::bail!(
                "extern slots or declaration membership do not match compiler job {}",
                observation.id
            );
        }
        let names = &observation.lint_unused;
        if names.iter().any(|name| {
            !(observation.job.edges.iter().any(|edge| edge.alias == *name)
                || name == "proc_macro" && observation.job.consumer.target.kind.iter().any(|kind| kind == "proc-macro"))
        }) || observation.slots.iter().any(|slot| slot.unused != names.contains(&slot.edge.alias))
        {
            ohno::bail!("unused extern diagnostics do not match compiler job {}", observation.id);
        }
        Ok(())
    }
}
