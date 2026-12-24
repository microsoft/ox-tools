// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::borrow::Cow;
use std::fs;

use camino::{Utf8Path, Utf8PathBuf};
use syn::visit_mut::VisitMut;

use super::cargo_message;
use crate::HashSet;
use crate::cfg::CfgSet;
use crate::discover::{DeclarationKind, block_local_module, declarations, has_conditional_path, identity};
use crate::parse::exceeds_nesting_limit;

pub(super) fn remove_embedded_data(stdout: &str, root: &Utf8Path, sources: &mut HashSet<Utf8PathBuf>) {
    let Some(entry) = cargo_message(stdout).and_then(|message| message.target?.src_path.map(Cow::into_owned)) else {
        return;
    };
    if let Some(data) = data_only_inputs(&root.join(entry), |path| fs::read_to_string(path)) {
        sources.retain(|path| !data.contains(&identity(&root.join(path))));
    }
}

fn data_only_inputs(entry: &Utf8Path, mut read: impl FnMut(&Utf8Path) -> std::io::Result<String>) -> Option<HashSet<Utf8PathBuf>> {
    let mut pending = vec![identity(entry)];
    let mut compiled = HashSet::default();
    let mut data = HashSet::default();
    while let Some(path) = pending.pop() {
        if !compiled.insert(path.clone()) {
            continue;
        }
        let text = read(&path).ok()?;
        if exceeds_nesting_limit(&text) {
            return None;
        }
        let mut ast = syn::parse_file(&text).ok()?;
        if has_conditional_path(&ast.items) || block_local_module(&ast).is_some() {
            return None;
        }
        let mut embedded = EmbeddedInputs {
            base: path.parent()?,
            paths: HashSet::default(),
            shadowed: false,
        };
        embedded.visit_file_mut(&mut ast);
        if embedded.shadowed {
            return None;
        }
        data.extend(embedded.paths);
        for declaration in declarations(&path, &ast, &CfgSet::unconditional()) {
            if matches!(declaration.kind, DeclarationKind::MacroScope | DeclarationKind::Inclusion) && declaration.target.is_none() {
                return None;
            }
            if let Some(target) = declaration.target {
                pending.push(identity(&target));
            }
        }
    }
    data.retain(|path| !compiled.contains(path));
    Some(data)
}

struct EmbeddedInputs<'a> {
    base: &'a Utf8Path,
    paths: HashSet<Utf8PathBuf>,
    shadowed: bool,
}

