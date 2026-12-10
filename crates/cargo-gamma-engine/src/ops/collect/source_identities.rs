// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! File-labeled declaration graphs, kept separate for each crate root.

use std::collections::hash_map::Entry;

use super::default_identity::{Identities, Pending};
use crate::{HashMap, HashSet};

#[derive(Clone, Debug, Default)]
pub(super) struct Sources {
    pending: HashMap<String, Pending>,
    duplicates: HashSet<String>,
    roots: HashMap<String, Identities>,
    contexts: HashMap<String, Option<(String, Vec<String>)>>,
    pub(super) bound: bool,
}

impl Sources {
    pub(super) fn insert(&mut self, source: &str, identities: Pending) {
        let source = source.replace('\\', "/");
        if self.duplicates.contains(&source) {
            return;
        }
        match self.pending.entry(source) {
            Entry::Occupied(entry) => {
                let (source, _old) = entry.remove_entry();
                let _added = self.duplicates.insert(source);
            }
            Entry::Vacant(entry) => {
                let _inserted = entry.insert(identities);
            }
        }
    }

    pub(super) fn absorb(&mut self, other: Self) {
        for source in other.duplicates {
            let _old = self.pending.remove(&source);
            let _added = self.duplicates.insert(source);
        }
        for (source, identities) in other.pending {
            self.insert(&source, identities);
        }
    }

    pub(super) fn bind(&mut self, modules: &[(String, String, Vec<String>)]) {
        self.bound = true;
        let mut roots: HashMap<_, _> = core::mem::take(&mut self.roots)
            .into_iter()
            .map(|(root, identities)| (root, Pending::from(identities)))
            .collect();
        for (source, root, module) in modules {
            let source = source.replace('\\', "/");
            let root = root.replace('\\', "/");
            let Some(identities) = self.pending.get(&source) else { continue };
            roots.entry(root.clone()).or_default().absorb_at(identities, module);
            let _entry = self
                .contexts
                .entry(source)
                .and_modify(|context| *context = None)
                .or_insert_with(|| Some((root.clone(), module.clone())));
        }
        self.roots = roots.into_iter().map(|(root, identities)| (root, identities.finish())).collect();
        self.pending.clear();
    }

    pub(super) fn alias(&mut self, source: &str, alias: &str) {
        if let Some(context) = self.contexts.get(&source.replace('\\', "/")).cloned() {
            let _entry = self
                .contexts
                .entry(alias.replace('\\', "/"))
                .and_modify(|value| *value = None)
                .or_insert(context);
        }
    }

    pub(super) fn root(&self, source: &str) -> Option<&str> {
        self.contexts
            .get(&source.replace('\\', "/"))
            .and_then(Option::as_ref)
            .map(|(root, _)| root.as_str())
    }

    fn resolve(&self, source: &str, inline: &[String], path: &[String]) -> Option<(&Identities, Vec<String>)> {
        let (root, base) = self.contexts.get(&source.replace('\\', "/"))?.as_ref()?;
        let mut module = base.clone();
        module.extend_from_slice(inline);
        let mut path = path;
        match path.first()?.as_str() {
            "crate" => {
                module.clear();
                // #[gamma::skip(stmt.delete_assign, reason = "Sources::resolve still clears the base module for crate. Every consumer delegates to Identities::resolve_path/default_for/is_enum, whose common resolver strips crate itself, so retaining the marker resolves identically.", tag = "equivalent")]
                path = &path[
                // #[gamma::skip(literal.int_decrement, reason = "Sources::resolve still clears the base module for crate. Every consumer delegates to Identities::resolve_path/default_for/is_enum, whose common resolver strips crate itself, so retaining the marker resolves identically.", tag = "equivalent")]
                1..];
            }
            "self" => path = &path[1..],
            "super" => {
                while path.first().is_some_and(|name| name == "super") {
                    let _parent = module.pop()?;
                    path = &path[1..];
                }
            }
            _ => {}
        }
        module.extend_from_slice(path);
        Some((
            // #[gamma::skip(try.propagate_to_unwrap, reason = "Sources contexts are inserted only by bind (which first inserts the same root in roots) or alias (which copies an existing context). Later bind retains all old roots. Therefore a resolved context's root lookup cannot be None; panic_on_failure never changes a reachable outcome.", tag = "equivalent")]
            self.roots.get(root)?,
            module,
        ))
    }

