// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs::File;
use std::io::ErrorKind;

use camino::{Utf8Component, Utf8Path};
use syn::visit::Visit;

use super::{Hints, error};
use crate::discover::SiteIdentity;
use crate::ops::{Selection, collect};
use crate::parse::SourceFile;
use crate::{HashSet, Result};

#[derive(Default)]
struct Conditional(bool);

impl<'ast> Visit<'ast> for Conditional {
    fn visit_attribute(&mut self, i: &'ast syn::Attribute) {
        if i.path().is_ident("cfg") {
            self.0 |= !matches!(&i.meta, syn::Meta::List(list) if list.tokens.to_string() == "test");
        } else {
            self.0 |= i.path().is_ident("cfg_attr");
        }
    }
}

impl Hints {
    pub(crate) fn cleaned(&self, root: &Utf8Path, errors: &[String]) -> Result<Self> {
        let mut files = HashSet::default();
        let mut ids = HashSet::default();
        let mut items = HashSet::default();
        let mut sites = HashSet::default();
        let mut uncertain = HashSet::default();
        let mut selection = Selection::parse("all").expect("all is a built-in mutator preset");
        selection.set_errors(errors.to_vec());
        let paths: HashSet<_> = self
            .mutants
            .iter()
            .map(|hint| &hint.file)
            .chain(self.generalized.items.iter().map(|hint| &hint.file))
            .chain(self.generalized.binaries.iter().map(|hint| &hint.file))
            .chain(self.generalized.reach.iter().map(|hint| &hint.site.file))
            .collect();
        for path in paths {
            if path.components().any(|part| !matches!(part, Utf8Component::Normal(_))) {
                uncertain.insert(path.clone());
                files.insert(path.clone());
                continue;
            }
            crate::paths::require_within(&root.join(path), root, "a hints source file")?;
            let text = match File::open(root.join(path)).and_then(crate::discover::input::text) {
                Ok(Some(text)) => text,
                Ok(None) => return Err(error!("`{path}` exceeds the source size limit while cleaning hints")),
                Err(cause) if cause.kind() == ErrorKind::NotFound => continue,
                Err(cause) => return Err(error!("could not read `{path}` while cleaning hints").caused_by(cause)),
            };
            files.insert(path.clone());
            let Ok(source) = SourceFile::parse(path.clone(), text) else {
                uncertain.insert(path.clone());
                continue;
            };
            let mut conditional = Conditional::default();
            conditional.visit_file(source.ast());
            if conditional.0 {
                uncertain.insert(path.clone());
                // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "Uncertain files retain every exact hint and every referenced item/site below. Collecting their candidates cannot change cleanup results.")]
                continue;
            }
            let candidates = collect::collect(&source, &selection);
            // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "Cleanup consumes only mutant IDs, item paths and site identities. None includes the package name assigned by into_mutants.")]
            for mutant in collect::into_mutants(&source, "", candidates) {
                ids.insert((path.clone(), mutant.id.clone()));
                items.insert((path.clone(), mutant.item_path.to_string()));
                sites.insert(SiteIdentity::from_mutant(&mutant));
            }
        }
        for hint in &self.generalized.items {
            if uncertain.contains(&hint.file) {
                items.insert((hint.file.clone(), hint.item.clone()));
            }
        }
        for hint in &self.generalized.reach {
            if uncertain.contains(&hint.site.file) {
                sites.insert(hint.site.clone());
            }
        }
        let mut cleaned = self.clone();
        cleaned
            .mutants
            .retain(|hint| uncertain.contains(&hint.file) || ids.contains(&(hint.file.clone(), hint.id.clone())));
        cleaned.generalized = Self::generalized_for_identities(&self.generalized, &files, &items, &sites);
        Ok(cleaned)
    }
}