impl VisitMut for EmbeddedInputs<'_> {
    fn visit_item_macro_mut(&mut self, i: &mut syn::ItemMacro) {
        self.shadowed |= i
            .ident
            .as_ref()
            .is_some_and(|name| name == "include_str" || name == "include_bytes");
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
            && let Ok(paths) = i.parse_body_with(syn::punctuated::Punctuated::<syn::LitStr, syn::Token![,]>::parse_terminated)
            && paths.len() == 1
        {
            for path in paths {
                self.paths.insert(identity(&self.base.join(path.value())));
            }
            // Data macros must not become unresolved source-inclusion edges.
            i.path = syn::parse_quote!(gamma_embedded_data);
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn literal_data_inputs_are_excluded_but_unresolved_or_shadowed_inputs_are_not_guessed() {
        let entry = Utf8Path::new("workspace/lib.rs");
        for source in [
            "const DATA: &str = include_str!(\"data.rs\");",
            "const DATA: &[u8] = include_bytes!(\"data.rs\");",
            "const DATA: &[u8] = core::include_bytes!(\"data.rs\",);",
            "fn data() -> &'static str { std::include_str!(\"data.rs\") }",
            "mod outer { pub const DATA: &str = include_str!(\"data.rs\"); }",
        ] {
            let found = data_only_inputs(entry, |_| Ok(source.to_owned())).unwrap();
            assert_eq!(found, HashSet::from_iter([identity(&entry.parent().unwrap().join("data.rs"))]));
        }
        for source in [
            "mod std {} const DATA: &str = std::include_str!(\"data.rs\");",
            "mod outer { mod std {} const DATA: &str = std::include_str!(\"data.rs\"); }",
            "mod outer { mod core {} const DATA: &[u8] = core::include_bytes!(\"data.rs\"); }",
            "fn data() { mod std {} let value = std::include_str!(\"data.rs\"); }",
            "fn data() { mod core {} let value = core::include_bytes!(\"data.rs\"); }",
            "macro_rules! include_str { ($p:literal) => {} } const DATA: &str = include_str!(\"data.rs\");",
            "mod outer { macro_rules! include_bytes { ($p:literal) => {} } const DATA: &[u8] = include_bytes!(\"data.rs\"); }",
            "fn data() { macro_rules! include_bytes { ($p:literal) => {0} } let value = include_bytes!(\"data.rs\"); }",
            "include!(concat!(\"generated\", \".rs\")); const DATA: &str = include_str!(\"data.rs\");",
            "#[cfg_attr(all(), path=\"data.rs\")] mod shared; const DATA: &str = include_str!(\"data.rs\");",
            "fn data() { #[path=\"data.rs\"] mod shared; } const DATA: &str = include_str!(\"data.rs\");",
            "const DATA: &str = vendor::include_str!(\"data.rs\");",
            "const DATA: &str = vendor::std::include_str!(\"data.rs\");",
            "not valid Rust",
        ] {
            assert!(data_only_inputs(entry, |_| Ok(source.to_owned())).is_none(), "{source}");
        }
        assert!(data_only_inputs(entry, |_| Err(std::io::ErrorKind::PermissionDenied.into())).is_none());
        assert!(data_only_inputs(Utf8Path::new("/"), |_| Ok(String::new())).is_none());
        for source in [
            "const DATA: &str = concat!(\"data.rs\");",
            "fn data() { std::println!(\"data.rs\"); }",
            "fn data() { core::panic!(\"data.rs\"); }",
        ] {
            assert!(
                data_only_inputs(entry, |_| Ok(source.to_owned())).is_none_or(|paths| paths.is_empty()),
                "{source}"
            );
        }
    }

    #[test]
    fn deeply_nested_source_retains_compiler_ownership_without_recursive_parsing() {
        let depth = crate::parse::nesting::NESTING_LIMIT + 1;
        let text = format!("fn nested() {{ {} () {} }}", "{".repeat(depth), "}".repeat(depth));
        assert!(exceeds_nesting_limit(&text));
        assert!(data_only_inputs(Utf8Path::new("workspace/lib.rs"), |_| Ok(text.clone())).is_none());
    }

    #[test]
    fn compiled_module_and_include_paths_override_data_only_classification() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().canonicalize().unwrap()).unwrap();
        let entry = root.join("lib.rs");
        fs::write(root.join("shared.rs"), "pub fn shared() {}").unwrap();
        for declaration in [
            "mod shared;",
            "include!(\"shared.rs\");",
            "#[path=\"shared.rs\"] mod first; #[path=\"shared.rs\"] mod second;",
        ] {
            fs::write(&entry, format!("{declaration} const DATA: &str = include_str!(\"shared.rs\");")).unwrap();
            let mut reads = Vec::new();
            assert!(
                data_only_inputs(&entry, |path| {
                    reads.push(path.to_owned());
                    fs::read_to_string(path)
                })
                .unwrap()
                .is_empty()
            );
            reads.sort();
            assert_eq!(reads, [entry.clone(), root.join("shared.rs")]);
        }
    }

    #[test]
    fn repeated_module_targets_leave_other_pending_modules_to_be_read() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().canonicalize().unwrap()).unwrap();
        let entry = root.join("lib.rs");
        fs::write(
            &entry,
            "mod other; #[path=\"shared.rs\"] mod first; #[path=\"shared.rs\"] mod second;",
        )
        .unwrap();
        fs::write(root.join("shared.rs"), "pub fn shared() {}").unwrap();
        fs::write(root.join("other.rs"), "const DATA: &str = include_str!(\"other-data.rs\");").unwrap();
        assert_eq!(
            data_only_inputs(&entry, |path| fs::read_to_string(path)).unwrap(),
            HashSet::from_iter([root.join("other-data.rs")])
        );
    }
}