    pub(super) fn default_for(&self, source: &str, inline: &[String], path: &[String]) -> Option<bool> {
        let (identities, path) = self.resolve(source, inline, path)?;
        identities.default_for(&path)
    }

    pub(super) fn method_absent(&self, source: &str, inline: &[String], path: &[String], name: &str) -> bool {
        self.resolve(source, inline, path)
            .is_some_and(|(identities, path)| identities.method_absent(&path, name))
    }

    pub(super) fn is_enum(&self, source: &str, inline: &[String], path: &[String]) -> bool {
        self.resolve(source, inline, path)
            .is_some_and(|(identities, path)| identities.is_enum(&path))
    }

    pub(super) fn enum_constructor(&self, source: &str, inline: &[String], owner: &[String], variant: &str) -> bool {
        self.resolve(source, inline, owner)
            .is_some_and(|(identities, owner)| identities.enum_constructor(&owner, variant))
    }

    pub(super) fn defines(&self, source: &str, inline: &[String], path: &[String]) -> bool {
        self.resolve(source, inline, path)
            .is_some_and(|(identities, path)| identities.resolve_path(&path).is_some())
    }

    pub(super) fn same_type(&self, source: &str, inline: &[String], left: &[String], right: &[String]) -> bool {
        let Some((identities, left)) = self.resolve(source, inline, left) else {
            return false;
        };
        let Some((_, right)) = self.resolve(source, inline, right) else {
            return false;
        };
        identities
            .resolve_path(&left)
            .is_some_and(|left| identities.resolve_path(&right).as_ref() == Some(&left))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::cfg::CfgSet;

    fn identities(source: &str) -> Pending {
        Pending::of(&syn::parse_file(source).unwrap(), &CfgSet::unconditional())
    }

    fn path(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).into()).collect()
    }

    #[test]
    fn p17_bound_local_glob_reexports_follow_physical_sources_without_cross_root_leakage() {
        let mut sources = Sources::default();
        sources.insert("lib.rs", identities("mod options; pub(crate) use options::*;"));
        sources.insert(
            "options.rs",
            identities(
                "pub(crate) struct ProbesOptions;
                 #[derive(Default)] pub struct Ready;
                 pub type Alias = ProbesOptions;",
            ),
        );
        sources.insert("consumer.rs", identities("use crate::ProbesOptions as Local;"));
        sources.insert("other.rs", identities("#[derive(Default)] struct ProbesOptions;"));
        sources.bind(&[
            ("lib.rs".into(), "lib.rs".into(), Vec::new()),
            ("options.rs".into(), "lib.rs".into(), path(&["options"])),
            ("consumer.rs".into(), "lib.rs".into(), path(&["consumer"])),
            ("other.rs".into(), "other.rs".into(), Vec::new()),
        ]);
        assert_eq!(sources.default_for("lib.rs", &[], &path(&["crate", "ProbesOptions"])), Some(false));
        assert_eq!(sources.default_for("consumer.rs", &[], &path(&["Local"])), Some(false));
        assert_eq!(sources.default_for("lib.rs", &[], &path(&["crate", "Ready"])), Some(true));
        assert_eq!(sources.default_for("other.rs", &[], &path(&["ProbesOptions"])), Some(true));
        assert!(sources.same_type("consumer.rs", &[], &path(&["Local"]), &path(&["crate", "options", "ProbesOptions"])));
        assert!(sources.same_type("lib.rs", &[], &path(&["Alias"]), &path(&["options", "ProbesOptions"])));
    }

    #[test]
    fn p17_rebinding_recomputes_globs_and_does_not_invent_missing_module_contents() {
        let mut sources = Sources::default();
        sources.insert("lib.rs", identities("mod options; pub use options::*;"));
        sources.bind(&[("lib.rs".into(), "lib.rs".into(), Vec::new())]);
        assert_eq!(sources.default_for("lib.rs", &[], &path(&["Shape"])), None);
        sources.insert("options.rs", identities("pub struct Shape;"));
        sources.bind(&[("options.rs".into(), "lib.rs".into(), path(&["options"]))]);
        assert_eq!(sources.default_for("lib.rs", &[], &path(&["Shape"])), Some(false));
        sources.bind(&[]);
        assert_eq!(sources.default_for("lib.rs", &[], &path(&["Shape"])), Some(false));

        sources.insert(
            "extra.rs",
            identities("pub struct Shape; implement_default!(crate::options::Shape);"),
        );
        sources.bind(&[("extra.rs".into(), "lib.rs".into(), path(&["extra"]))]);
        assert_eq!(sources.default_for("lib.rs", &[], &path(&["Shape"])), None);
    }

    #[test]
    fn a_third_duplicate_source_cannot_resurrect_declaration_evidence() {
        let mut sources = Sources::default();
        for definition in ["struct First;", "struct Second;", "#[derive(Default)] struct Third;"] {
            sources.insert("src\\lib.rs", identities(definition));
        }
        sources.bind(&[("src/lib.rs".into(), "src/lib.rs".into(), Vec::new())]);
        assert_eq!(sources.default_for("src/lib.rs", &[], &path(&["Third"])), None);
        assert!(!sources.defines("src/lib.rs", &[], &path(&["Third"])));
    }

    #[test]
    fn binding_normalizes_both_paths_skips_missing_inputs_and_consumes_each_pending_source_once() {
        let mut sources = Sources::default();
        sources.insert("src/lib.rs", identities("#[derive(Default)] struct Ready;"));
        let mappings = [
            ("missing.rs".into(), "root.rs".into(), Vec::new()),
            ("src\\lib.rs".into(), "root\\lib.rs".into(), Vec::new()),
        ];
        sources.bind(&mappings);
        assert!(sources.roots.contains_key("root/lib.rs"));
        assert_eq!(sources.default_for("src/lib.rs", &[], &path(&["Ready"])), Some(true));
        assert_eq!(sources.default_for("src/lib.rs", &[], &path(&["self", "Ready"])), Some(true));
        sources.bind(&mappings);
        assert_eq!(sources.default_for("src\\lib.rs", &[], &path(&["Ready"])), Some(true));
        assert_eq!(sources.default_for("missing.rs", &[], &path(&["Ready"])), None);
        assert_eq!(sources.default_for("src/lib.rs", &[], &[]), None);
    }

    #[test]
    fn labeled_roots_resolve_relative_paths_without_cross_crate_leakage() {
        let mut sources = Sources::default();
        sources.insert("src\\lib.rs", identities("#[derive(Default)] struct Root; enum Choice { A }"));
        sources.insert(
            "src\\child.rs",
            identities("use super::Root as Parent; type Alias = crate::Root; struct Local;"),
        );
        sources.insert("other.rs", identities("struct Root;"));
        sources.bind(&[
            ("src/lib.rs".into(), "src/lib.rs".into(), Vec::new()),
            ("src/child.rs".into(), "src/lib.rs".into(), path(&["child"])),
            ("other.rs".into(), "other.rs".into(), Vec::new()),
            ("absent.rs".into(), "src/lib.rs".into(), Vec::new()),
        ]);
        assert!(sources.bound);
        for name in ["Parent", "Alias"] {
            assert_eq!(sources.default_for("src\\child.rs", &[], &path(&[name])), Some(true));
            assert!(sources.same_type("src/child.rs", &[], &path(&[name]), &path(&["crate", "Root"])));
        }
        assert_eq!(sources.default_for("other.rs", &[], &path(&["Root"])), Some(false));
        assert!(sources.defines("src/lib.rs", &path(&["child"]), &path(&["self", "Local"])));
        assert!(sources.defines("src/child.rs", &[], &path(&["super", "Root"])));
        assert!(sources.is_enum("src/child.rs", &[], &path(&["crate", "Choice"])));
        assert!(!sources.is_enum("src/lib.rs", &[], &path(&["Root"])));
        assert!(!sources.defines("src/lib.rs", &[], &path(&["super", "Root"])));
        assert!(!sources.defines("src/lib.rs", &[], &[]));
        assert!(!sources.same_type("unknown.rs", &[], &path(&["Root"]), &path(&["Root"])));
        assert!(!sources.same_type("src/lib.rs", &[], &path(&["Root"]), &[]));
        assert!(!sources.same_type("src/lib.rs", &[], &path(&["Root"]), &path(&["Choice"])));
        sources.alias("src\\child.rs", "virtual\\child.rs");
        assert_eq!(sources.default_for("virtual/child.rs", &[], &path(&["Parent"])), Some(true));
        sources.alias("src/child.rs", "virtual/child.rs");
        assert!(!sources.defines("virtual/child.rs", &[], &path(&["Parent"])));
        sources.alias("missing.rs", "unused.rs");
        assert!(!sources.defines("unused.rs", &[], &path(&["Root"])));
    }

    #[test]
    fn duplicate_sources_and_bindings_fail_closed_even_after_absorption() {
        let mut left = Sources::default();
        left.insert("duplicate.rs", identities("struct First;"));
        left.insert("duplicate.rs", identities("struct Second;"));
        left.insert("duplicate.rs", identities("struct Third;"));
        left.insert("shared.rs", identities("struct Shared;"));
        let mut right = Sources::default();
        right.insert("shared.rs", identities("struct Different;"));
        right.insert("bad.rs", identities("struct Bad;"));
        right.insert("bad.rs", identities("struct Other;"));
        right.insert("unique.rs", identities("struct Unique;"));
        left.insert("bad.rs", identities("struct Old;"));
        left.absorb(right);
        left.bind(&[
            ("duplicate.rs".into(), "root".into(), Vec::new()),
            ("shared.rs".into(), "root".into(), Vec::new()),
            ("bad.rs".into(), "root".into(), Vec::new()),
            ("unique.rs".into(), "root".into(), Vec::new()),
            ("unique.rs".into(), "second".into(), Vec::new()),
        ]);
        for (file, name) in [
            ("duplicate.rs", "First"),
            ("shared.rs", "Shared"),
            ("bad.rs", "Old"),
            ("unique.rs", "Unique"),
        ] {
            assert!(!left.defines(file, &[], &path(&[name])), "{file}");
        }
    }

    #[test]
    fn rebinding_finishes_deferred_implementations_against_new_module_aliases() {
        let mut sources = Sources::default();
        sources.insert("implementation.rs", identities("impl Default for crate::actual::Alias {}"));
        sources.bind(&[("implementation.rs".into(), "root".into(), path(&["implementation"]))]);
        assert_eq!(
            sources.default_for("implementation.rs", &[], &path(&["crate", "actual", "Alias"])),
            None
        );

        sources.insert("actual.rs", identities("pub struct Actual; pub type Alias = Actual;"));
        sources.bind(&[("actual.rs".into(), "root".into(), path(&["actual"]))]);
        assert_eq!(sources.default_for("actual.rs", &[], &path(&["Actual"])), Some(true));
        assert_eq!(
            sources.default_for("implementation.rs", &[], &path(&["crate", "actual", "Alias"])),
            Some(true)
        );
        assert!(sources.same_type("actual.rs", &[], &path(&["Actual"]), &path(&["Alias"])));

        sources.bind(&[]);
        assert_eq!(sources.default_for("actual.rs", &[], &path(&["Alias"])), Some(true));
    }
}
