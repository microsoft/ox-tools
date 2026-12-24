// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs::File;
use std::io::ErrorKind;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use syn::visit::Visit;

use super::{Hints, error};
use crate::discover::SiteIdentity;
use crate::ops::{Selection, collect};
use crate::parse::SourceFile;
use crate::{HashSet, Result};

#[derive(Default)]
struct Conditional {
    uncertain: bool,
}

fn known_root(name: &str) -> bool {
    matches!(
        name,
        "std"
            | "core"
            | "alloc"
            | "bool"
            | "char"
            | "str"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
    )
}

impl<'ast> Visit<'ast> for Conditional {
    fn visit_item(&mut self, i: &'ast syn::Item) {
        let ident = match i {
            syn::Item::Mod(item) if crate::cfg::CfgSet::unconditional().test_gated(&item.attrs) => return,
            syn::Item::Fn(item) if crate::cfg::CfgSet::unconditional().test_gated(&item.attrs) => return,
            syn::Item::Mod(item) => Some(&item.ident),
            syn::Item::Type(item) => Some(&item.ident),
            syn::Item::Struct(item) => {
                self.uncertain |= matches!(item.fields, syn::Fields::Unit);
                Some(&item.ident)
            }
            syn::Item::Enum(item) => Some(&item.ident),
            syn::Item::Union(item) => Some(&item.ident),
            syn::Item::Trait(item) => Some(&item.ident),
            syn::Item::ExternCrate(item) => Some(item.rename.as_ref().map_or(&item.ident, |(_, ident)| ident)),
            _ => None,
        };
        self.uncertain |= ident.is_some_and(|ident| known_root(&ident.to_string()));
        syn::visit::visit_item(self, i);
    }

    fn visit_use_name(&mut self, i: &'ast syn::UseName) {
        self.uncertain |= i.ident == "self" || known_root(&i.ident.to_string());
    }

    fn visit_use_rename(&mut self, i: &'ast syn::UseRename) {
        self.uncertain |= known_root(&i.rename.to_string());
    }

    fn visit_use_glob(&mut self, _: &'ast syn::UseGlob) {
        self.uncertain = true;
    }

    fn visit_attribute(&mut self, i: &'ast syn::Attribute) {
        if i.path().is_ident("cfg") {
            self.uncertain |= !matches!(&i.meta, syn::Meta::List(list) if list.tokens.to_string() == "test");
        } else {
            self.uncertain |= i.path().is_ident("cfg_attr");
        }
    }

    fn visit_type_path(&mut self, i: &'ast syn::TypePath) {
        // Package declarations can enable Default-dependent mutants that a file-local scan cannot reproduce.
        let known = i.qself.is_none()
            && i.path.segments.first().is_some_and(|segment| {
                let name = segment.ident.to_string();
                known_root(&name) && (i.path.segments.len() == 1 || matches!(name.as_str(), "std" | "core" | "alloc"))
            });
        self.uncertain |= !known;
        syn::visit::visit_type_path(self, i);
    }

    fn visit_trait_bound(&mut self, _: &'ast syn::TraitBound) {
        self.uncertain = true;
    }

    fn visit_expr_struct(&mut self, i: &'ast syn::ExprStruct) {
        self.uncertain |= !i
            .path
            .segments
            .first()
            .is_some_and(|segment| matches!(segment.ident.to_string().as_str(), "std" | "core" | "alloc"));
        syn::visit::visit_expr_struct(self, i);
    }

    fn visit_expr_path(&mut self, i: &'ast syn::ExprPath) {
        self.uncertain |= i.path.segments.len() > 1
            && !i
                .path
                .segments
                .first()
                .is_some_and(|segment| known_root(&segment.ident.to_string()));
        syn::visit::visit_expr_path(self, i);
    }

    fn visit_expr_call(&mut self, i: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*i.func {
            self.uncertain |= !path
                .path
                .segments
                .first()
                .is_some_and(|segment| known_root(&segment.ident.to_string()));
        }
        syn::visit::visit_expr_call(self, i);
    }
}

impl Hints {
    pub(crate) fn cleaned(&self, root: &Utf8Path, errors: &[String]) -> Result<Self> {
        self.cleaned_with(root, errors, crate::paths::require_within, |path| {
            File::open(path).and_then(crate::discover::input::text)
        })
    }

    pub(super) fn cleaned_with(
        &self,
        root: &Utf8Path,
        errors: &[String],
        mut require_within: impl FnMut(&Utf8Path, &Utf8Path, &str) -> Result<Utf8PathBuf>,
        mut read_source: impl FnMut(&Utf8Path) -> std::io::Result<Option<String>>,
    ) -> Result<Self> {
        let mut files = HashSet::default();
        let mut ids = HashSet::default();
        let mut items = HashSet::default();
        let mut sites = HashSet::default();
        let mut uncertain = HashSet::default();
        let mut selection = Selection::parse("all").expect("all is a built-in mutator preset");
        selection.set_errors(errors.to_vec());
        let mut fallback = selection.clone();
        fallback.apply("!fn_value.stated").expect("fn_value.stated is a built-in mutator");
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
            require_within(&root.join(path), root, "a hints source file")?;
            let text = match read_source(&root.join(path)) {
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
            if conditional.uncertain {
                uncertain.insert(path.clone());
                // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "Uncertain files retain every exact hint and every referenced item/site below. Collecting their candidates cannot change cleanup results.")]
                continue;
            }
            // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Each pass is converted independently, and only its IDs, items and sites enter HashSet unions. Reversing these pure passes cannot change any retained hints.")]
            for selection in [&selection, &fallback] {
                let candidates = collect::collect_identities(&source, selection);
                // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "Cleanup consumes only mutant IDs, item paths and site identities. None includes the package name assigned by into_mutants.")]
                for mutant in collect::into_mutants(&source, "", candidates) {
                    ids.insert((path.clone(), mutant.id.clone()));
                    items.insert((path.clone(), mutant.item_path.to_string()));
                    sites.insert(SiteIdentity::from_mutant(&mutant));
                }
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
