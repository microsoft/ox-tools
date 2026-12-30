// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Distinguish embedded data from compiled Rust sources. Keep compiler ownership
//! whenever an unresolved module or macro makes that distinction uncertain.

use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_gamma_engine::cfg::Verdict;
use proc_macro2::TokenTree;
use syn::punctuated::Punctuated;
use syn::visit_mut::VisitMut;
use syn::{LitStr, Meta, Token};

use crate::cfg::CfgSet;
use crate::discover::{
    block_local_module, declarations_in_with, has_conditional_path, identity, inclusion_names_in_items, resolved_declarations_with,
};
use crate::parse::exceeds_nesting_limit;
use crate::{HashMap, HashSet};

/// Removes and returns only dep-info paths proven to be data-only. Unavailable
/// or uncertain analysis leaves `sources` intact. Keep removed paths as explicit
/// evidence of non-compiling use, not as missing ownership.
pub(super) fn remove_embedded_data(
    entry: &str,
    root: &Utf8Path,
    sources: &mut HashSet<Utf8PathBuf>,
    graphs: &mut HashMap<Utf8PathBuf, Option<HashSet<Utf8PathBuf>>>,
) -> HashSet<Utf8PathBuf> {
    let entry = root.join(entry);
    // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "The graph always excludes the compiled entry from its data set, so scanning an entry-only dep-info list cannot remove anything.")]
    if sources.iter().all(|path| root.join(path) == entry) {
        return HashSet::default();
    }
    // Keep logical entry paths distinct: aliases can resolve different child modules.
    let Some(data) = graphs
        .entry(entry)
        .or_insert_with_key(|path| data_only_inputs(path, |source| fs::read_to_string(source)))
    else {
        return HashSet::default();
    };
    extract_data(sources, data, |path| identity(&root.join(path)))
}

fn extract_data(
    sources: &mut HashSet<Utf8PathBuf>,
    data: &HashSet<Utf8PathBuf>,
    mut identify: impl FnMut(&Utf8Path) -> Utf8PathBuf,
) -> HashSet<Utf8PathBuf> {
    if data.is_empty() {
        return HashSet::default();
    }
    sources.extract_if(|path| data.contains(&identify(path))).collect()
}

fn data_only_inputs(entry: &Utf8Path, read: impl FnMut(&Utf8Path) -> io::Result<String>) -> Option<HashSet<Utf8PathBuf>> {
    data_only_inputs_with(entry, read, identity, Utf8Path::is_file)
}

fn data_only_inputs_with(
    entry: &Utf8Path,
    mut read: impl FnMut(&Utf8Path) -> io::Result<String>,
    mut identify: impl FnMut(&Utf8Path) -> Utf8PathBuf,
    mut is_file: impl FnMut(&Utf8Path) -> bool,
) -> Option<HashSet<Utf8PathBuf>> {
    let mut pending = vec![(entry.to_owned(), entry.parent()?.to_owned())];
    let mut compiled = HashMap::default();
    let mut data = HashSet::default();
    let mut edges = Vec::new();
    let cfg = CfgSet::unconditional();
    while let Some((path, directory)) = pending.pop() {
        // An exact revisit ends a cycle. Logical aliases or different lookup
        // directories can select different children, so neither proves data-only use.
        if let Some((previous, base)) = compiled.insert(identify(&path), (path.clone(), directory.clone())) {
            if previous != path || base != directory {
                return None;
            }
            continue;
        }
        let text = read(&path).ok()?;
        if exceeds_nesting_limit(&text) {
            return None;
        }
        let mut ast = syn::parse_file(&text).ok()?;
        ActiveModules.visit_file_mut(&mut ast);
        if has_conditional_path(&ast.items) || block_local_module(&ast).is_some() {
            return None;
        }
        let (shadowed, aliases) = inclusion_names_in_items(&ast.items, &cfg);
        let mut embedded = EmbeddedInputs {
            base: path.parent()?,
            paths: HashSet::default(),
            shadowed,
            aliases: DataAliases::from_names(&aliases),
            cfg: &cfg,
        };
        embedded.visit_file_mut(&mut ast);
        if embedded.shadowed {
            return None;
        }
        data.extend(embedded.paths.iter().map(|path| identify(path)));
        let found = declarations_in_with(&path, &directory, &ast, &cfg, |target, beside| {
            if !is_file(target) {
                return false;
            }
            let child_directory = if beside {
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "The preceding is_file check excludes empty paths, bare prefixes and filesystem roots, the only paths without a parent.")]
                let Some(parent) = target.parent() else { return false };
                parent.to_owned()
            } else {
                target.with_extension("")
            };
            pending.push((target.to_owned(), child_directory));
            true
        });
        edges.push((path, found));
    }
    let edges = resolved_declarations_with(&edges, identify);
    if edges
        .iter()
        .flat_map(|(_, edges)| edges)
        .any(|declaration| declaration.target.is_none())
    {
        return None;
    }
    data.retain(|path| !compiled.contains_key(path));
    Some(data)
}

