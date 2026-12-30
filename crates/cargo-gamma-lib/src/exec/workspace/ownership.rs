// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Map guards to compiling packages. Preserve reporting links when compiler evidence is missing.

use camino::{Utf8Path, Utf8PathBuf};

use super::{CompilationOwnershipEvidence, Workspace, physical};
use crate::error::error;
use crate::{HashSet, Result};

impl Workspace {
    pub(super) fn compilation_evidence(&self) -> Result<std::sync::MutexGuard<'_, CompilationOwnershipEvidence>> {
        self.compilation_owners
            .lock()
            .map_err(|_poisoned| error!("compiler ownership update was interrupted"))
    }

    /// Accumulates owners by physical path, including empty entries for proven
    /// data-only inputs. Each check replaces the unavailable set so recovered
    /// packages stop relying on reporting fallback.
    pub(in crate::exec) fn remember_compilation_owners(&self, evidence: CompilationOwnershipEvidence) -> Result<()> {
        let resolved: Vec<_> = evidence
            .owners_by_file
            .into_iter()
            .map(|(path, packages)| (physical(&self.root.join(path)), packages))
            .collect();
        let mut owners = self.compilation_evidence()?;
        for (path, packages) in resolved {
            owners.owners_by_file.entry(path).or_default().extend(packages);
        }
        owners.packages_with_missing_dep_info = evidence.packages_with_missing_dep_info;
        Ok(())
    }

    pub(in crate::exec) fn compilation_packages<'a>(&self, paths: impl Iterator<Item = &'a Utf8Path>) -> Result<HashSet<String>> {
        let owners = self.compilation_evidence()?;
        let mut selected = HashSet::default();
        for path in paths {
            if let Some(packages) = owners.owners_by_file.get(&physical(&self.root.join(path))) {
                for package in packages {
                    // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "HashSet insertion already deduplicates packages; this guard only avoids cloning names selected by another file.")]
                    if !selected.contains(package) {
                        selected.insert(package.clone());
                    }
                }
            }
        }
        Ok(selected)
    }

    pub(in crate::exec) fn retain_guard_runtime_links<'a>(&self, guards: impl Iterator<Item = (&'a Utf8Path, &'a str)>) -> Result<()> {
        let owners = self.compilation_evidence()?;
        let packages = Self::guard_runtime_packages(&owners, guards, |path| physical(&self.root.join(path)));
        self.retain_runtime_links(&packages)
    }

    pub(super) fn guard_runtime_packages<'a, 'b: 'a>(
        owners: &'a CompilationOwnershipEvidence,
        guards: impl Iterator<Item = (&'b Utf8Path, &'b str)>,
        mut identify: impl FnMut(&Utf8Path) -> Utf8PathBuf,
    ) -> crate::HashSet<&'a str> {
        let mut packages = crate::HashSet::default();
        let mut seen = crate::HashMap::default();
        for (path, reporting) in guards {
            let known = *seen.entry(path).or_insert_with(|| {
                if let Some(compiled) = owners.owners_by_file.get(&identify(path)) {
                    packages.extend(compiled.iter().map(String::as_str));
                    true
                } else {
                    false
                }
            });
            if !known || owners.packages_with_missing_dep_info.contains(reporting) {
                packages.insert(reporting);
            }
        }
        packages
    }
}