struct ActiveModules;

impl ActiveModules {
    fn keeps(item: &syn::Item) -> bool {
        match item {
            syn::Item::Mod(module) => configuration_allows(&module.attrs),
            _ => true,
        }
    }
}

impl VisitMut for ActiveModules {
    fn visit_file_mut(&mut self, i: &mut syn::File) {
        i.items.retain(Self::keeps);
        syn::visit_mut::visit_file_mut(self, i);
    }

    fn visit_item_mod_mut(&mut self, i: &mut syn::ItemMod) {
        if let Some((_, items)) = &mut i.content {
            items.retain(Self::keeps);
        }
        syn::visit_mut::visit_item_mod_mut(self, i);
    }

    fn visit_block_mut(&mut self, i: &mut syn::Block) {
        i.stmts.retain(|statement| match statement {
            syn::Stmt::Item(item) => Self::keeps(item),
            _ => true,
        });
        syn::visit_mut::visit_block_mut(self, i);
    }
}

#[derive(Clone, Copy)]
struct DataAliases {
    string: bool,
    bytes: bool,
}

impl DataAliases {
    fn from_names(names: &HashSet<String>) -> Self {
        Self {
            string: names.contains("include_str"),
            bytes: names.contains("include_bytes"),
        }
    }
}

struct EmbeddedInputs<'a> {
    base: &'a Utf8Path,
    paths: HashSet<Utf8PathBuf>,
    shadowed: bool,
    aliases: DataAliases,
    cfg: &'a CfgSet,
}

impl EmbeddedInputs<'_> {
    fn scoped_aliases(&mut self, shadowed: bool, aliases: &HashSet<String>, visit: impl FnOnce(&mut Self)) {
        let previous = self.aliases;
        let local = DataAliases::from_names(aliases);
        self.aliases.string |= shadowed || local.string;
        self.aliases.bytes |= shadowed || local.bytes;
        visit(self);
        self.aliases = previous;
    }
}

impl VisitMut for EmbeddedInputs<'_> {
    fn visit_meta_mut(&mut self, i: &mut Meta) {
        if let Meta::List(list) = i
            && list.path.is_ident("cfg_attr")
        {
            if let Ok(arguments) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) {
                let mut arguments = arguments.into_iter();
                if let Some(condition) = arguments.next()
                    && configuration_for_tokens(list.tokens.clone()).decide_meta(&condition) == Verdict::Yes
                {
                    for mut argument in arguments {
                        self.visit_meta_mut(&mut argument);
                    }
                }
            }
        } else {
            syn::visit_mut::visit_meta_mut(self, i);
        }
    }

    fn visit_item_mod_mut(&mut self, i: &mut syn::ItemMod) {
        if let Some((_, items)) = &i.content {
            let (shadowed, aliases) = inclusion_names_in_items(items, self.cfg);
            self.scoped_aliases(shadowed, &aliases, |this| syn::visit_mut::visit_item_mod_mut(this, i));
        } else {
            syn::visit_mut::visit_item_mod_mut(self, i);
        }
    }

    fn visit_block_mut(&mut self, i: &mut syn::Block) {
        let (shadowed, aliases) = inclusion_names_in_items(
            i.stmts.iter().filter_map(|statement| match statement {
                syn::Stmt::Item(item) => Some(item),
                _ => None,
            }),
            self.cfg,
        );
        self.scoped_aliases(shadowed, &aliases, |this| syn::visit_mut::visit_block_mut(this, i));
    }

    fn visit_item_macro_mut(&mut self, i: &mut syn::ItemMacro) {
        self.shadowed |= i
            .ident
            .as_ref()
            .is_some_and(|name| name == "include_str" || name == "include_bytes");
        syn::visit_mut::visit_item_macro_mut(self, i);
    }

    fn visit_macro_mut(&mut self, i: &mut syn::Macro) {
        let mut names = i.path.segments.iter();
        let builtin = match (names.next(), names.next(), names.next()) {
            (Some(name), None, None) => name.ident == "include_str" || name.ident == "include_bytes",
            (Some(root), Some(name), None) => {
                (root.ident == "std" || root.ident == "core") && (name.ident == "include_str" || name.ident == "include_bytes")
            }
            _ => false,
        };
        if builtin
            && let Ok(paths) = i.parse_body_with(Punctuated::<LitStr, Token![,]>::parse_terminated)
            && paths.len() == 1
        {
            self.shadowed |=
                self.aliases.string && i.path.is_ident("include_str") || self.aliases.bytes && i.path.is_ident("include_bytes");
            for path in paths {
                self.paths.insert(self.base.join(path.value()));
            }
            // Data macros must not become unresolved source-inclusion edges.
            i.path = syn::parse_quote!(gamma_embedded_data);
        }
    }
}

fn configuration_allows(attrs: &[syn::Attribute]) -> bool {
    let cfg = configuration_for_tokens(
        attrs
            .iter()
            .filter_map(|attr| attr.meta.require_list().ok())
            .flat_map(|list| list.tokens.clone()),
    );
    let mut pending: Vec<_> = attrs.iter().map(|attr| attr.meta.clone()).collect();
    while let Some(meta) = pending.pop() {
        let Ok(list) = meta.require_list() else { continue };
        if list.path.is_ident("cfg") {
            if let Ok(predicate) = list.parse_args::<Meta>()
                && cfg.decide_meta(&predicate) == Verdict::No
            {
                return false;
            }
        } else if list.path.is_ident("cfg_attr")
            && let Ok(arguments) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        {
            let mut arguments = arguments.into_iter();
            if let Some(condition) = arguments.next()
                && cfg.decide_meta(&condition) == Verdict::Yes
            {
                pending.extend(arguments);
            }
        }
    }
    true
}

fn configuration_for_tokens(tokens: impl IntoIterator<Item = TokenTree>) -> CfgSet {
    let mut pending: Vec<_> = tokens.into_iter().collect();
    let mut unknown = HashSet::default();
    while let Some(token) = pending.pop() {
        match token {
            TokenTree::Ident(name) => {
                unknown.insert(name.to_string());
            }
            TokenTree::Group(group) => pending.extend(group.stream()),
            _ => {}
        }
    }
    CfgSet::parse(
        // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "Every predicate name in these attributes is explicitly undecided, so names parsed into the initial set cannot affect any verdict.")]
        "",
    )
    .with_undecided(unknown)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn lexical_identity(path: &Utf8Path) -> Utf8PathBuf {
        let mut normalized = Utf8PathBuf::new();
        for component in path.components() {
            match component {
                camino::Utf8Component::CurDir => {}
                camino::Utf8Component::ParentDir => {
                    normalized.pop();
                }
                _ => normalized.push(component.as_str()),
            }
        }
        normalized
    }

    fn graph(entry: &str, files: &[(&str, &str)]) -> Option<HashSet<Utf8PathBuf>> {
        graph_with_aliases(entry, files, &[])
    }

    #[test]
    fn no_embedded_inputs_need_no_dep_info_identity_lookups() {
        let mut sources = HashSet::from_iter([Utf8PathBuf::from("lib.rs")]);
        let removed = extract_data(&mut sources, &HashSet::default(), |_| panic!("no embedded inputs to compare"));
        assert!(removed.is_empty());
        assert!(sources.contains(Utf8Path::new("lib.rs")));
    }

    #[test]
    fn dep_info_can_name_only_the_embedded_input() {
        let directory = crate::testing::workdir("embedded-input-");
        let root = Utf8Path::from_path(directory.path()).unwrap();
        fs::write(root.join("lib.rs"), "const DATA: &str = include_str!(\"data.rs\");").unwrap();
        fs::write(root.join("data.rs"), "embedded").unwrap();
        let mut sources = HashSet::from_iter([Utf8PathBuf::from("data.rs")]);
        let removed = remove_embedded_data("lib.rs", root, &mut sources, &mut HashMap::default());
        assert_eq!(removed, HashSet::from_iter([Utf8PathBuf::from("data.rs")]));
        assert!(sources.is_empty());
    }

    #[test]
    fn raw_identifiers_only_lose_the_prefix_in_inferred_paths() {
        for (declaration, compiled, unrelated) in [
            ("mod r#type;", "type.rs", "r#type.rs"),
            ("mod r#type { mod child; }", "type/child.rs", "r#type/child.rs"),
            ("#[path=\"r#type.rs\"] mod r#type;", "r#type.rs", "type.rs"),
        ] {
            let source = format!("{declaration} const DATA: &str = include_str!(\"{compiled}\");");
            let files = [("lib.rs", source.as_str()), (compiled, ""), (unrelated, "")];
            assert!(graph("lib.rs", &files).unwrap().is_empty(), "{declaration}");
        }
    }

    #[test]
    fn literal_module_paths_resolve_children_beside_the_target() {
        let mut files = [
            (
                "lib.rs",
                "#[path=\"src/parts.rs\"] mod parts; const DATA: &str = include_str!(\"src/shared.rs\");",
            ),
            ("src/parts.rs", "mod shared;"),
            ("src/shared.rs", "pub fn guarded() {}"),
            ("src/parts/shared.rs", "pub fn unrelated() {}"),
        ];
        assert!(graph("lib.rs", &files).unwrap().is_empty());
        files[0].1 = "mod src { mod parts; } #[path=\"src/parts.rs\"] mod other;";
        assert!(graph("lib.rs", &files).is_none());
    }

    fn graph_with_aliases(entry: &str, files: &[(&str, &str)], aliases: &[(&str, &str)]) -> Option<HashSet<Utf8PathBuf>> {
        let root = Utf8Path::new("source-policy");
        let sources: crate::HashMap<_, _> = files.iter().map(|(path, text)| (root.join(path), *text)).collect();
        let identify = |path: &Utf8Path| {
            let path = lexical_identity(path);
            aliases
                .iter()
                .find(|(alias, _)| root.join(alias) == path)
                .map_or(path, |(_, target)| root.join(target))
        };
        data_only_inputs_with(
            &root.join(entry),
            |path| {
                sources
                    .get(&identify(path))
                    .map(|text| (*text).to_owned())
                    .ok_or_else(|| std::io::ErrorKind::NotFound.into())
            },
            identify,
            |path| sources.contains_key(&identify(path)),
        )
    }

    #[test]
    fn aliased_sources_resolve_children_from_their_logical_paths() {
        for (entry, files, aliases, expected) in [
            (
                "entry.rs",
                vec![
                    ("entry.rs", "mod alias; const DATA: &str = include_str!(\"alias/shared.rs\");"),
                    ("actual.rs", "mod shared;"),
                    ("alias/shared.rs", "pub fn guarded() {}"),
                    ("actual/shared.rs", "pub fn unrelated() {}"),
                ],
                vec![("alias.rs", "actual.rs")],
                HashSet::default(),
            ),
            (
                "entry.rs",
                vec![
                    ("elsewhere/actual.rs", "mod shared; const DATA: &str = include_str!(\"data.rs\");"),
                    ("shared.rs", "pub fn guarded() {}"),
                    ("elsewhere/shared.rs", "pub fn unrelated() {}"),
                ],
                vec![("entry.rs", "elsewhere/actual.rs")],
                HashSet::from_iter(["source-policy/data.rs".into()]),
            ),
        ] {
            assert_eq!(graph_with_aliases(entry, &files, &aliases).unwrap(), expected, "{aliases:?}");
        }
        assert!(
            graph_with_aliases(
                "entry.rs",
                &[("entry.rs", "mod first; mod second;"), ("actual.rs", ""),],
                &[("first.rs", "actual.rs"), ("second.rs", "actual.rs")],
            )
            .is_none()
        );
    }

    #[test]
    fn distinct_module_aliases_in_the_same_directory_keep_ownership_uncertain() {
        let entry = r#"#[path="first.rs"] mod first; #[path="second.rs"] mod second; const DATA: &str = include_str!("data.rs");"#;
        assert!(
            graph_with_aliases(
                "entry.rs",
                &[("entry.rs", entry), ("actual.rs", "")],
                &[("first.rs", "actual.rs"), ("second.rs", "actual.rs")],
            )
            .is_none()
        );
    }

    #[test]
    fn proven_active_conditional_metadata_contributes_data_inputs() {
        for attrs in [
            "#[cfg_attr(all(), doc = include_str!(\"data.rs\"))]",
            "#[cfg_attr(not(any()), doc = std::include_str!(\"data.rs\"))]",
            "#[cfg_attr(all(), cfg_attr(all(), doc = core::include_str!(\"data.rs\")))]",
            "#[cfg_attr(all(), doc = include_str!(\"data.rs\"), doc = include_str!(\"data.rs\"))]",
        ] {
            let source = format!("{attrs} pub fn value() {{}}");
            assert_eq!(
                graph("lib.rs", &[("lib.rs", &source)]).unwrap(),
                HashSet::from_iter(["source-policy/data.rs".into()]),
                "{attrs}"
            );
        }
        for attrs in [
            "#[cfg_attr(any(), doc = include_str!(\"data.rs\"))]",
            "#[cfg_attr(feature = \"unknown\", doc = include_str!(\"data.rs\"))]",
            "#[cfg_attr(not(feature = \"unknown\"), doc = include_str!(\"data.rs\"))]",
            "#[cfg_attr(all(), cfg_attr(feature = \"unknown\", doc = include_str!(\"data.rs\")))]",
        ] {
            let source = format!("{attrs} pub fn value() {{}}");
            assert!(graph("lib.rs", &[("lib.rs", &source)]).unwrap().is_empty(), "{attrs}");
        }
        for attrs in ["#[cfg_attr()]", "#[cfg_attr(all())]", "#[cfg_attr(all(), ???)]"] {
            let source = format!("{attrs} pub fn value() {{}}");
            assert!(graph("lib.rs", &[("lib.rs", &source)]).is_none(), "{attrs}");
        }
    }

    #[test]
    fn literal_data_inputs_are_excluded_but_unresolved_or_shadowed_inputs_are_not_guessed() {
        for source in [
            "const DATA: &str = include_str!(\"data.rs\");",
            "const DATA: &[u8] = include_bytes!(\"data.rs\");",
            "const DATA: &[u8] = core::include_bytes!(\"data.rs\",);",
            "fn data() -> &'static str { std::include_str!(\"data.rs\") }",
            "mod outer { pub const DATA: &str = include_str!(\"data.rs\"); }",
            "use core::marker::PhantomData; const DATA: &str = include_str!(\"data.rs\");",
            "mod outer { use core::marker::PhantomData; const DATA: &str = include_str!(\"data.rs\"); }",
        ] {
            let found = graph("lib.rs", &[("lib.rs", source)]).unwrap();
            assert_eq!(found, HashSet::from_iter(["source-policy/data.rs".into()]));
        }
        for source in [
            "mod std {} const DATA: &str = std::include_str!(\"data.rs\");",
            "mod outer { mod std {} const DATA: &str = std::include_str!(\"data.rs\"); }",
            "mod outer { mod core {} const DATA: &[u8] = core::include_bytes!(\"data.rs\"); }",
            "fn data() { mod std {} let value = std::include_str!(\"data.rs\"); }",
            "fn data() { mod core {} let value = core::include_bytes!(\"data.rs\"); }",
            "macro_rules! include_str { ($p:literal) => {} } const DATA: &str = include_str!(\"data.rs\");",
            "use core::include as include_str; const VALUE: u32 = include_str!(\"data.rs\");",
            "mod outer { use core::include as include_bytes; const VALUE: u32 = include_bytes!(\"data.rs\"); }",
            "use core::marker::*; const DATA: &str = include_str!(\"data.rs\");",
            "mod outer { macro_rules! include_bytes { ($p:literal) => {} } const DATA: &[u8] = include_bytes!(\"data.rs\"); }",
            "fn data() { macro_rules! include_bytes { ($p:literal) => {0} } let value = include_bytes!(\"data.rs\"); }",
            "include!(concat!(\"generated\", \".rs\")); const DATA: &str = include_str!(\"data.rs\");",
            "#[cfg_attr(all(), path=\"data.rs\")] mod shared; const DATA: &str = include_str!(\"data.rs\");",
            "fn data() { #[path=\"data.rs\"] mod shared; } const DATA: &str = include_str!(\"data.rs\");",
            "const DATA: &str = vendor::include_str!(\"data.rs\");",
            "const DATA: &str = vendor::std::include_str!(\"data.rs\");",
            "not valid Rust",
        ] {
            assert!(graph("lib.rs", &[("lib.rs", source)]).is_none(), "{source}");
        }
        assert!(graph("lib.rs", &[]).is_none());
        assert!(graph("/", &[("/", "")]).is_none());
        for source in [
            "const DATA: &str = concat!(\"data.rs\");",
            "fn data() { std::println!(\"data.rs\"); }",
            "fn data() { core::panic!(\"data.rs\"); }",
        ] {
            assert!(
                graph("lib.rs", &[("lib.rs", source)]).is_none_or(|paths| paths.is_empty()),
                "{source}"
            );
        }
    }

    #[test]
    fn a_scoped_glob_can_shadow_a_data_macro_in_a_doc_attribute() {
        for scope in ["mod inner", "fn inner()"] {
            for name in ["include_str", "include_bytes"] {
                let source = format!("{scope} {{ use custom_macros::*; #[doc = {name}!(\"compiled.rs\")] struct S; }}");
                assert_eq!(graph("lib.rs", &[("lib.rs", &source)]), None, "{source}");
            }
        }
    }

    #[test]
    fn block_scoped_include_aliases_are_not_assumed_to_embed_data() {
        for name in ["include_str", "include_bytes"] {
            for expression in [format!("{name}!(\"value.rs\")"), format!("{{ {name}!(\"value.rs\") }}")] {
                let text = format!("fn value() -> u32 {{ use core::include as {name}; {expression} }}");
                assert!(graph("lib.rs", &[("lib.rs", &text)]).is_none());
            }
        }
        for text in [
            "fn data() { use std::vec::Vec; let _ = include_str!(\"data.rs\"); }",
            "fn data() { use core::include as include_str; let _ = std::include_str!(\"data.rs\"); }",
            "fn data() { use core::include as include_bytes; let _ = std::include_bytes!(\"data.rs\"); }",
            "fn data() { { use core::include as include_str; } let _ = include_str!(\"data.rs\"); }",
        ] {
            assert_eq!(
                graph("lib.rs", &[("lib.rs", text)]).unwrap(),
                HashSet::from_iter(["source-policy/data.rs".into()])
            );
        }
    }

    #[test]
    fn included_module_contexts_retain_ownership_regardless_of_lexical_resolution_or_visit_order() {
        for lexical_target_exists in [false, true] {
            for declarations in [
                "include!(\"parts.rs\");",
                "include!(\"./parts.rs\");",
                "#[path=\"parts.rs\"] mod ordinary; include!(\"parts.rs\");",
                "include!(\"parts.rs\"); #[path=\"parts.rs\"] mod ordinary;",
            ] {
                let source = format!("{declarations} const DATA: &str = include_str!(\"shared.rs\");");
                let mut files = vec![
                    ("lib.rs", source.as_str()),
                    ("parts.rs", "mod shared;"),
                    ("shared.rs", "pub fn shared() {}"),
                ];
                if lexical_target_exists {
                    files.push(("parts/shared.rs", "pub fn different() {}"));
                }
                assert!(graph("lib.rs", &files).is_none());
            }
        }
    }

    #[test]
    fn conventional_filenames_inside_modules_are_not_crate_roots() {
        for name in ["lib", "main"] {
            let entry = format!("mod {name}; const DATA: &str = include_str!(\"{name}/shared.rs\");");
            let module = format!("{name}.rs");
            let shared = format!("{name}/shared.rs");
            assert!(
                graph(
                    "entry.rs",
                    &[
                        ("entry.rs", &entry),
                        (&module, "mod shared;"),
                        (&shared, "pub fn guarded() {}"),
                        ("shared.rs", "pub fn unrelated() {}"),
                    ]
                )
                .unwrap()
                .is_empty(),
                "{name}"
            );
        }
        assert!(
            graph(
                "entry.rs",
                &[
                    ("entry.rs", "mod outer; const DATA: &str = include_str!(\"outer/shared.rs\");"),
                    ("outer/mod.rs", "mod shared;"),
                    ("outer/shared.rs", "pub fn guarded() {}"),
                    ("outer/mod/shared.rs", "pub fn unrelated() {}"),
                ],
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn inactive_namespaces_and_nested_paths_do_not_block_data_only_classification() {
        for declaration in [
            "#[cfg(any())] mod std {}",
            "#[cfg(any())] mod outer { #[cfg_attr(all(), path=\"alternate.rs\")] mod shared; }",
            "#[cfg(any())] mod outer { fn value() { #[path=\"shared.rs\"] mod shared; } }",
            "fn value() { #[cfg(any())] mod std {} let _ = std::include_str!(\"shared.rs\"); }",
            "mod outer { #[cfg(any())] mod std {} const DATA: &str = std::include_str!(\"shared.rs\"); }",
            "mod outer { mod inner { #[cfg(any())] mod std {} const DATA: &str = std::include_str!(\"shared.rs\"); } }",
            "fn value() { { #[cfg(any())] mod std {} let _ = std::include_str!(\"shared.rs\"); } }",
        ] {
            let source = format!("{declaration} const DATA: &str = std::include_str!(\"shared.rs\");");
            assert_eq!(
                graph("lib.rs", &[("lib.rs", &source), ("shared.rs", "pub fn guarded() {}")]).unwrap(),
                HashSet::from_iter(["source-policy/shared.rs".into()]),
                "{declaration}"
            );
        }
        for declaration in [
            "#[cfg(feature = \"unknown\")] mod std {}",
            "#[cfg(feature = \"unknown\")] mod outer { #[cfg_attr(all(), path=\"alternate.rs\")] mod shared; }",
            "fn value() { #[cfg(feature = \"unknown\")] mod std {} let _ = std::include_str!(\"shared.rs\"); }",
        ] {
            let source = format!("{declaration} const DATA: &str = std::include_str!(\"shared.rs\");");
            assert!(graph("lib.rs", &[("lib.rs", &source)]).is_none(), "{declaration}");
        }
    }

    #[test]
    fn proven_inactive_modules_do_not_turn_embedded_data_into_compiled_source() {
        for attributes in ["#[cfg(any())]", "#[cfg(not(all()))]", "#[cfg_attr(all(), cfg(any()))]"] {
            let source = format!("{attributes} #[path=\"shared.rs\"] mod shared; const DATA: &str = include_str!(\"shared.rs\");");
            assert_eq!(
                graph("lib.rs", &[("lib.rs", &source), ("shared.rs", "pub fn guarded() {}")]).unwrap(),
                HashSet::from_iter(["source-policy/shared.rs".into()])
            );
        }
        for attributes in [
            "#[cfg(all())]",
            "#[cfg(feature = \"unknown\")]",
            "#[cfg(all(feature = \"unknown\"))]",
            "#[cfg(not(feature = \"unknown\"))]",
            "#[cfg(unix)] #[allow(dead_code)]",
            "#[cfg(test)]",
            "#[cfg_attr(feature = \"unknown\", cfg(any()))]",
        ] {
            let source = format!("{attributes} #[path=\"shared.rs\"] mod shared; const DATA: &str = include_str!(\"shared.rs\");");
            assert!(
                graph("lib.rs", &[("lib.rs", &source), ("shared.rs", "pub fn guarded() {}")])
                    .unwrap()
                    .is_empty(),
                "{attributes}"
            );
        }
    }

    #[test]
    fn custom_crate_roots_do_not_follow_a_misleading_stem_directory() {
        let mut files = [
            ("entry.rs", "mod shared; const DATA: &str = include_str!(\"shared.rs\");"),
            ("shared.rs", "pub fn guarded() {}"),
            ("entry/shared.rs", "pub fn unrelated() {}"),
            ("lib.rs", "mod entry; const DATA: &str = include_str!(\"shared.rs\");"),
        ];
        assert!(graph("entry.rs", &files).unwrap().is_empty());
        files[0].1 = "mod shared;";
        assert_eq!(
            graph("lib.rs", &files).unwrap(),
            HashSet::from_iter(["source-policy/shared.rs".into()])
        );
    }

    #[test]
    fn file_module_attributes_can_embed_data_without_compiling_it() {
        for item in ["mod shared;", "macro_rules! noop { () => {} }"] {
            let source = format!("#[doc = include_str!(\"docs.rs\")] {item}");
            assert_eq!(
                graph(
                    "lib.rs",
                    &[
                        ("lib.rs", &source),
                        ("shared.rs", "pub fn shared() {}"),
                        ("docs.rs", "pub fn embedded() {}")
                    ]
                )
                .unwrap(),
                HashSet::from_iter(["source-policy/docs.rs".into()])
            );
        }
    }

    #[test]
    fn imported_macro_scopes_remain_unresolved_across_included_files() {
        assert!(
            graph(
                "lib.rs",
                &[
                    (
                        "lib.rs",
                        "use core::include as payload; include!(\"parts.rs\"); const DATA: &str = include_str!(\"shared.rs\");"
                    ),
                    ("parts.rs", "payload!(\"shared.rs\");"),
                    ("shared.rs", "pub fn guarded() {}"),
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn conditional_paths_do_not_trust_a_resolved_default_module() {
        assert!(
            graph(
                "lib.rs",
                &[
                    (
                        "lib.rs",
                        "#[cfg_attr(all(), path=\"alternate.rs\")] mod shared; const DATA: &str = include_str!(\"alternate.rs\");"
                    ),
                    ("shared.rs", "pub fn unrelated() {}"),
                    ("alternate.rs", "pub fn guarded() {}"),
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn deeply_nested_source_retains_compiler_ownership_without_recursive_parsing() {
        let depth = crate::parse::nesting::NESTING_LIMIT + 1;
        let text = format!("fn nested() {{ {} () {} }}", "{".repeat(depth), "}".repeat(depth));
        assert!(exceeds_nesting_limit(&text));
        assert!(graph("lib.rs", &[("lib.rs", &text)]).is_none());
    }

    #[test]
    fn compiled_module_and_include_paths_override_data_only_classification() {
        let entry = Utf8PathBuf::from("source-policy/lib.rs");
        let shared = Utf8PathBuf::from("source-policy/shared.rs");
        for declaration in [
            "mod shared;",
            "include!(\"shared.rs\");",
            "#[path=\"nested/../shared.rs\"] mod shared;",
            "include!(\"nested/../shared.rs\");",
            "#[path=\"shared.rs\"] mod first; #[path=\"shared.rs\"] mod second;",
        ] {
            let source = format!("{declaration} const DATA: &str = include_str!(\"shared.rs\");");
            let sources = crate::HashMap::from_iter([(entry.clone(), source), (shared.clone(), "pub fn shared() {}".into())]);
            let mut reads = Vec::new();
            assert!(
                data_only_inputs_with(
                    &entry,
                    |path| {
                        let path = lexical_identity(path);
                        reads.push(path.clone());
                        sources.get(&path).cloned().ok_or_else(|| std::io::ErrorKind::NotFound.into())
                    },
                    lexical_identity,
                    |path| sources.contains_key(&lexical_identity(path)),
                )
                .unwrap()
                .is_empty()
            );
            reads.sort();
            assert_eq!(reads, [entry.clone(), shared.clone()]);
        }
    }

    #[test]
    fn repeated_module_targets_leave_other_pending_modules_to_be_read() {
        assert_eq!(
            graph(
                "lib.rs",
                &[
                    (
                        "lib.rs",
                        "mod other; #[path=\"shared.rs\"] mod first; #[path=\"shared.rs\"] mod second;"
                    ),
                    ("shared.rs", "pub fn shared() {}"),
                    ("other.rs", "const DATA: &str = include_str!(\"other-data.rs\");"),
                ]
            )
            .unwrap(),
            HashSet::from_iter(["source-policy/other-data.rs".into()])
        );
    }

    #[test]
    fn cyclic_modules_do_not_reparse_or_requeue_their_source() {
        let entry = Utf8Path::new("source-policy/lib.rs");
        let mut reads = 0;
        let data = data_only_inputs_with(
            entry,
            |_| {
                reads += 1;
                if reads == 1 {
                    Ok("#[path=\"lib.rs\"] mod child;".to_owned())
                } else {
                    Err(std::io::ErrorKind::InvalidData.into())
                }
            },
            Utf8Path::to_owned,
            |path| path == entry,
        );
        assert_eq!(data, Some(HashSet::default()));
        assert_eq!(reads, 1);
    }
}
