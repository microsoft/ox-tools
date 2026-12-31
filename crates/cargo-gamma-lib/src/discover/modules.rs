// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Working out which module files the selected configuration does not compile as production code.
//!
//! The collector drops a `#[cfg(test)]` item wherever it sees one, which handles the usual
//! `#[cfg(test)] mod tests { … }` written inline. It cannot handle the other spelling:
//!
//! ```ignore
//! #[cfg(test)]
//! #[path = "reader_tests.rs"]
//! mod tests;
//! ```
//!
//! The attribute is on the declaration, and the code is in another file. Files are parsed one at a
//! time and independently, so nothing in `reader_tests.rs` says it is test code — and it was
//! therefore mutated, producing a population of mutants inside assertions, which no test can
//! meaningfully catch.
//!
//! Rather than look at one file, this walks the module tree from the crate root and records how
//! each file is reached. A file reached only through a test-only or inactive configuration
//! declaration cannot contribute production mutants, no matter what it contains.

use std::cell::OnceCell;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_gamma_engine::cfg::{Verdict, expression_attributes};
use proc_macro2::{TokenStream, TokenTree};
use syn::ext::IdentExt as _;
use syn::visit::{self, Visit};
use syn::{Attribute, Block, Ident, Item, ItemMod, Meta};

use crate::cfg::{CfgSet, test_gated_for};
use crate::{HashMap, HashSet};

/// A source edge or macro-scope evidence used to resolve source ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclarationKind {
    /// A module without file-local inclusion shadowing.
    Module,
    /// A module that can inherit shadowed inclusion names from its declaring file.
    ShadowedModule,
    /// A source inclusion, or evidence of one with no known target. A live unresolved
    /// inclusion can reach any file, so it prevents exclusion as test-only code.
    Inclusion,
    /// Imports or shadowing in this file, or inherited by a resolved inclusion target.
    MacroScope,
    /// A macro that becomes unresolved inclusion evidence only if scope resolution
    /// cannot rule out shadowing.
    MacroInvocation,
}

/// A module or source-inclusion edge, or passive macro-scope evidence.
#[derive(Debug, Clone)]
pub struct Declaration {
    /// How module ancestry affects this declaration's inclusion evidence.
    pub kind: DeclarationKind,

    /// The absolute target file, or no target for unresolved edges and file-wide scope evidence.
    pub target: Option<Utf8PathBuf>,

    /// Whether the selected configuration, or an enclosing module, excludes this declaration.
    ///
    /// This includes test scaffolding and a `cfg` condition that does not hold. Both kinds of file
    /// are walked to carry the exclusion to their children, but neither can contribute mutants
    /// unless another live declaration reaches it.
    pub excluded: bool,
}

/// Finds the file declarations a parsed file makes.
///
/// `path` is the file the declarations were written in, absolute, since a `mod` resolves relative
/// to where it appears.
#[must_use]
pub fn declarations(path: &Utf8Path, ast: &syn::File, cfg: &CfgSet) -> Vec<Declaration> {
    declarations_with(path, ast, cfg, |target| target.as_std_path().is_file())
}

pub(crate) fn declarations_with(
    path: &Utf8Path,
    ast: &syn::File,
    cfg: &CfgSet,
    mut is_file: impl FnMut(&Utf8Path) -> bool,
) -> Vec<Declaration> {
    let Some(directory) = owned_directory(path) else {
        return Vec::new();
    };
    declarations_in_with(path, &directory, ast, cfg, |target, _| is_file(target))
}

/// `path` is the logical source path for file-relative lookups. `directory` is the
/// base for plain `mod` declarations, which Cargo target roots can override.
/// `resolve` receives each candidate and whether its children resolve beside it
/// rather than under its stem. Included files cannot prove module context.
pub(crate) fn declarations_in_with(
    path: &Utf8Path,
    directory: &Utf8Path,
    ast: &syn::File,
    cfg: &CfgSet,
    mut resolve: impl FnMut(&Utf8Path, bool) -> bool,
) -> Vec<Declaration> {
    let mut found = Vec::new();
    let beside = path
        .parent()
        .expect("declaration callers resolve a parent directory before visiting a source file");

    walk(&ast.items, directory, beside, cfg, false, &mut found, &mut resolve);
    let (shadowed, aliases) = inclusion_names(ast, cfg);
    if shadowed || !aliases.is_empty() {
        found.push(Declaration {
            kind: DeclarationKind::MacroScope,
            target: None,
            excluded: false, // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "MacroScope records seed scope resolution regardless of exclusion and are removed before exclusion traversal.")]
        });
    }
    Includes {
        base: beside,
        cfg,
        excluded: false,
        found: &mut found,
        is_file: &mut |target: &Utf8Path| resolve(target, true),
        shadowed,
        aliases,
    }
    .visit_file(ast);

    found
}

/// The directory a file's `mod` declarations resolve against.
///
/// `lib.rs`, `main.rs` and `mod.rs` own the directory they sit in; any other file owns a
/// subdirectory named after it. This is the rule the compiler applies, and getting it wrong would
/// silently resolve a declaration to nothing.
pub(super) fn owned_directory(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let parent = path.parent()?;
    let stem = path.file_stem()?;

    if matches!(stem, "lib" | "main" | "mod") {
        return Some(parent.to_owned());
    }

    Some(parent.join(stem))
}

/// Walks items, following inline modules so that a declaration nested in one resolves correctly.
///
/// `directory` is what a plain `mod name;` resolves against. `base` is what a `#[path = "…"]`
/// resolves against, which is not the same place: at the top level of a file, a `#[path]` is
/// relative to the directory that file sits in, while `mod name;` looks in the directory that file
/// owns. For `de/reader_impl_tests.rs` those are `de/` and `de/reader_impl_tests/` respectively,
/// so reading `#[path = "reader_tests.rs"]` against the wrong one finds nothing at all.
fn walk(
    items: &[Item],
    directory: &Utf8Path,
    base: &Utf8Path,
    cfg: &CfgSet,
    inherited_exclusion: bool,
    found: &mut Vec<Declaration>,
    resolve: &mut impl FnMut(&Utf8Path, bool) -> bool,
) {
    let start = found.len();
    for item in items {
        let Item::Mod(module) = item else { continue };
        let excluded = inherited_exclusion || test_gated_for(cfg, &module.attrs) || !cfg.holds_for(&module.attrs);

        // An inline module is a directory rather than a file: `mod outer { mod inner; }` puts
        // `inner` under `outer/`, and its own test gating is inherited by everything below it.
        if let Some((_brace, items)) = module.content.as_ref() {
            let nested = path_attribute(&module.attrs)
                .map_or_else(|| directory.join(module.ident.unraw().to_string()), |relative| base.join(relative));

            // Inside an inline module both rules point at the same place, so from here down a
            // `#[path]` and a plain declaration resolve against the module's own directory.
            walk(items, &nested, &nested, cfg, excluded, found, resolve);
            continue;
        }

        let target = if let Some(relative) = path_attribute(&module.attrs) {
            let target = base.join(relative);
            resolve(&target, true).then_some(target)
        } else {
            let name = module.ident.unraw().to_string();
            let file = directory.join(format!("{name}.rs"));
            if resolve(&file, false) {
                Some(file)
            } else {
                let target = directory.join(name).join("mod.rs");
                resolve(&target, true).then_some(target)
            }
        };
        found.push(Declaration {
            kind: DeclarationKind::Module,
            target,
            excluded,
        });
    }
    if inclusion_names_in_items(items, cfg).0 {
        for declaration in &mut found[start..] {
            declaration.kind = DeclarationKind::ShadowedModule;
        }
    }
}

struct Includes<'a, F> {
    base: &'a Utf8Path,
    cfg: &'a CfgSet,
    excluded: bool,
    found: &'a mut Vec<Declaration>,
    is_file: &'a mut F,
    shadowed: bool,
    aliases: HashSet<String>,
}

impl<F> Includes<'_, F> {
    fn scoped(&mut self, attrs: &[Attribute], visit: impl FnOnce(&mut Self)) {
        let previous = self.excluded;
        self.excluded |= self.cfg.skip_gate(attrs);
        visit(self);
        self.excluded = previous;
    }

    fn scoped_names(&mut self, (shadowed, aliases): (bool, HashSet<String>), visit: impl FnOnce(&mut Self)) {
        let previous = self.shadowed;
        self.shadowed |= shadowed;
        let added: Vec<_> = aliases.into_iter().filter(|name| self.aliases.insert(name.clone())).collect();
        visit(self);
        for name in added {
            self.aliases.remove(&name);
        }
        self.shadowed = previous;
    }
}

fn expanding_attribute(meta: &Meta, cfg: &CfgSet, shadowed: bool, aliases: &HashSet<String>, tests: Option<&OnceCell<CfgSet>>) -> bool {
    let Some(name) = meta.path().get_ident() else {
        return true;
    };
    match name.to_string().as_str() {
        "cfg_attr" => meta.require_list().map_or(true, |list| {
            list.parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
                .map_or(true, |arguments| {
                    arguments.len() < 2
                        || (cfg.decide_meta(&arguments[0]) != Verdict::No
                            || tests.is_some_and(|tests| {
                                tests.get_or_init(|| cfg.clone().with_test()).decide_meta(&arguments[0]) != Verdict::No
                            }))
                            && arguments
                                .iter()
                                .skip(1)
                                .any(|argument| expanding_attribute(argument, cfg, shadowed, aliases, tests))
                })
        }),
        "derive" => meta.require_list().map_or(true, |list| {
            list.parse_args_with(syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated)
                .map_or(true, |paths| {
                    paths.iter().any(|path| {
                        shadowed
                            || path.get_ident().is_none_or(|name| {
                                aliases.contains(&name.to_string())
                                    || !matches!(
                                        name.to_string().as_str(),
                                        "Clone" | "Copy" | "Debug" | "Default" | "Eq" | "PartialEq" | "Ord" | "PartialOrd" | "Hash"
                                    )
                            })
                    })
                })
        }),
        "cfg"
        | "doc"
        | "repr"
        | "allow"
        | "warn"
        | "deny"
        | "forbid"
        | "expect"
        | "must_use"
        | "deprecated"
        | "non_exhaustive"
        | "inline"
        | "cold"
        | "track_caller"
        | "automatically_derived"
        | "macro_export"
        | "macro_use"
        | "path"
        | "test"
        | "ignore"
        | "should_panic"
        | "coverage"
        | "unsafe"
        | "target_feature"
        | "global_allocator"
        | "panic_handler"
        | "used"
        | "no_std"
        | "no_main"
        | "no_implicit_prelude"
        | "feature"
        | "recursion_limit"
        | "type_length_limit"
        | "crate_name"
        | "crate_type"
        | "windows_subsystem" => false,
        _ => true,
    }
}
impl<'ast, F: FnMut(&Utf8Path) -> bool> Visit<'ast> for Includes<'_, F> {
    fn visit_attribute(&mut self, i: &'ast Attribute) {
        if expanding_attribute(&i.meta, self.cfg, self.shadowed, &self.aliases, None) {
            self.found.push(Declaration {
                kind: DeclarationKind::Inclusion,
                target: None,
                excluded: self.excluded,
            });
        }
    }

    fn visit_item_mod(&mut self, i: &'ast ItemMod) {
        if let Some((_brace, items)) = &i.content {
            let names = inclusion_names_in_items(items, self.cfg);
            self.scoped_names(names, |this| visit::visit_item_mod(this, i));
        } else {
            visit::visit_item_mod(self, i);
        }
    }

    fn visit_block(&mut self, i: &'ast Block) {
        let names = inclusion_names_in_items(
            i.stmts.iter().filter_map(|statement| match statement {
                syn::Stmt::Item(item) => Some(item),
                _ => None,
            }),
            self.cfg,
        );
        self.scoped_names(names, |this| {
            this.shadowed |= i
                .stmts
                .iter()
                .any(|statement| matches!(statement, syn::Stmt::Macro(statement) if unresolved_macro(&statement.mac.path, &this.aliases)));
            visit::visit_block(this, i);
        });
    }

    fn visit_item(&mut self, i: &'ast Item) {
        let attrs = match i {
            Item::Const(i) => &i.attrs,
            Item::Enum(i) => &i.attrs,
            Item::ExternCrate(i) => &i.attrs,
            Item::Fn(i) => &i.attrs,
            Item::ForeignMod(i) => &i.attrs,
            Item::Impl(i) => &i.attrs,
            Item::Macro(i) => &i.attrs,
            Item::Mod(i) => &i.attrs,
            Item::Static(i) => &i.attrs,
            Item::Struct(i) => &i.attrs,
            Item::Trait(i) => &i.attrs,
            Item::TraitAlias(i) => &i.attrs,
            Item::Type(i) => &i.attrs,
            Item::Union(i) => &i.attrs,
            Item::Use(i) => &i.attrs,
            _ => &[][..],
        };
        self.scoped(attrs, |this| visit::visit_item(this, i));
    }

    fn visit_impl_item(&mut self, i: &'ast syn::ImplItem) {
        let attrs = match i {
            syn::ImplItem::Const(i) => &i.attrs,
            syn::ImplItem::Fn(i) => &i.attrs,
            syn::ImplItem::Type(i) => &i.attrs,
            syn::ImplItem::Macro(i) => &i.attrs,
            _ => &[][..],
        };
        self.scoped(attrs, |this| visit::visit_impl_item(this, i));
    }

    fn visit_trait_item(&mut self, i: &'ast syn::TraitItem) {
        let attrs = match i {
            syn::TraitItem::Const(i) => &i.attrs,
            syn::TraitItem::Fn(i) => &i.attrs,
            syn::TraitItem::Type(i) => &i.attrs,
            syn::TraitItem::Macro(i) => &i.attrs,
            _ => &[][..],
        };
        self.scoped(attrs, |this| visit::visit_trait_item(this, i));
    }

    fn visit_item_extern_crate(&mut self, i: &'ast syn::ItemExternCrate) {
        if imports_macros(&i.attrs) {
            self.found.push(Declaration {
                kind: DeclarationKind::Inclusion,
                target: None,
                excluded: self.excluded,
            });
        }
        visit::visit_item_extern_crate(self, i);
    }

    fn visit_expr(&mut self, i: &'ast syn::Expr) {
        self.scoped(expression_attributes(i), |this| visit::visit_expr(this, i));
    }

    fn visit_arm(&mut self, i: &'ast syn::Arm) {
        self.scoped(&i.attrs, |this| visit::visit_arm(this, i));
    }

    fn visit_stmt_macro(&mut self, i: &'ast syn::StmtMacro) {
        self.scoped(&i.attrs, |this| visit::visit_stmt_macro(this, i));
    }

    fn visit_local(&mut self, i: &'ast syn::Local) {
        self.scoped(&i.attrs, |this| visit::visit_local(this, i));
    }

    fn visit_macro(&mut self, i: &'ast syn::Macro) {
        if i.path
            .segments
            .last()
            .is_some_and(|segment| self.aliases.contains(&segment.ident.to_string()))
        {
            self.found.push(Declaration {
                kind: DeclarationKind::Inclusion,
                target: None,
                excluded: self.excluded,
            });
            return;
        }
        if i.path.segments.last().is_none_or(|segment| segment.ident != "include") {
            let uncertain = self.shadowed && !i.path.is_ident("macro_rules")
                || i.path.segments.len() > 1
                || mentions_source_ownership(i.tokens.clone(), &self.aliases);
            self.found.push(Declaration {
                kind: if uncertain {
                    DeclarationKind::Inclusion
                } else {
                    DeclarationKind::MacroInvocation
                },
                target: None,
                excluded: self.excluded,
            });
            return;
        }
        if !builtin_inclusion(&i.path) || self.shadowed {
            self.found.push(Declaration {
                kind: DeclarationKind::Inclusion,
                target: None,
                excluded: self.excluded,
            });
            return;
        }
        let literal = i
            .parse_body_with(syn::punctuated::Punctuated::<syn::LitStr, syn::Token![,]>::parse_terminated)
            .ok()
            .filter(|args| args.len() == 1);
        let target = literal.and_then(|args| {
            // #[gamma::skip(try.propagate_to_unwrap, iter.first_to_last, reason = "The preceding filter requires exactly one argument, so first and last return the same Some value and propagation is unreachable.", tag = "equivalent")]
            let target = self.base.join(args.first()?.value());
            (self.is_file)(&target).then_some(target)
        });
        if let Some(target) = target {
            if !self.aliases.is_empty() {
                self.found.push(Declaration {
                    kind: DeclarationKind::MacroScope,
                    target: Some(target.clone()),
                    excluded: self.excluded, // #[gamma::skip(bool_expr.negate, reason = "MacroScope records propagate uncertainty regardless of exclusion. Graph resolution never reads their excluded field and removes these records before exclusion traversal.", tag = "equivalent")]
                });
            }
            self.found.push(Declaration {
                kind: DeclarationKind::Inclusion,
                target: Some(target),
                excluded: self.excluded,
            });
        } else {
            self.found.push(Declaration {
                kind: DeclarationKind::Inclusion,
                target: None,
                excluded: self.excluded,
            });
        }
    }
}

fn mentions_source_ownership(tokens: TokenStream, aliases: &HashSet<String>) -> bool {
    let mut tokens = tokens.into_iter().peekable();
    let mut qualified = false;
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(group) if mentions_source_ownership(group.stream(), aliases) => return true,
            TokenTree::Ident(name) => {
                let name = name.to_string();
                if matches!(name.as_str(), "include" | "include_str" | "include_bytes" | "mod" | "use")
                    || aliases.contains(&name)
                    || qualified && matches!(tokens.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '!')
                {
                    return true;
                }
                // #[gamma::skip(assign_value.default, reason = "The assigned false is bool::default().", tag = "equivalent")]
                qualified = false;
            }
            TokenTree::Punct(punct) if punct.as_char() == ':' => {
                if matches!(tokens.peek(), Some(TokenTree::Punct(next)) if next.as_char() == ':') {
                    let _colon = tokens.next();
                    qualified = true;
                } else {
                    // #[gamma::skip(assign_value.default, reason = "The assigned false is bool::default().", tag = "equivalent")]
                    qualified = false;
                }
            }
            TokenTree::Punct(punct) if punct.as_char() == '$' => {}
            // #[gamma::skip(assign_value.default, reason = "The assigned false is bool::default().", tag = "equivalent")]
            TokenTree::Group(_) | TokenTree::Punct(_) | TokenTree::Literal(_) => qualified = false,
        }
    }
    false
}

fn inclusion_names(ast: &syn::File, cfg: &CfgSet) -> (bool, HashSet<String>) {
    inclusion_names_in_items(&ast.items, cfg)
}

#[expect(
    clippy::too_many_lines,
    reason = "the local visitor and both build predicates share one namespace inventory"
)]
pub(crate) fn inclusion_names_in_items<'ast>(items: impl IntoIterator<Item = &'ast Item>, cfg: &CfgSet) -> (bool, HashSet<String>) {
    #[derive(Default)]
    struct Finder<'ast> {
        shadowed: bool,
        aliases: HashSet<String>,
        use_prefix: Option<syn::Ident>,
        depth: usize,
        invocations: Vec<&'ast syn::Path>,
        definitions: Vec<TokenStream>,
        attributes: Vec<&'ast Meta>,
    }
    impl<'ast> Visit<'ast> for Finder<'ast> {
        fn visit_attribute(&mut self, i: &'ast Attribute) {
            if self.depth == 0 {
                self.attributes.push(&i.meta);
            }
        }

        fn visit_item(&mut self, i: &'ast Item) {
            if let Item::Verbatim(tokens) = i
                && self.depth == 0
            {
                // #[gamma::skip(call.replace_with_default, call_result.default, stmt.delete_assign, tag = "equivalent", reason = "A parsed definition detected here names include. Its retained definition tokens independently set opaque through mentions_source_ownership.")]
                self.shadowed |= defines_inclusion_macro(tokens.clone());
                self.definitions.push(tokens.clone());
            }
            visit::visit_item(self, i);
        }

        fn visit_item_macro(&mut self, i: &'ast syn::ItemMacro) {
            if self.depth == 0
                || i.attrs
                    .iter()
                    .any(|attribute| attribute.path().is_ident("macro_export") || cfg_attr_has(&attribute.meta, "macro_export"))
            {
                self.shadowed |= i.ident.as_ref().is_some_and(|name| name == "include") || defines_inclusion_macro(i.mac.tokens.clone());
                if i.ident.is_some() {
                    self.definitions.push(i.mac.tokens.clone());
                } else {
                    self.invocations.push(&i.mac.path);
                }
            }
            visit::visit_item_macro(self, i);
        }
        fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
            self.shadowed |= self.depth == 0 && (i.ident == "std" || i.ident == "core" || imports_macros(&i.attrs));
            if self.depth == 0 {
                self.attributes.extend(i.attrs.iter().map(|attribute| &attribute.meta));
            }
            self.depth += 1;
            visit::visit_item_mod(self, i);
            self.depth -= 1;
        }
        fn visit_block(&mut self, i: &'ast Block) {
            self.depth += 1;
            visit::visit_block(self, i);
            self.depth -= 1;
        }
        fn visit_item_extern_crate(&mut self, i: &'ast syn::ItemExternCrate) {
            let name = i.rename.as_ref().map_or(&i.ident, |(_, name)| name);
            self.shadowed |= self.depth == 0 && (name == "std" || name == "core" || imports_macros(&i.attrs));
            visit::visit_item_extern_crate(self, i);
        }
        fn visit_use_tree(&mut self, i: &'ast syn::UseTree) {
            if let syn::UseTree::Path(path) = i {
                let previous = self.use_prefix.replace(path.ident.clone());
                visit::visit_use_tree(self, i);
                self.use_prefix = previous;
                return;
            }
            let name = match i {
                syn::UseTree::Name(name) if name.ident == "self" => Some(self.use_prefix.as_ref().unwrap_or(&name.ident)),
                syn::UseTree::Name(name) => Some(&name.ident),
                syn::UseTree::Rename(name) => Some(&name.rename),
                _ => None,
            };
            if let Some(name) = name
                && self.depth == 0
            {
                let name = name.to_string();
                self.shadowed |= matches!(name.as_str(), "include" | "std" | "core");
                self.aliases.insert(name);
            } else {
                self.shadowed |= self.depth == 0 && matches!(i, syn::UseTree::Glob(_));
            }
            visit::visit_use_tree(self, i);
        }
    }
    let mut finder = Finder::default();
    for item in items {
        finder.visit_item(item);
    }
    let opaque = finder.invocations.iter().any(|path| unresolved_macro(path, &finder.aliases))
        || finder
            .definitions
            .into_iter()
            .any(|tokens| mentions_source_ownership(tokens, &finder.aliases));
    // Only a negative cfg_attr verdict can change in the test build.
    let tests = OnceCell::new();
    let shadowed = finder.shadowed
        || opaque
        || finder
            .attributes
            .into_iter()
            .any(|meta| expanding_attribute(meta, cfg, false, &finder.aliases, Some(&tests)));
    (shadowed, finder.aliases)
}

fn builtin_inclusion(path: &syn::Path) -> bool {
    path.is_ident("include")
        || (path.segments.len() == 2
            && path.segments.last().is_some_and(|segment| segment.ident == "include")
            && path
                .segments
                .first()
                .is_some_and(|segment| segment.ident == "std" || segment.ident == "core"))
}

fn unresolved_macro(path: &syn::Path, aliases: &HashSet<String>) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| aliases.contains(&segment.ident.to_string()))
        || path.segments.len() > 1 && !builtin_inclusion(path)
}

fn defines_inclusion_macro(tokens: TokenStream) -> bool {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(group) if defines_inclusion_macro(group.stream()) => return true,
            TokenTree::Ident(name) if name == "macro_rules" => {
                if matches!(tokens.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '!') {
                    let _bang = tokens.next();
                    if matches!(tokens.peek(), Some(TokenTree::Ident(name)) if name == "include")
                        || matches!(tokens.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '$')
                    {
                        return true;
                    }
                }
            }
            TokenTree::Ident(name)
                if name == "macro"
                    && (matches!(tokens.peek(), Some(TokenTree::Ident(name)) if name == "include")
                        || matches!(tokens.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '$')) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn imports_macros(attributes: &[Attribute]) -> bool {
    attributes
        .iter()
        .any(|attribute| attribute.path().is_ident("macro_use") || cfg_attr_has(&attribute.meta, "macro_use"))
}

/// Reads the path a `#[path = "…"]` attribute points at.
pub(super) fn path_attribute(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        let Meta::NameValue(pair) = &attr.meta else { return None };

        if !pair.path.is_ident("path") {
            return None;
        }

        let syn::Expr::Lit(literal) = &pair.value else { return None };
        let syn::Lit::Str(text) = &literal.lit else { return None };

        Some(text.value())
    })
}

/// Whether a conditional attribute can redirect a module path this walker cannot resolve.
pub(crate) fn has_conditional_path(items: &[Item]) -> bool {
    items.iter().any(|item| {
        let Item::Mod(module) = item else { return false };
        module.attrs.iter().any(|attr| cfg_attr_has(&attr.meta, "path"))
            || module.content.as_ref().is_some_and(|(_brace, items)| has_conditional_path(items))
    })
}

/// Finds a file-backed module inside a statement block, which the declaration walker does not enter.
pub(crate) fn block_local_module(ast: &syn::File) -> Option<&Ident> {
    #[derive(Default)]
    struct Finder<'ast> {
        inside_block: bool,
        found: Option<&'ast Ident>,
    }

    impl<'ast> Visit<'ast> for Finder<'ast> {
        fn visit_block(&mut self, i: &'ast Block) {
            let previous = core::mem::replace(&mut self.inside_block, true);
            visit::visit_block(self, i);
            self.inside_block = previous;
        }

        fn visit_item_mod(&mut self, i: &'ast ItemMod) {
            if self.inside_block && i.content.is_none() {
                let _ = self.found.get_or_insert(&i.ident);
            } else {
                visit::visit_item_mod(self, i);
            }
        }
    }

    let mut finder = Finder::default();
    finder.visit_file(ast);
    finder.found
}

fn cfg_attr_has(meta: &Meta, name: &str) -> bool {
    let Meta::List(list) = meta else { return false };
    if !list.path.is_ident("cfg_attr") {
        return false;
    }

    list.parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        .map_or(true, |args| {
            args.iter()
                .skip(1)
                .any(|attr| attr.path().is_ident(name) || cfg_attr_has(attr, name))
        })
}

/// Detects source inclusion without trying to expand macros or resolve the included path.
pub(super) fn has_include(ast: &syn::File) -> bool {
    #[derive(Default)]
    struct Finder(bool);

    impl<'ast> Visit<'ast> for Finder {
        fn visit_macro(&mut self, i: &'ast syn::Macro) {
            self.0 |= i.path.segments.last().is_some_and(|segment| segment.ident == "include");
        }
    }

    let mut finder = Finder::default();
    finder.visit_file(ast);
    finder.0
}

/// Works out which files have no live module path under the selected configuration.
///
/// `roots` are the crate roots — a package's lib and bin entry points — which are never test code.
/// A file reachable from one of them without passing through an excluded declaration is real code,
/// whatever else also points at it; files reached only through excluded declarations are absent
/// from the selected build or exist only for tests.
///
/// A file nothing points at is left alone rather than assumed to be either. It may be pulled in by
/// `include!`, or by a `mod` behind a `cfg` this cannot evaluate, and dropping mutants on a guess
/// would quietly shrink the population.
#[must_use]
pub fn excluded_files(roots: &[Utf8PathBuf], declared: &[(Utf8PathBuf, Vec<Declaration>)]) -> HashSet<Utf8PathBuf> {
    excluded_files_with(roots, declared, identity)
}

pub(super) fn excluded_files_with(
    roots: &[Utf8PathBuf],
    declared: &[(Utf8PathBuf, Vec<Declaration>)],
    mut identity: impl FnMut(&Utf8Path) -> Utf8PathBuf,
) -> HashSet<Utf8PathBuf> {
    let edges = resolved_declarations_with(declared, &mut identity);
    let roots: Vec<_> = roots.iter().map(|root| identity(root)).collect();
    excluded_resolved_files(&roots, &edges)
}

/// A graph with physical identities and no passive macro records.
pub(crate) struct ResolvedDeclarations(HashMap<Utf8PathBuf, Vec<Declaration>>);

impl ResolvedDeclarations {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Utf8PathBuf, &Vec<Declaration>)> {
        self.0.iter()
    }

    pub(super) fn contains(&self, path: &Utf8Path) -> bool {
        self.0.contains_key(path)
    }
}

/// Normalizes identities and resolves passive macro evidence into source edges.
pub(crate) fn resolved_declarations_with(
    declared: &[(Utf8PathBuf, Vec<Declaration>)],
    mut identity: impl FnMut(&Utf8Path) -> Utf8PathBuf,
) -> ResolvedDeclarations {
    let mut edges: HashMap<Utf8PathBuf, Vec<Declaration>> = HashMap::default();
    for (from, list) in declared {
        edges
            .entry(identity(from))
            .or_default()
            .extend(list.iter().map(|declaration| Declaration {
                kind: declaration.kind,
                target: declaration.target.as_deref().map(&mut identity),
                excluded: declaration.excluded,
            }));
    }

    let mut includers: HashMap<Utf8PathBuf, Vec<Utf8PathBuf>> = HashMap::default();
    let mut pending = Vec::new();
    for (from, list) in &edges {
        for declaration in list {
            if declaration.kind == DeclarationKind::MacroScope && declaration.target.is_none() {
                pending.push(from.clone());
            } else if declaration.kind == DeclarationKind::Inclusion
                && let Some(target) = &declaration.target
            {
                includers.entry(target.clone()).or_default().push(from.clone());
            }
        }
    }
    let mut imported = HashSet::default();
    let mut including_scopes = HashSet::default();
    while let Some(file) = pending.pop() {
        // #[gamma::skip(cond.always_false, loop.delete_continue, tag = "timeout", reason = "Without the visited guard, cyclic inclusion edges enqueue importing files indefinitely.")]
        if !imported.insert(file.clone()) {
            continue;
        }
        for parent in includers.get(&file).into_iter().flatten() {
            let _inserted = including_scopes.insert(parent.clone());
            pending.push(parent.clone());
        }
        pending.extend(
            edges
                .get(&file)
                .into_iter()
                .flatten()
                .filter(|declaration| declaration.kind == DeclarationKind::Inclusion && !declaration.excluded)
                .filter_map(|declaration| declaration.target.clone()),
        );
    }

    let mut shadowed = HashSet::default();
    let mut pending: Vec<_> = edges
        .values()
        .flatten()
        .filter(|declaration| matches!(declaration.kind, DeclarationKind::ShadowedModule | DeclarationKind::MacroScope))
        .filter_map(|declaration| declaration.target.clone())
        .collect();
    pending.extend(including_scopes);
    while let Some(file) = pending.pop() {
        // #[gamma::skip(cond.always_false, loop.delete_continue, tag = "timeout", reason = "Without the visited guard, cyclic module edges are enqueued indefinitely.")]
        if !shadowed.insert(file.clone()) {
            continue;
        }
        pending.extend(
            edges
                .get(&file)
                .into_iter()
                .flatten()
                .filter_map(|declaration| declaration.target.clone()),
        );
    }
    for file in shadowed {
        for declaration in edges.get_mut(&file).into_iter().flatten() {
            if matches!(declaration.kind, DeclarationKind::Inclusion | DeclarationKind::MacroInvocation) {
                declaration.kind = DeclarationKind::Inclusion;
                declaration.target = None;
            }
        }
    }
    invalidate_included_module_contexts(&mut edges);
    for list in edges.values_mut() {
        list.retain(|declaration| !matches!(declaration.kind, DeclarationKind::MacroScope | DeclarationKind::MacroInvocation));
    }
    ResolvedDeclarations(edges)
}

fn invalidate_included_module_contexts(edges: &mut HashMap<Utf8PathBuf, Vec<Declaration>>) {
    let included_sources: HashSet<_> = edges
        .values()
        .flatten()
        .filter(|declaration| declaration.kind == DeclarationKind::Inclusion)
        .filter_map(|declaration| declaration.target.clone())
        .collect();
    for source in included_sources {
        for declaration in edges.get_mut(&source).into_iter().flatten() {
            if matches!(declaration.kind, DeclarationKind::Module | DeclarationKind::ShadowedModule) {
                declaration.target = None;
            }
        }
    }
}

/// Computes test-only reachability from already resolved source edges and root identities.
pub(super) fn excluded_resolved_files(roots: &[Utf8PathBuf], resolved: &ResolvedDeclarations) -> HashSet<Utf8PathBuf> {
    let edges = &resolved.0;
    let mut live: HashSet<Utf8PathBuf> = HashSet::default();
    let mut queue: Vec<&Utf8Path> = roots.iter().map(Utf8PathBuf::as_path).collect();

    while let Some(file) = queue.pop() {
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "without the visited-file guard cyclic live module edges are enqueued indefinitely")]
        if !live.insert(file.to_owned()) {
            // #[gamma::skip(loop.delete_continue, tag = "timeout", reason = "already visited live module edges must not be enqueued again in a cycle")]
            continue;
        }

        for declaration in edges.get(file).map_or(&[][..], Vec::as_slice) {
            if !declaration.excluded {
                let Some(target) = &declaration.target else {
                    // A live computed or shadowed include may name any otherwise excluded file.
                    return HashSet::default();
                };
                if declaration.kind == DeclarationKind::Inclusion && !edges.contains_key(target) {
                    return HashSet::default();
                }
                queue.push(target.as_path());
            }
        }
    }

    // Everything below an excluded module is absent too, so the exclusion follows every edge from
    // there rather than stopping at the file the declaration named.
    let mut excluded: HashSet<Utf8PathBuf> = HashSet::default();
    let mut queue: Vec<&Utf8Path> = edges
        .values()
        .flatten()
        .filter(|declaration| declaration.excluded)
        .filter_map(|declaration| declaration.target.as_deref())
        .collect();

    while let Some(file) = queue.pop() {
        // #[gamma::skip(cond.always_false, logical.or_remove_right, tag = "timeout", reason = "without the visited-file guard cyclic module edges are enqueued indefinitely")]
        if live.contains(file) || !excluded.insert(file.to_owned()) {
            // #[gamma::skip(loop.delete_continue, tag = "timeout", reason = "already visited module edges must not be enqueued again in a cycle")]
            continue;
        }

        for declaration in edges.get(file).map_or(&[][..], Vec::as_slice) {
            if let Some(target) = &declaration.target {
                queue.push(target.as_path());
            }
        }
    }

    excluded
}

/// Existing files share an OS identity; unresolved declarations cannot prove an alias.
#[must_use]
pub fn identity(path: &Utf8Path) -> Utf8PathBuf {
    path.canonicalize_utf8().unwrap_or_else(|_cause| path.to_owned())
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn survivor_a_self_referential_module_declaration_does_not_revisit_its_live_root_forever() {
        let source = Utf8PathBuf::from("workspace/lib.rs");
        let ast = syn::parse_file("#[path = \"lib.rs\"] mod recursive;\n").expect("a cyclic module path is still valid Rust syntax");
        let edges = declarations_with(&source, &ast, &CfgSet::unconditional(), |path| {
            assert_eq!(path, source);
            true
        });
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target.as_deref(), Some(source.as_path()));
        let excluded = crate::testing::within(crate::testing::WATCHDOG, "cyclic module reachability", move || {
            let declarations = [(source.clone(), edges)];
            excluded_files(std::slice::from_ref(&source), &declarations)
        });
        assert!(
            excluded.is_empty(),
            "a live root remains live even when its module declarations cycle"
        );
    }

    fn parse(text: &str) -> syn::File {
        syn::parse_file(text).unwrap()
    }

    fn test_gated(attrs: &[Attribute]) -> bool {
        test_gated_for(&CfgSet::default(), attrs)
    }

    #[test]
    fn declaration_fixture_preserves_inherited_exclusion_and_first_existing_module_candidate() {
        let root = Utf8Path::new("workspace");
        let source = root.join("lib.rs");
        let ast = parse("mod missing; mod dual; mod directory_only; #[cfg(test)] mod hidden { mod nested; }");
        let mut inspected = Vec::new();
        let found = declarations_with(&source, &ast, &CfgSet::unconditional(), |path| {
            inspected.push(path.to_owned());
            if [
                root.join("missing.rs"),
                root.join("missing").join("mod.rs"),
                root.join("directory_only.rs"),
            ]
            .contains(&path.to_owned())
            {
                false
            } else if [
                root.join("dual.rs"),
                root.join("directory_only").join("mod.rs"),
                root.join("hidden").join("nested.rs"),
            ]
            .contains(&path.to_owned())
            {
                true
            } else {
                panic!("unexpected module candidate {path}")
            }
        });
        assert_eq!(
            inspected,
            [
                root.join("missing.rs"),
                root.join("missing/mod.rs"),
                root.join("dual.rs"),
                root.join("directory_only.rs"),
                root.join("directory_only/mod.rs"),
                root.join("hidden/nested.rs"),
            ]
        );
        assert_eq!(
            found
                .iter()
                .map(|declaration| (declaration.target.clone(), declaration.excluded))
                .collect::<Vec<_>>(),
            [
                (None, false),
                (Some(root.join("dual.rs")), false),
                (Some(root.join("directory_only/mod.rs")), false),
                (Some(root.join("hidden/nested.rs")), true),
            ]
        );
        assert_eq!(owned_directory(Utf8Path::new(".")), None);
        assert_eq!(owned_directory(Utf8Path::new("")), None);
    }

    #[test]
    fn a_direct_path_attribute_can_own_a_file_outside_the_package_directory() {
        let source = Utf8Path::new("workspace/crates/app/src/lib.rs");
        let target = Utf8Path::new("workspace/crates/app/src/../../../scripts/shared.rs");
        let ast = parse("#[path = \"../../../scripts/shared.rs\"] mod shared;");
        let found = declarations_with(source, &ast, &CfgSet::unconditional(), |path| {
            assert_eq!(path, target);
            true
        });

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target.as_deref(), Some(target));
    }

    #[test]
    fn literal_includes_resolve_relative_to_the_source_even_in_inline_modules() {
        let source = Utf8Path::new("workspace/crates/app/src/lib.rs");
        let ast = parse("mod outer { include!(\"../../../scripts/shared.rs\",); }");
        let target = Utf8Path::new("workspace/crates/app/src/../../../scripts/shared.rs");
        let found = declarations_in_with(source, source.parent().unwrap(), &ast, &CfgSet::unconditional(), |path, beside| {
            assert_eq!(path, target);
            assert!(beside, "included source does not introduce a module directory");
            true
        });

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target.as_deref(), Some(target));
        assert!(!found[0].excluded);
    }

    #[test]
    fn expanding_attributes_preserve_shared_production_sources_and_configuration_gates() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        for item in [
            "#[production] struct Host;",
            "#[gen::production] struct Host;",
            "#[derive(gen::Production)] struct Host;",
            "#[cfg_attr(all(), gen::production)] struct Host;",
            "#[cfg_attr(all(), derive(gen::Production))] struct Host;",
            "#[cfg_attr(unknown, gen::production)] struct Host;",
            "use gen::Debug; #[derive(Debug)] struct Host;",
            "use gen::*; #[derive(Debug)] struct Host;",
            "#[gen::production] extern crate core as dependency;",
        ] {
            for gate in ["", "#[cfg(test)]", "#[cfg(any())]"] {
                let ast = parse(&format!(
                    "{gate} mod production {{ {item} }}
                     #[cfg(test)] mod tests {{ include!(\"shared.rs\"); }}"
                ));
                let cfg = CfgSet::parse("").with_undecided(["unknown".to_owned()]);
                let graph = [
                    (root.clone(), declarations_with(&root, &ast, &cfg, |path| path == shared)),
                    (shared.clone(), Vec::new()),
                ];
                assert_eq!(
                    excluded_files_with(std::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared),
                    !gate.is_empty(),
                    "gate={gate}, item={item}"
                );
            }
        }
    }

    #[test]
    fn malformed_conditional_attributes_remain_unresolved() {
        let cfg = CfgSet::parse("");
        for (meta, expanding) in [
            ("cfg_attr", true),
            ("cfg_attr(=)", true),
            ("cfg_attr(all())", true),
            ("cfg_attr(any(), unknown)", false),
            ("cfg_attr(all(), allow(unused))", false),
            ("cfg_attr(all(), unknown)", true),
        ] {
            assert_eq!(
                expanding_attribute(&syn::parse_str(meta).unwrap(), &cfg, false, &HashSet::default(), None),
                expanding,
                "{meta}"
            );
        }
    }

    #[test]
    fn attribute_expansion_checks_every_conditional_and_derive_argument() {
        let cfg = CfgSet::parse("");
        for (meta, shadowed, aliases, expanding) in [
            ("cfg_attr(all(), allow(unused), custom)", false, vec![], true),
            ("cfg_attr(all(), derive(Clone))", false, vec![], false),
            ("cfg_attr(all(), derive(Clone))", true, vec![], true),
            ("derive(Clone, Custom)", false, vec![], true),
            ("derive(Clone)", true, vec![], true),
            ("derive(Clone)", false, vec![], false),
            ("derive(Custom)", false, vec![], true),
            ("derive(Debug)", false, vec!["Debug"], true),
            ("derive", false, vec![], true),
            ("derive(=)", false, vec![], true),
        ] {
            let aliases = aliases.into_iter().map(str::to_owned).collect();
            assert_eq!(
                expanding_attribute(&syn::parse_str(meta).unwrap(), &cfg, shadowed, &aliases, None),
                expanding,
                "{meta}, shadowed={shadowed}, aliases={aliases:?}"
            );
        }
    }

    #[test]
    fn expansion_and_macro_import_edges_keep_their_item_exclusion() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        for item in [
            "#[custom] impl Host {}",
            "#[custom] trait Alias = Copy;",
            "#[custom] type Alias = u8;",
            "#[custom] use dependency::Value;",
            "#[custom] mod outside;",
            "#[macro_use] extern crate dependency;",
        ] {
            for gate in ["", "#[cfg(test)]", "#[cfg(any())]"] {
                let ast = parse(&format!("{gate} {item}"));
                let found = declarations_with(source, &ast, &CfgSet::parse(""), |_| false);
                assert_eq!(
                    found
                        .iter()
                        .filter(|edge| edge.kind == DeclarationKind::Inclusion)
                        .map(|edge| (edge.target.as_deref(), edge.excluded))
                        .collect::<Vec<_>>(),
                    [(None, !gate.is_empty())],
                    "{gate} {item}"
                );
            }
        }
    }

    #[test]
    fn inclusion_names_restore_depth_and_grouped_import_prefixes() {
        for (text, shadowed, aliases) in [
            ("#[custom] mod container {}", true, vec![]),
            ("#[cfg_attr(test, custom)] struct Host;", true, vec![]),
            ("#[cfg_attr(not(test), custom)] struct Host;", true, vec![]),
            ("mod container { #[custom] mod nested {} }", false, vec![]),
            ("fn local() {} use dependency::Visible;", false, vec!["Visible"]),
            ("mod container { fn local() {} } use dependency::Visible;", false, vec!["Visible"]),
            ("fn local() { use dependency::Hidden; }", false, vec![]),
            ("use outer::{inner::{self}, self};", false, vec!["outer", "inner"]),
            ("use dependency::include; macro unrelated() {}", true, vec!["include"]),
        ] {
            let (actual_shadowed, actual_aliases) = inclusion_names(&parse(text), &CfgSet::parse(""));
            assert_eq!(actual_shadowed, shadowed, "{text}");
            assert_eq!(actual_aliases, aliases.into_iter().map(str::to_owned).collect(), "{text}");
        }
    }

    #[test]
    fn builtin_inclusion_paths_reject_other_names_and_extra_segments() {
        for (path, builtin) in [
            ("include", true),
            ("std::include", true),
            ("core::include", true),
            ("::std::include", true),
            ("std::render", false),
            ("dependency::include", false),
            ("std::nested::include", false),
            ("std", false),
            ("dependency", false),
        ] {
            assert_eq!(builtin_inclusion(&syn::parse_str(path).unwrap()), builtin, "{path}");
        }
    }

    #[test]
    fn inclusion_macro_definitions_require_the_definition_keyword_and_punctuation() {
        for (tokens, defining) in [
            ("macro_rules! include {}", true),
            ("macro_rules! $name {}", true),
            ("macro include() {}", true),
            ("macro $name() {}", true),
            ("(macro_rules! include {})", true),
            ("macro_rules + include {}", false),
            ("macro_rules include {}", false),
            ("macro_rules! other {}", false),
            ("macro_rules!", false),
            ("macro other() {}", false),
            ("other include", false),
        ] {
            assert_eq!(defines_inclusion_macro(tokens.parse().unwrap()), defining, "{tokens}");
        }
    }

    #[test]
    fn inert_and_inactive_attributes_do_not_prevent_test_only_source_exclusions() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        for attribute in [
            "#[derive(Clone, Debug)]",
            "#[doc = \"Host\"]",
            "#[cfg_attr(any(), gen::production)]",
            "#[cfg_attr(any(), derive(gen::Production))]",
        ] {
            let ast = parse(&format!(
                "{attribute} struct Host;
                 #[cfg(test)] mod tests {{ include!(\"shared.rs\"); }}"
            ));
            let graph = [
                (
                    root.clone(),
                    declarations_with(&root, &ast, &CfgSet::parse(""), |path| path == shared),
                ),
                (shared.clone(), Vec::new()),
            ];
            assert!(
                excluded_files_with(std::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared),
                "{attribute}"
            );
        }
    }

    #[test]
    fn inclusion_gates_follow_all_item_kinds_and_expression_attributes() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        for item in [
            "const VALUE: u32 = include!(\"value.rs\");",
            "enum E { A = include!(\"value.rs\") }",
            "unsafe extern \"C\" { fn foreign(_: include!(\"value.rs\")); }",
            "static VALUE: u32 = include!(\"value.rs\");",
            "trait T { const VALUE: u32 = include!(\"value.rs\"); }",
            "union U { value: include!(\"value.rs\") }",
            "fn f() { let _ = #[cfg(test)] include!(\"value.rs\"); }",
        ] {
            let ast = parse(&format!("#[cfg(test)] {item}"));
            let found = declarations_with(source, &ast, &CfgSet::parse(""), |_| true);
            assert_eq!(
                found.iter().map(|edge| (edge.target.as_deref(), edge.excluded)).collect::<Vec<_>>(),
                [(Some(Utf8Path::new("workspace/src/value.rs")), true)],
                "{item}"
            );
        }
        let ast = parse("#[cfg(test)] trait Alias = Copy;");
        assert!(
            declarations_with(source, &ast, &CfgSet::parse(""), |_| panic!(
                "a trait alias does not include source"
            ))
            .is_empty()
        );
        let ast = parse("macro local() {}");
        assert!(
            declarations_with(source, &ast, &CfgSet::parse(""), |_| panic!(
                "an opaque macro definition does not establish an inclusion"
            ))
            .is_empty()
        );
    }

    #[test]
    fn macro_ownership_requires_contiguous_qualification_or_a_known_alias() {
        let aliases = HashSet::from_iter(["load".to_owned()]);
        for (tokens, owns_source) in [
            ("render!()", false),
            ("helper render!()", false),
            ("helper::marker render!()", false),
            ("helper::$marker render!()", false),
            ("helper::+render!()", false),
            ("helper:::render!()", false),
            ("helper::0 render!()", false),
            ("helper::{} render!()", false),
            ("helper!:render!()", false),
            ("helper: marker render!()", false),
            ("helper::render!()", true),
            ("helper::$render!()", true),
            ("(helper::render!())", true),
            ("load!()", true),
        ] {
            assert_eq!(
                mentions_source_ownership(tokens.parse().unwrap(), &aliases),
                owns_source,
                "{tokens}"
            );
        }
    }

    #[test]
    fn builtin_include_paths_preserve_test_only_source_edges() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let target = Utf8Path::new("workspace/src/value.rs");
        for path in ["include", "std::include", "core::include"] {
            let ast = parse(&format!("#[cfg(test)] {path}!(\"value.rs\");"));
            let found = declarations_with(source, &ast, &CfgSet::parse(""), |candidate| candidate == target);
            assert_eq!(
                found.iter().map(|edge| (edge.target.as_deref(), edge.excluded)).collect::<Vec<_>>(),
                [(Some(target), true)],
                "{path}"
            );
        }
    }

    #[test]
    fn inclusion_gates_follow_impl_and_trait_members() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let helper = Utf8Path::new("workspace/src/helpers.rs");
        for item in [
            "trait T { GATE fn check() { include!(\"helpers.rs\"); } }",
            "trait T { GATE const VALUE: u32 = include!(\"helpers.rs\"); }",
            "trait T { GATE type Value = include!(\"helpers.rs\"); }",
            "trait T { GATE include!(\"helpers.rs\"); }",
            "impl T { GATE fn check() { include!(\"helpers.rs\"); } }",
            "impl T { GATE const VALUE: u32 = include!(\"helpers.rs\"); }",
            "impl T { GATE type Value = include!(\"helpers.rs\"); }",
            "impl T { GATE include!(\"helpers.rs\"); }",
        ] {
            for gate in ["", "#[cfg(test)]", "#[cfg(any())]"] {
                let ast = parse(&item.replace("GATE", gate));
                let found = declarations_with(source, &ast, &CfgSet::parse(""), |path| path == helper);
                assert_eq!(
                    found.iter().map(|edge| (edge.target.as_deref(), edge.excluded)).collect::<Vec<_>>(),
                    [(Some(helper), !gate.is_empty())],
                    "{item}, gate={gate}"
                );
            }
        }
    }

    #[test]
    fn unparsed_members_preserve_neighboring_inclusion_gates() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let helper = Utf8Path::new("workspace/src/helpers.rs");
        let production = Utf8Path::new("workspace/src/production.rs");
        let mut ast = parse(
            "impl T {
                #[cfg(test)] const TEST: () = include!(\"helpers.rs\");
                const LIVE: () = include!(\"production.rs\");
             }
             trait U {
                #[cfg(test)] const TEST: () = include!(\"helpers.rs\");
                const LIVE: () = include!(\"production.rs\");
             }",
        );
        let [Item::Impl(implementation), Item::Trait(declaration)] = ast.items.as_mut_slice() else {
            panic!("the fixture contains one impl and one trait");
        };
        implementation.items.insert(1, syn::ImplItem::Verbatim(TokenStream::new()));
        declaration.items.insert(1, syn::TraitItem::Verbatim(TokenStream::new()));
        let found = declarations_with(source, &ast, &CfgSet::parse(""), |path| path == helper || path == production);
        assert_eq!(
            found.iter().map(|edge| (edge.target.as_deref(), edge.excluded)).collect::<Vec<_>>(),
            [
                (Some(helper), true),
                (Some(production), false),
                (Some(helper), true),
                (Some(production), false)
            ]
        );
    }

    #[test]
    fn statement_expression_and_match_arm_gates_exclude_only_the_gated_source() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helper = Utf8PathBuf::from("workspace/src/helpers.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        for (gate, excluded) in [
            ("", false),
            ("#[cfg(test)]", true),
            ("#[cfg(any())]", true),
            ("#[cfg_attr(all(), cfg(test))]", true),
            ("#[cfg_attr(any(), cfg(test))]", false),
        ] {
            for included in [
                "GATE include!(\"helpers.rs\");",
                "GATE { include!(\"helpers.rs\"); }",
                "GATE { { include!(\"helpers.rs\"); } }",
                "GATE unsafe { include!(\"helpers.rs\"); }",
                "GATE &raw const *{ include!(\"helpers.rs\"); &0 };",
                "GATE if true { include!(\"helpers.rs\"); }",
                "GATE match () { () => { include!(\"helpers.rs\"); } }",
                "match true { GATE true => { include!(\"helpers.rs\"); }, false => { include!(\"production.rs\"); } }",
            ] {
                let included = included.replace("GATE", gate);
                let ast = parse(&format!("fn f() {{ {included} include!(\"production.rs\"); }}"));
                let graph = [
                    (
                        root.clone(),
                        declarations_with(&root, &ast, &CfgSet::parse(""), |path| path == helper || path == production),
                    ),
                    (helper.clone(), Vec::new()),
                    (production.clone(), Vec::new()),
                ];
                let expected = if excluded {
                    HashSet::from_iter([helper.clone()])
                } else {
                    HashSet::default()
                };
                assert_eq!(
                    excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                    expected,
                    "{included}"
                );
            }
        }
    }

    #[test]
    fn local_statement_gates_preserve_test_only_module_exclusions() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helper = Utf8PathBuf::from("workspace/src/helpers.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        for gate in ["", "#[cfg(test)]", "#[cfg(any())]", "#[cfg_attr(all(), cfg(test))]"] {
            for body in [
                format!("{gate} let _ = foreign::make!();"),
                format!("{gate} let _ = foreign::include!(\"production.rs\");"),
                format!("{gate} {{ use foreign::load; let _ = load!(\"production.rs\"); }}"),
            ] {
                let ast = parse(&format!("#[cfg(test)] mod helpers; fn f() {{ {body} }}"));
                let graph = [
                    (
                        root.clone(),
                        declarations_with(&root, &ast, &CfgSet::parse(""), |path| path == helper || path == production),
                    ),
                    (helper.clone(), Vec::new()),
                    (production.clone(), Vec::new()),
                ];
                let expected = if gate.is_empty() {
                    HashSet::default()
                } else {
                    HashSet::from_iter([helper.clone()])
                };
                assert_eq!(
                    excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                    expected,
                    "{body}"
                );
            }
        }
    }

    #[test]
    fn test_only_includes_exclude_helpers_and_descendants_but_keep_live_alternatives() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helper = Utf8PathBuf::from("workspace/src/helpers.rs");
        let child = Utf8PathBuf::from("workspace/src/helpers/child.rs");
        let cfg = CfgSet::parse("").with_test();
        for (extra, excluded) in [("", true), ("include!(\"helpers.rs\");", false), ("mod helpers;", false)] {
            let ast = parse(&format!(
                "#[cfg(test)] mod tests {{ mod nested {{ include!(\"helpers.rs\"); }} }} {extra}"
            ));
            let graph = [
                (root.clone(), declarations_with(&root, &ast, &cfg, |path| path == helper)),
                (
                    helper.clone(),
                    vec![
                        Declaration {
                            target: Some(child.clone()),
                            kind: DeclarationKind::Inclusion,
                            excluded: false,
                        },
                        Declaration {
                            target: None,
                            kind: DeclarationKind::Inclusion,
                            excluded: false,
                        },
                    ],
                ),
                (child.clone(), vec![]),
            ];
            let found = excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned);
            assert_eq!(found.contains(&helper), excluded, "{extra}");
            assert_eq!(found.contains(&child), excluded, "{extra}");
        }
    }

    #[test]
    fn cross_file_inclusion_aliases_keep_live_sources_eligible() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let production = Utf8PathBuf::from("workspace/src/prod.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        let cfg = CfgSet::parse("");
        let root_ast = parse("use std::include as load; mod prod; #[cfg(test)] mod tests { include!(\"shared.rs\"); }");
        for (body, excluded) in [
            ("super::load!(\"shared.rs\");", false),
            ("use super::load; load!(\"shared.rs\");", false),
            ("use super::*; load!(\"shared.rs\");", false),
            ("#[cfg(test)] mod tests { super::super::load!(\"shared.rs\"); }", true),
        ] {
            let graph = [
                (
                    root.clone(),
                    declarations_with(&root, &root_ast, &cfg, |path| path == production || path == shared),
                ),
                (
                    production.clone(),
                    declarations_with(&production, &parse(body), &cfg, |_| {
                        panic!("unresolved macro paths need no file lookup")
                    }),
                ),
            ];
            let found = excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned);
            assert_eq!(found.contains(&shared), excluded, "{body}");
        }
    }

    #[test]
    fn ordinary_local_macros_preserve_known_test_module_exclusions() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let checks = Utf8PathBuf::from("workspace/src/checks.rs");
        let ast = parse(
            "macro_rules! identity { ($value:expr) => { $value }; } const VALUE: u8 = identity!(std::u8::MAX); #[cfg(test)] mod checks;",
        );
        let graph = [(
            root.clone(),
            declarations_with(&root, &ast, &CfgSet::unconditional(), |path| path == checks),
        )];
        assert_eq!(
            excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
            HashSet::from_iter([checks])
        );
    }

    #[test]
    fn nested_include_definitions_do_not_shadow_sibling_inclusions() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helpers = Utf8PathBuf::from("workspace/src/helpers.rs");
        for owner in [
            "fn unrelated() { macro_rules! include { ($p:literal) => {} } }",
            "mod unrelated { macro_rules! include { ($p:literal) => {} } }",
            "fn unrelated() { { macro_rules! include { ($p:literal) => {} } } }",
            "fn unrelated() { macro include($p:literal) {} }",
            "mod unrelated { macro include($p:literal) {} }",
        ] {
            let ast = parse(&format!("{owner} #[cfg(test)] include!(\"helpers.rs\");"));
            let graph = [(
                root.clone(),
                declarations_with(&root, &ast, &CfgSet::unconditional(), |path| path == helpers),
            )];
            assert_eq!(
                excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                HashSet::from_iter([helpers.clone()]),
                "{owner}"
            );
        }
    }

    #[test]
    fn nested_glob_imports_preserve_sibling_exclusions_and_local_uncertainty() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helpers = Utf8PathBuf::from("workspace/src/helpers.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        for scope in [
            "#[cfg(test)] mod tests { use super::*; include!(\"production.rs\"); }",
            "#[test] fn checks() { use crate::*; include!(\"production.rs\"); }",
        ] {
            let ast = parse(&format!(
                "#[cfg(test)] mod helpers; fn production() {{ println!(\"production\"); }} {scope}"
            ));
            let graph = [(
                root.clone(),
                declarations_with(&root, &ast, &CfgSet::unconditional(), |path| path == helpers || path == production),
            )];
            assert_eq!(
                excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                HashSet::from_iter([helpers.clone()]),
                "{scope}"
            );
        }
    }

    #[test]
    fn nested_named_imports_do_not_leak_into_sibling_scopes() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helpers = Utf8PathBuf::from("workspace/src/helpers.rs");
        for owner in ["mod unrelated", "fn unrelated()"] {
            for import in ["use custom::include;", "use custom::identity;"] {
                let ast = parse(&format!(
                    "macro_rules! identity {{ ($value:expr) => {{ $value }}; }} \
                     {owner} {{ {import} }} fn production() {{ identity!(1); }} \
                     #[cfg(test)] include!(\"helpers.rs\");"
                ));
                let graph = [(
                    root.clone(),
                    declarations_with(&root, &ast, &CfgSet::unconditional(), |path| path == helpers),
                )];
                assert_eq!(
                    excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                    HashSet::from_iter([helpers.clone()]),
                    "{owner}, {import}"
                );
            }
        }
    }

    #[test]
    fn nested_named_imports_keep_local_and_descendant_calls_unresolved() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helpers = Utf8PathBuf::from("workspace/src/helpers.rs");
        for scope in [
            "mod production { use custom::emit as load; pub fn run() { load!(\"helpers.rs\"); } }",
            "fn production() { use custom::emit as load; { load!(\"helpers.rs\"); } }",
        ] {
            let ast = parse(&format!("#[cfg(test)] include!(\"helpers.rs\"); {scope}"));
            let graph = [(
                root.clone(),
                declarations_with(&root, &ast, &CfgSet::unconditional(), |path| path == helpers),
            )];
            assert!(
                excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).is_empty(),
                "{scope}"
            );
        }
    }

    #[test]
    fn scoped_macro_imports_cross_resolved_inclusions_without_leaking_to_siblings() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let bridge = Utf8PathBuf::from("workspace/src/bridge.rs");
        let helpers = Utf8PathBuf::from("workspace/src/helpers.rs");
        let cfg = CfgSet::unconditional();
        for owner in ["mod production", "fn production()"] {
            for gate in ["", "#[cfg(test)]"] {
                for body in ["load!(\"helpers.rs\");", "pub fn helper() {}"] {
                    let root_ast = parse(&format!(
                        "{owner} {{ use std::include as load; {gate} include!(\"bridge.rs\"); }} \
                         #[cfg(test)] include!(\"helpers.rs\");"
                    ));
                    let bridge_ast = parse(body);
                    let helpers_ast = parse("pub fn helper() {}");
                    let graph = [(&root, &root_ast), (&bridge, &bridge_ast), (&helpers, &helpers_ast)]
                        .into_iter()
                        .map(|(path, ast)| {
                            (
                                path.clone(),
                                declarations_with(path, ast, &cfg, |target| target == bridge || target == helpers),
                            )
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&helpers),
                        !gate.is_empty() || !body.starts_with("load!"),
                        "{owner}, {gate}, {body}"
                    );
                }
            }
        }
    }

    #[test]
    fn local_include_definitions_keep_own_invocations_unresolved() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        for owner in ["fn checks()", "mod checks"] {
            let ast = parse(&format!(
                "#[cfg(test)] {owner} {{ macro_rules! include {{ ($p:literal) => {{}} }} include!(\"production.rs\"); }}"
            ));
            let graph = [(
                root.clone(),
                declarations_with(&root, &ast, &CfgSet::unconditional(), |path| path == production),
            )];
            assert!(
                !excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&production),
                "{owner}"
            );
        }
    }

    #[test]
    fn exported_nested_include_definitions_still_shadow_root_calls() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helpers = Utf8PathBuf::from("workspace/src/helpers.rs");
        for owner in ["fn unrelated()", "mod unrelated"] {
            for attribute in ["#[macro_export]", "#[cfg_attr(test, macro_export)]"] {
                let ast = parse(&format!(
                    "{owner} {{ {attribute} macro_rules! include {{ ($p:literal) => {{}} }} }} \
                     #[cfg(test)] include!(\"helpers.rs\");"
                ));
                let graph = [(
                    root.clone(),
                    declarations_with(&root, &ast, &CfgSet::unconditional(), |path| path == helpers),
                )];
                assert!(
                    excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).is_empty(),
                    "{owner}, {attribute}"
                );
            }
        }
    }

    #[test]
    fn live_macro_wrappers_keep_included_sources_eligible() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        let cfg = CfgSet::parse("");
        for (wrapper, excluded) in [
            ("macro provide() { std::include!(\"shared.rs\"); } provide!();", false),
            (
                "#[cfg(test)] mod wrappers { macro provide() { std::include!(\"shared.rs\"); } provide!(); }",
                true,
            ),
            (
                "macro_rules! production { () => { include!(\"shared.rs\"); } } production!();",
                false,
            ),
            (
                "#[cfg(test)] mod wrappers { macro_rules! production { () => { include!(\"shared.rs\"); } } production!(); }",
                true,
            ),
            ("thread_local! { static TEXT: &'static str = include_str!(\"shared.rs\"); }", false),
            ("fn value() { let _ = vec![include_bytes!(\"shared.rs\")]; }", false),
            ("#[cfg(test)] fn value() { let _ = vec![include_bytes!(\"shared.rs\")]; }", true),
            ("macro_rules! production { () => { mod shared; }; } production!();", false),
            ("use snippets::load; macro_rules! relay { () => { load!(); } } relay!();", false),
            (
                "use std::include as load; macro_rules! relay { ($m:ident, $p:literal) => { $m!($p); }; } relay!(load, \"shared.rs\");",
                false,
            ),
            ("macro_rules! relay { () => { snippets::load!(); } } relay!();", false),
            (
                "macro_rules! relay { ($m:ident) => { foreign::$m!(\"shared.rs\"); } } relay!(load);",
                false,
            ),
            (
                "macro_rules! imports { () => { use snippets::load; } } imports!(); load!(\"shared.rs\");",
                false,
            ),
            (
                "#[cfg(test)] mod wrappers { use snippets::load; macro_rules! relay { () => { load!(); } } relay!(); }",
                true,
            ),
            (
                "#[cfg(test)] mod wrappers { macro_rules! relay { ($m:ident) => { foreign::$m!(\"shared.rs\"); } } relay!(load); }",
                true,
            ),
            (
                "#[cfg(test)] mod wrappers { macro_rules! imports { () => { use snippets::load; } } imports!(); load!(\"shared.rs\"); }",
                true,
            ),
            (
                "#[cfg(test)] mod wrappers { use std::include as load; macro_rules! relay { ($m:ident, $p:literal) => { $m!($p); }; } relay!(load, \"shared.rs\"); }",
                true,
            ),
        ] {
            let ast = parse(&format!("#[cfg(test)] mod tests {{ include!(\"shared.rs\"); }} {wrapper}"));
            let graph = [(root.clone(), declarations_with(&root, &ast, &cfg, |path| path == shared))];
            assert_eq!(
                excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared),
                excluded,
                "{wrapper}"
            );
        }
    }

    #[test]
    fn included_macros_inherit_imports_from_their_including_scope() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let macros = Utf8PathBuf::from("workspace/src/macros.rs");
        let relay = Utf8PathBuf::from("workspace/src/relay.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        let cfg = CfgSet::unconditional();
        for nested in [false, true] {
            let include = if nested { "relay.rs" } else { "macros.rs" };
            let root_ast = parse(&format!(
                "use std::include as emit; include!(\"{include}\"); load!(\"shared.rs\"); \
                 #[cfg(test)] mod tests {{ include!(\"shared.rs\"); }}"
            ));
            let macros_ast = parse("macro_rules! load { ($path:literal) => { emit!($path); } }");
            let relay_ast = parse("include!(\"macros.rs\");");
            let graph = [(&root, &root_ast), (&macros, &macros_ast), (&relay, &relay_ast)]
                .into_iter()
                .map(|(path, ast)| {
                    (
                        path.clone(),
                        declarations_with(path, ast, &cfg, |target| target == macros || target == shared || target == relay),
                    )
                })
                .collect::<Vec<_>>();
            assert!(
                !excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared),
                "nested={nested}"
            );
        }
    }

    #[test]
    fn included_modules_cannot_borrow_the_standalone_files_module_directory() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        let wrong_shared = Utf8PathBuf::from("workspace/src/production/shared.rs");
        let cfg = CfgSet::unconditional();
        for gate in ["", "#[cfg(test)]"] {
            for wrong_directory_exists in [false, true] {
                let root_ast = parse(&format!(
                    "{gate} include!(\"production.rs\"); #[cfg(test)] mod tests {{ include!(\"shared.rs\"); }}"
                ));
                let production_ast = parse("mod shared;");
                let shared_ast = parse("pub fn shared_value() -> u8 { 1 }");
                let graph = [(&root, &root_ast), (&production, &production_ast), (&shared, &shared_ast)]
                    .into_iter()
                    .map(|(path, ast)| {
                        (
                            path.clone(),
                            declarations_with(path, ast, &cfg, |target| {
                                target == production || target == shared || wrong_directory_exists && target == wrong_shared
                            }),
                        )
                    })
                    .collect::<Vec<_>>();
                let excluded = excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned);
                assert_eq!(
                    excluded.contains(&shared),
                    !gate.is_empty(),
                    "gate={gate}, wrong_directory_exists={wrong_directory_exists}"
                );
                assert_eq!(
                    excluded.contains(&production),
                    !gate.is_empty(),
                    "the known included file retains its gate"
                );
                assert!(
                    !excluded.contains(&wrong_shared),
                    "a standalone module-directory guess cannot exclude unrelated source"
                );
            }
        }
    }

    #[test]
    fn uninspected_live_inclusions_prevent_test_only_exclusions() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let included = Utf8PathBuf::from("workspace/src/prod.inc");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        for inspected in [false, true] {
            for live in [false, true] {
                let gating = if live { "" } else { "#[cfg(test)]" };
                let ast = parse(&format!(
                    "{gating} include!(\"prod.inc\"); #[cfg(test)] mod tests {{ include!(\"shared.rs\"); }}"
                ));
                let mut graph = vec![(
                    root.clone(),
                    declarations_with(&root, &ast, &CfgSet::unconditional(), |target| {
                        target == included || target == shared
                    }),
                )];
                if inspected {
                    graph.push((included.clone(), Vec::new()));
                }
                assert_eq!(
                    excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared),
                    inspected || !live,
                    "inspected={inspected}, live={live}"
                );
            }
        }
    }

    #[test]
    fn included_macro_imports_preserve_production_source_ownership() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let imports = Utf8PathBuf::from("workspace/src/imports.rs");
        let relay = Utf8PathBuf::from("workspace/src/relay.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        let cfg = CfgSet::unconditional();
        for (contents, excluded) in [
            ("use std::include as load;", false),
            (
                "macro_rules! include { ($path:literal) => {} } macro_rules! load { ($path:literal) => {} }",
                false,
            ),
            ("macro_rules! load { ($path:literal) => {} }", true),
        ] {
            for nested in [false, true] {
                for test_reference in [
                    "#[cfg(test)] mod tests { include!(\"shared.rs\"); }",
                    "#[cfg(test)] #[path = \"shared.rs\"] mod tests;",
                ] {
                    let include = if nested { "relay.rs" } else { "imports.rs" };
                    let root_ast = parse(&format!(
                        "#[cfg(test)] include!(\"{include}\"); #[cfg(not(test))] include!(\"{include}\"); \
                         load!(\"shared.rs\"); {test_reference}"
                    ));
                    let imports_ast = parse(contents);
                    let relay_ast = parse("include!(\"imports.rs\");");
                    let graph = [(&root, &root_ast), (&imports, &imports_ast), (&relay, &relay_ast)]
                        .into_iter()
                        .map(|(path, ast)| {
                            (
                                path.clone(),
                                declarations_with(path, ast, &cfg, |target| target == imports || target == shared || target == relay),
                            )
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared),
                        excluded,
                        "{contents}, nested={nested}, {test_reference}"
                    );
                }
            }
        }
    }

    #[test]
    fn macro_use_imports_keep_direct_and_inherited_production_inclusions_eligible() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let production = Utf8PathBuf::from("workspace/src/prod.rs");
        let shared = Utf8PathBuf::from("workspace/src/shared.rs");
        let cfg = CfgSet::parse("");
        for attribute in [
            "#[macro_use]",
            "#[macro_use(load)]",
            "#[cfg_attr(flag, macro_use)]",
            "#[cfg_attr(flag, cfg_attr(other, macro_use(load)))]",
        ] {
            for inherited in [false, true] {
                let source = format!(
                    "{attribute} extern crate snippets; {} #[cfg(test)] mod tests {{include!(\"shared.rs\");}}",
                    if inherited { "mod prod;" } else { "load!(\"shared.rs\");" }
                );
                let graph = [
                    (
                        root.clone(),
                        declarations_with(&root, &parse(&source), &cfg, |path| path == production || path == shared),
                    ),
                    (
                        production.clone(),
                        declarations_with(&production, &parse("load!(\"shared.rs\");"), &cfg, |_| true),
                    ),
                ];
                assert!(
                    !excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared),
                    "{attribute}, inherited={inherited}"
                );
            }
        }
        let ast = parse("extern crate snippets; #[cfg(test)] mod tests {include!(\"shared.rs\");}");
        let graph = [(root.clone(), declarations_with(&root, &ast, &cfg, |path| path == shared))];
        assert!(excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&shared));
    }

    #[test]
    fn macro_use_modules_keep_sibling_inclusion_arguments_eligible() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let macros = Utf8PathBuf::from("workspace/src/macros.rs");
        let checks = Utf8PathBuf::from("workspace/src/checks.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        let cfg = CfgSet::unconditional();
        let macros_ast = parse("macro_rules! include { ($path:literal) => {} }");
        let checks_ast = parse("include!(\"production.rs\");");
        for (attribute, excludes_production) in [
            ("", true),
            ("#[macro_use]", false),
            ("#[cfg_attr(test, macro_use)]", false),
            ("#[cfg_attr(test, cfg_attr(test, macro_use))]", false),
        ] {
            let root_ast = parse(&format!("#[cfg(test)] {attribute} mod macros; #[cfg(test)] mod checks;"));
            let graph = [(&root, &root_ast), (&macros, &macros_ast), (&checks, &checks_ast)]
                .into_iter()
                .map(|(path, ast)| {
                    (
                        path.clone(),
                        declarations_with(path, ast, &cfg, |target| {
                            target == macros || target == checks || target == production
                        }),
                    )
                })
                .collect::<Vec<_>>();
            let excluded = excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned);
            assert!(excluded.contains(&macros), "{attribute}: {excluded:?}");
            assert!(excluded.contains(&checks), "{attribute}: {excluded:?}");
            assert_eq!(excluded.contains(&production), excludes_production, "{attribute}: {excluded:?}");
        }
    }

    #[test]
    fn inherited_include_macros_preserve_arguments_without_retaining_known_test_modules() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let checks = Utf8PathBuf::from("workspace/src/checks.rs");
        let deep = Utf8PathBuf::from("workspace/src/deep.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        let cfg = CfgSet::unconditional();
        for (name, shadowed) in [("include", true), ("unrelated", false)] {
            let root_ast = parse(&format!(
                "#[cfg(test)] macro_rules! {name} {{ ($path:literal) => {{}} }} #[cfg(test)] mod checks;"
            ));
            for nested in [false, true] {
                let checks_ast = parse(if nested {
                    "#[path = \"deep.rs\"] mod deep;"
                } else {
                    "include!(\"production.rs\");"
                });
                let mut graph = [(&root, &root_ast), (&checks, &checks_ast)]
                    .into_iter()
                    .map(|(path, ast)| {
                        (
                            path.clone(),
                            declarations_with(path, ast, &cfg, |target| target == checks || target == deep || target == production),
                        )
                    })
                    .collect::<Vec<_>>();
                if nested {
                    let deep_ast = parse("include!(\"production.rs\"); #[path = \"checks.rs\"] mod cycle;");
                    graph.push((
                        deep.clone(),
                        declarations_with(&deep, &deep_ast, &cfg, |target| target == checks || target == production),
                    ));
                }
                let excluded = excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned);
                assert!(excluded.contains(&checks), "{name}, nested={nested}: {excluded:?}");
                assert_eq!(excluded.contains(&deep), nested, "{name}, nested={nested}: {excluded:?}");
                assert_eq!(excluded.contains(&production), !shadowed, "{name}, nested={nested}: {excluded:?}");
            }
        }
    }

    #[test]
    fn grouped_self_imports_bind_the_prefix_without_leaking_to_siblings() {
        for (source, shadowed, names) in [
            ("use snippets::std::{self};", true, vec!["std"]),
            ("use snippets::core::{self};", true, vec!["core"]),
            ("use snippets::io::{self};", false, vec!["io"]),
            (
                "use snippets::{std::{self as harmless}, io::{self}};",
                false,
                vec!["harmless", "io"],
            ),
            ("use {snippets::std::{self}, snippets::io::{self}};", true, vec!["std", "io"]),
        ] {
            assert_eq!(
                inclusion_names(&parse(source), &CfgSet::parse("")),
                (shadowed, names.into_iter().map(str::to_owned).collect()),
                "{source}"
            );
        }
    }

    #[test]
    fn nested_standard_namespace_bindings_do_not_shadow_sibling_inclusions() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let helper = Utf8Path::new("workspace/src/helpers.rs");
        for declaration in [
            "mod std {}",
            "mod core {}",
            "extern crate core as std;",
            "extern crate std as core;",
        ] {
            for scope in ["mod unrelated", "fn unrelated()"] {
                let ast = parse(&format!(
                    "{scope} {{ {declaration} #[cfg(test)] include!(\"local.rs\"); }} \
                     #[cfg(test)] include!(\"helpers.rs\");"
                ));
                let found = declarations_with(source, &ast, &CfgSet::parse(""), |_| true);
                assert_eq!(
                    found.iter().map(|edge| (edge.target.as_deref(), edge.excluded)).collect::<Vec<_>>(),
                    [(None, true), (Some(helper), true)],
                    "{scope}: {declaration}"
                );
            }
        }
    }

    #[test]
    fn untrusted_test_only_inclusions_never_exclude_their_literal_argument() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        for source in [
            "mod std {} #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "mod core {} #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "macro include($path:literal) {} #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "#[cfg(test)] mod tests { custom::include!(\"production.rs\"); }",
            "macro_rules! include { ($path:literal) => {} } #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "use custom::include; #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "use custom::*; #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "extern crate external as std; #[cfg(test)] mod tests { std::include!(\"production.rs\"); }",
            "use snippets::std::{self}; #[cfg(test)] mod tests { std::include!(\"production.rs\"); }",
            "use snippets::core::{self}; #[cfg(test)] mod tests { core::include!(\"production.rs\"); }",
            "use snippets::{io::{self}, std::{self}}; #[cfg(test)] mod tests { std::include!(\"production.rs\"); }",
            "#[macro_use] extern crate snippets; #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "#[cfg(test)] #[macro_use] extern crate snippets; #[cfg(test)] mod tests { include!(\"production.rs\"); }",
            "#[cfg_attr(test, macro_use(include))] extern crate snippets; #[cfg(test)] mod tests { include!(\"production.rs\"); }",
        ] {
            let graph = [(root.clone(), declarations_with(&root, &parse(source), &CfgSet::parse(""), |_| true))];
            assert!(
                !excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned).contains(&production),
                "{source}"
            );
        }
    }

    #[test]
    fn opaque_test_only_expansions_keep_child_inclusion_arguments_eligible() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let checks = Utf8PathBuf::from("workspace/src/checks.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        let cfg = CfgSet::parse("");
        for (source, excluded) in [
            (
                "#[cfg(test)] #[macros::define_include] extern crate core as dependency; #[cfg(test)] mod checks;",
                Some(&checks),
            ),
            (
                "#[cfg(test)] #[macros::define_include] macro_rules! host { () => {} } #[cfg(test)] mod checks;",
                Some(&checks),
            ),
            (
                "#[cfg(test)] #[macros::define_include] struct Host; #[cfg(test)] mod checks;",
                Some(&checks),
            ),
            (
                "#[cfg(test)] #[derive(macros::DefineInclude)] struct Host; #[cfg(test)] mod checks;",
                Some(&checks),
            ),
            (
                "#[cfg_attr(test, macros::define_include)] struct Host; #[cfg(test)] mod checks;",
                Some(&checks),
            ),
            ("#[cfg(test)] foreign::define_include!(); #[cfg(test)] mod checks;", Some(&checks)),
            (
                "#[cfg(test)] define_include!(); use foreign::define_include; #[cfg(test)] mod checks;",
                Some(&checks),
            ),
            (
                "#[cfg(test)] macro_rules! generate { () => { foreign::define_include!(); }; } \
                 #[cfg(test)] generate!(); #[cfg(test)] mod checks;",
                Some(&checks),
            ),
            (
                "#[cfg(test)] mod checks { foreign::define_include!(); include!(\"production.rs\"); }",
                None,
            ),
            (
                "#[cfg(test)] fn check() { foreign::define_include!(); include!(\"production.rs\"); }",
                None,
            ),
            (
                "#[cfg(test)] mod unrelated { foreign::define_include!(); } #[cfg(test)] include!(\"production.rs\");",
                Some(&production),
            ),
            (
                "#[cfg(test)] fn unrelated() { foreign::define_include!(); } #[cfg(test)] include!(\"production.rs\");",
                Some(&production),
            ),
        ] {
            let graph = [
                (
                    root.clone(),
                    declarations_with(&root, &parse(source), &cfg, |path| path == checks || path == production),
                ),
                (
                    checks.clone(),
                    declarations_with(&checks, &parse("include!(\"production.rs\");"), &cfg, |path| path == production),
                ),
            ];
            let expected = excluded.into_iter().cloned().collect::<HashSet<_>>();
            assert_eq!(
                excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn opaque_scope_evidence_reaches_files_below_inline_modules() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let checks = Utf8PathBuf::from("workspace/src/wrapper/checks.rs");
        let production = Utf8PathBuf::from("workspace/src/wrapper/production.rs");
        let cfg = CfgSet::parse("");
        for source in [
            "#[cfg(test)] foreign::define_include!(); #[cfg(test)] mod wrapper { mod checks; }",
            "mod wrapper { #[cfg(test)] foreign::define_include!(); #[cfg(test)] mod checks; }",
        ] {
            let graph = [
                (root.clone(), declarations_with(&root, &parse(source), &cfg, |path| path == checks)),
                (
                    checks.clone(),
                    declarations_with(&checks, &parse("include!(\"production.rs\");"), &cfg, |path| path == production),
                ),
            ];
            assert_eq!(
                excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                HashSet::from_iter([checks.clone()]),
                "{source}"
            );
        }
    }

    #[test]
    fn generated_inclusion_macros_keep_child_module_arguments_unresolved() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let checks = Utf8PathBuf::from("workspace/src/checks.rs");
        let production = Utf8PathBuf::from("workspace/src/production.rs");
        let cfg = CfgSet::parse("");
        for (definition, shadowed) in [
            ("macro_rules! include { ($path:literal) => {}; }", true),
            ("macro include($path:literal) {}", true),
            ("macro_rules! $name { ($path:literal) => {}; }", true),
            ("macro $name($path:literal) {}", true),
            ("macro_rules! ordinary { ($path:literal) => {}; }", false),
            ("macro ordinary($path:literal) {}", false),
            ("let macro_rules = |value| value; macro_rules(0);", false),
        ] {
            let ast = parse(&format!(
                "#[cfg(test)] macro_rules! generate {{ ($name:ident) => {{ {definition} }}; }} \
                 #[cfg(test)] generate!(include); #[cfg(test)] mod checks;"
            ));
            let child = parse("include!(\"production.rs\");");
            let graph = [
                (root.clone(), declarations_with(&root, &ast, &cfg, |path| path == checks)),
                (checks.clone(), declarations_with(&checks, &child, &cfg, |path| path == production)),
            ];
            let expected = if shadowed {
                HashSet::from_iter([checks.clone()])
            } else {
                HashSet::from_iter([checks.clone(), production.clone()])
            };
            assert_eq!(
                excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned),
                expected,
                "{definition}"
            );
        }
    }

    #[test]
    fn uncertain_live_includes_prevent_exclusion_without_poisoning_test_only_includes() {
        let root = Utf8PathBuf::from("workspace/src/lib.rs");
        let helper = Utf8PathBuf::from("workspace/src/helpers.rs");
        let cfg = CfgSet::parse("");
        for (include, test_only_excluded) in [
            ("include!(concat!(\"helpers\", \".rs\"));", true),
            ("custom::include!(\"helpers.rs\");", true),
            ("macro_rules! include { ($path:literal) => {} } include!(\"helpers.rs\");", true),
            ("use custom::include as load; load!(\"helpers.rs\");", true),
        ] {
            for (scope, excluded) in [
                (include.to_owned(), false),
                (format!("#[test] fn test() {{ {include} }}"), test_only_excluded),
            ] {
                let ast = parse(&format!("#[cfg(test)] mod tests {{ include!(\"helpers.rs\"); }} {scope}"));
                let graph = [(root.clone(), declarations_with(&root, &ast, &cfg, |path| path == helper))];
                let found = excluded_files_with(core::slice::from_ref(&root), &graph, Utf8Path::to_owned);
                assert_eq!(found.contains(&helper), excluded, "{scope}");
            }
        }
    }

    #[test]
    fn conditional_module_path_prevents_proving_standalone_ownership() {
        for source in [
            r#"mod unrelated; mod outer { #[allow(dead_code)] #[cfg_attr(windows, allow(dead_code), path = "../../scripts/shared.rs")] mod shared; }"#,
            r#"#[cfg_attr(windows, cfg_attr(test, path = "../scripts/shared.rs"))] mod shared;"#,
            "#[cfg_attr(windows, 0)] mod malformed;",
        ] {
            assert!(has_conditional_path(&parse(source).items), "{source}");
        }

        for source in [
            r#"#[cfg_attr(path, allow(dead_code))] mod normal; #[path = "known.rs"] mod known;"#,
            r#"#[cfg_attr(windows, other_attr(flag, path = "known.rs"))] mod normal;"#,
            "#[cfg(windows)] mod normal;",
            "mod normal;",
            "fn normal() {}",
        ] {
            assert!(!has_conditional_path(&parse(source).items), "{source}");
        }
    }

    #[test]
    fn only_file_backed_modules_inside_blocks_need_the_ownership_safeguard() {
        let ast = parse("mod top; mod outer { fn run() { mod inline {} } mod sibling; }");
        assert!(block_local_module(&ast).is_none());

        let ast = parse(r#"mod outer { fn run() { #[path = "alt"] mod inner { mod shared; } } }"#);
        assert_eq!(block_local_module(&ast).map(ToString::to_string).as_deref(), Some("shared"));
    }

    #[test]
    fn exclusion_graph_continues_after_duplicate_live_nodes_and_excluded_nodes() {
        let path = |name: &str| Utf8PathBuf::from(name);
        let edge = |name: &str, excluded| Declaration {
            kind: DeclarationKind::Module,
            target: Some(path(name)),
            excluded,
        };
        let declared = vec![
            (
                path("root"),
                vec![
                    edge("later", false),
                    edge("duplicate", false),
                    edge("duplicate", false),
                    edge("excluded", true),
                    edge("later", true),
                ],
            ),
            (path("later"), vec![edge("leaf", false)]),
            (path("excluded"), vec![edge("child", false), edge("child", false)]),
            (path("child"), vec![edge("grandchild", false)]),
            (path("unreferenced"), vec![edge("orphan", false)]),
        ];
        assert_eq!(
            excluded_files(&[path("root")], &declared),
            [path("excluded"), path("child"), path("grandchild")].into_iter().collect()
        );
        let mut declared = declared;
        declared[0].1.push(edge("grandchild", false));
        assert_eq!(
            excluded_files(&[path("root")], &declared),
            [path("excluded"), path("child")].into_iter().collect()
        );
    }

    #[test]
    fn duplicate_inclusions_do_not_stop_scope_propagation_to_other_includers() {
        let edge = |kind, target: Option<&str>| Declaration {
            kind,
            target: target.map(Utf8PathBuf::from),
            excluded: false,
        };
        let declared = [
            (
                Utf8PathBuf::from("scope"),
                vec![
                    edge(DeclarationKind::MacroScope, None),
                    edge(DeclarationKind::Inclusion, Some("shared")),
                    edge(DeclarationKind::Inclusion, Some("duplicate")),
                    edge(DeclarationKind::Inclusion, Some("duplicate")),
                ],
            ),
            (Utf8PathBuf::from("shared"), Vec::new()),
            (Utf8PathBuf::from("duplicate"), Vec::new()),
            (
                Utf8PathBuf::from("parent"),
                vec![
                    edge(DeclarationKind::Inclusion, Some("shared")),
                    edge(DeclarationKind::MacroInvocation, None),
                ],
            ),
            (
                Utf8PathBuf::from("grandparent"),
                vec![
                    edge(DeclarationKind::Inclusion, Some("parent")),
                    edge(DeclarationKind::MacroInvocation, None),
                ],
            ),
        ];
        let resolved = resolved_declarations_with(&declared, Utf8Path::to_owned);
        for source in ["parent", "grandparent"] {
            assert_eq!(
                resolved.0[Utf8Path::new(source)]
                    .iter()
                    .map(|edge| (edge.kind, edge.target.as_deref()))
                    .collect::<Vec<_>>(),
                [(DeclarationKind::Inclusion, None), (DeclarationKind::Inclusion, None)],
                "{source}"
            );
        }
    }

    #[test]
    fn duplicate_shadowed_modules_do_not_stop_sibling_scope_propagation() {
        let edge = |kind, target: &str| Declaration {
            kind,
            target: Some(Utf8PathBuf::from(target)),
            excluded: false,
        };
        let declared = [
            (Utf8PathBuf::from("root"), vec![edge(DeclarationKind::ShadowedModule, "scope")]),
            (
                Utf8PathBuf::from("scope"),
                vec![
                    edge(DeclarationKind::Module, "sibling"),
                    edge(DeclarationKind::Module, "duplicate"),
                    edge(DeclarationKind::Module, "duplicate"),
                ],
            ),
            (Utf8PathBuf::from("duplicate"), Vec::new()),
            (Utf8PathBuf::from("sibling"), vec![edge(DeclarationKind::Inclusion, "payload")]),
        ];
        let resolved = resolved_declarations_with(&declared, Utf8Path::to_owned);
        assert_eq!(
            resolved.0[Utf8Path::new("sibling")]
                .iter()
                .map(|edge| (edge.kind, edge.target.as_deref()))
                .collect::<Vec<_>>(),
            [(DeclarationKind::Inclusion, None)]
        );
    }

    #[test]
    fn module_edges_do_not_import_macro_scope_into_unrelated_includers() {
        let edge = |kind, target: Option<&str>| Declaration {
            kind,
            target: target.map(Utf8PathBuf::from),
            excluded: false,
        };
        let declared = [
            (
                Utf8PathBuf::from("scope"),
                vec![
                    edge(DeclarationKind::MacroScope, None),
                    edge(DeclarationKind::Module, Some("module")),
                ],
            ),
            (Utf8PathBuf::from("module"), Vec::new()),
            (
                Utf8PathBuf::from("unrelated"),
                vec![
                    edge(DeclarationKind::Inclusion, Some("module")),
                    edge(DeclarationKind::MacroInvocation, None),
                ],
            ),
        ];
        let resolved = resolved_declarations_with(&declared, Utf8Path::to_owned);
        assert_eq!(
            resolved.0[Utf8Path::new("unrelated")]
                .iter()
                .map(|edge| (edge.kind, edge.target.as_deref()))
                .collect::<Vec<_>>(),
            [(DeclarationKind::Inclusion, Some(Utf8Path::new("module")))]
        );
    }

    #[test]
    fn a_file_stem_that_is_not_a_module_root_owns_a_subdirectory() {
        assert_eq!(owned_directory(Utf8Path::new("/a/src/lib.rs")), Some(Utf8PathBuf::from("/a/src")));
        assert_eq!(owned_directory(Utf8Path::new("/a/src/mod.rs")), Some(Utf8PathBuf::from("/a/src")));
        assert_eq!(owned_directory(Utf8Path::new("/a/src/de.rs")), Some(Utf8PathBuf::from("/a/src/de")));
    }

    #[test]
    fn a_cfg_test_declaration_is_recognised() {
        // The `fn` is here so that the filter below has a non-module item to reject, which is the
        // shape every real source file has.
        let ast = parse("fn not_a_module() {}\n#[cfg(test)]\nmod tests;\nmod real;");
        let gated: Vec<bool> = ast
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Mod(module) => Some(test_gated(&module.attrs)),
                _ => None,
            })
            .collect();

        assert_eq!(gated, vec![true, false]);
    }

    #[test]
    fn non_modules_and_inline_modules_do_not_stop_later_declarations() {
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).unwrap();
        let source = root.join("lib.rs");
        let first = root.join("inline").join("inside.rs");
        let decoy = root.join("inline.rs");
        let second = root.join("later.rs");

        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::write(&first, "").unwrap();
        std::fs::write(&decoy, "").unwrap();
        std::fs::write(&second, "").unwrap();
        let ast = parse("fn ordinary() {}\nmod inline { mod inside; }\nmod later;");
        let found = declarations(&source, &ast, &CfgSet::unconditional());

        assert_eq!(
            found
                .iter()
                .filter_map(|declaration| declaration.target.as_deref())
                .collect::<Vec<_>>(),
            [first.as_path(), second.as_path()]
        );
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_compound_gate_is_read_all_the_way_down() {
        // The parser this replaced looked one level deep, so `all(test, unix)` read as a plain
        // `unix` gate and the module below it was surveyed as production code.
        let ast = parse(concat!(
            "#[cfg(all(test, unix))]\nmod a;\n",
            "#[cfg(not(feature = \"x\"))]\n#[cfg(test)]\nmod b;\n",
            "#[cfg(all(unix, all(test, feature = \"x\")))]\nmod c;\n",
        ));
        let gated: Vec<bool> = ast
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Mod(module) => Some(test_gated(&module.attrs)),
                _ => None,
            })
            .collect();

        assert_eq!(gated, vec![true, true, true]);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_gate_a_production_build_can_also_satisfy_is_not_test_only() {
        // `any(test, …)` holds whenever the other arm does, so the module is compiled into the
        // library the run measures. Treating it as test code would drop every mutant in it.
        let ast = parse(concat!(
            "#[cfg(any(test, feature = \"runtime\"))]\nmod a;\n",
            "#[cfg(not(test))]\nmod b;\n",
            "#[cfg(any(all(test, unix), windows))]\nmod c;\n",
        ));
        let gated: Vec<bool> = ast
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Mod(module) => Some(test_gated(&module.attrs)),
                _ => None,
            })
            .collect();

        assert_eq!(gated, vec![false, false, false]);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_path_attribute_is_read() {
        let ast = parse("#[path = \"reader_tests.rs\"]\nmod tests;");
        let Item::Mod(module) = &ast.items[0] else {
            panic!("expected a module")
        };

        assert_eq!(path_attribute(&module.attrs), Some("reader_tests.rs".to_owned()));
    }

    #[test]
    fn a_path_attribute_resolves_beside_the_file_that_wrote_it() {
        // The rule that this got wrong first time. `mod name;` looks in the directory the file
        // owns, but `#[path]` looks in the directory the file sits in, and the two differ for
        // every file that is not `lib.rs`, `main.rs` or `mod.rs`.
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).unwrap();
        let declaring = root.join("de").join("reader_impl_tests.rs");
        let target = root.join("de").join("reader_tests.rs");

        std::fs::create_dir_all(root.join("de").as_std_path()).unwrap();
        std::fs::write(declaring.as_std_path(), "").unwrap();
        std::fs::write(target.as_std_path(), "").unwrap();

        let ast = parse("#[cfg(test)]\n#[path = \"reader_tests.rs\"]\nmod tests;");
        let found = declarations(&declaring, &ast, &CfgSet::unconditional());

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target, Some(target));
        assert!(found[0].excluded);
    }

    #[test]
    fn an_active_cfg_attr_marks_an_external_module_as_test_only() {
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).unwrap();
        let declaring = root.join("lib.rs");
        let target = root.join("tests.rs");

        std::fs::write(target.as_std_path(), "").unwrap();

        let ast = parse("#[cfg_attr(unix, cfg(test))]\nmod tests;");
        let active = declarations(&declaring, &ast, &CfgSet::parse("unix\n"));
        let inactive = declarations(&declaring, &ast, &CfgSet::parse("windows\n"));

        assert_eq!(active.len(), 1, "{active:?}");
        assert_eq!(active[0].target, Some(target));
        assert!(active[0].excluded);
        assert_eq!(inactive.len(), 1, "{inactive:?}");
        assert!(!inactive[0].excluded);
    }

    #[test]
    fn an_active_cfg_attr_excludes_an_external_module() {
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).unwrap();
        let declaring = root.join("lib.rs");
        let target = root.join("platform.rs");

        std::fs::write(target.as_std_path(), "").unwrap();

        let ast = parse("#[cfg_attr(unix, cfg(windows))]\nmod platform;");
        let active = declarations(&declaring, &ast, &CfgSet::parse("unix\n"));
        let inactive = declarations(&declaring, &ast, &CfgSet::parse("windows\n"));
        let declared = vec![(declaring.clone(), active.clone())];

        assert_eq!(active.len(), 1, "{active:?}");
        assert!(active[0].excluded);
        assert_eq!(inactive.len(), 1, "{inactive:?}");
        assert!(!inactive[0].excluded);
        assert!(excluded_files(&[declaring], &declared).contains(&identity(&target)));
    }

    #[test]
    fn a_plain_declaration_resolves_in_the_directory_the_file_owns() {
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).unwrap();
        let declaring = root.join("de.rs");
        let target = root.join("de").join("raw.rs");

        std::fs::create_dir_all(root.join("de").as_std_path()).unwrap();
        std::fs::write(target.as_std_path(), "").unwrap();

        let found = declarations(&declaring, &parse("mod raw;"), &CfgSet::unconditional());

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target, Some(target));
        assert!(!found[0].excluded);
    }

    #[test]
    fn a_file_reached_only_through_a_test_module_is_excluded() {
        let root = Utf8PathBuf::from("/w/src/lib.rs");
        let helper = Utf8PathBuf::from("/w/src/helper.rs");
        let tests = Utf8PathBuf::from("/w/src/reader_tests.rs");
        let declared = vec![(
            root.clone(),
            vec![
                Declaration {
                    target: Some(helper.clone()),
                    kind: DeclarationKind::Module,
                    excluded: false,
                },
                Declaration {
                    target: Some(tests.clone()),
                    kind: DeclarationKind::Module,
                    excluded: true,
                },
            ],
        )];

        let excluded = excluded_files(&[root], &declared);

        assert!(excluded.contains(&tests));
        assert!(!excluded.contains(&helper));
    }

    #[test]
    fn a_file_a_test_module_shares_with_real_code_is_kept() {
        // Reached both ways, so it is real code that tests happen to also pull in. Dropping it
        // would silently remove mutants from code the crate actually ships.
        let root = Utf8PathBuf::from("/w/src/lib.rs");
        let shared = Utf8PathBuf::from("/w/src/shared.rs");
        let declared = vec![(
            root.clone(),
            vec![
                Declaration {
                    target: Some(shared.clone()),
                    excluded: true,
                    kind: DeclarationKind::Module,
                },
                Declaration {
                    target: Some(shared),
                    kind: DeclarationKind::Module,
                    excluded: false,
                },
            ],
        )];

        assert!(excluded_files(&[root], &declared).is_empty());
    }

    #[test]
    fn a_file_nothing_declares_is_left_alone() {
        let root = Utf8PathBuf::from("/w/src/lib.rs");

        assert!(excluded_files(&[root], &[]).is_empty());
    }

    #[test]
    fn a_module_below_a_test_module_is_excluded_too() {
        let root = Utf8PathBuf::from("/w/src/lib.rs");
        let outer = Utf8PathBuf::from("/w/src/outer.rs");
        let inner = Utf8PathBuf::from("/w/src/outer/inner.rs");
        let declared = vec![
            (
                root.clone(),
                vec![Declaration {
                    target: Some(outer.clone()),
                    kind: DeclarationKind::Module,
                    excluded: true,
                }],
            ),
            (
                outer.clone(),
                vec![Declaration {
                    target: Some(inner.clone()),
                    kind: DeclarationKind::Module,
                    excluded: false,
                }],
            ),
        ];

        let excluded = excluded_files(&[root], &declared);

        // Both: `inner` is only ever reached by walking through `outer`, which exists for tests,
        // so it is test code as surely as its parent is.
        assert!(excluded.contains(&outer));
        assert!(excluded.contains(&inner));
    }

    /// A file two live modules both declare is walked once, and stays production code.
    #[test]
    fn a_file_declared_by_two_live_modules_is_walked_once() {
        // `#[path]` lets two modules name the same file. The live walk has to notice it has been
        // there before, or a diamond in the module graph becomes an exponential re-walk.
        let root = Utf8PathBuf::from("/w/src/lib.rs");
        let left = Utf8PathBuf::from("/w/src/left.rs");
        let right = Utf8PathBuf::from("/w/src/right.rs");
        let shared = Utf8PathBuf::from("/w/src/shared.rs");
        let declared = vec![
            (
                root.clone(),
                vec![
                    Declaration {
                        target: Some(left.clone()),
                        kind: DeclarationKind::Module,
                        excluded: false,
                    },
                    Declaration {
                        target: Some(right.clone()),
                        kind: DeclarationKind::Module,
                        excluded: false,
                    },
                ],
            ),
            (
                left,
                vec![Declaration {
                    target: Some(shared.clone()),
                    kind: DeclarationKind::Module,
                    excluded: false,
                }],
            ),
            (
                right,
                vec![Declaration {
                    target: Some(shared.clone()),
                    kind: DeclarationKind::Module,
                    excluded: false,
                }],
            ),
        ];

        let excluded = excluded_files(&[root], &declared);

        assert!(!excluded.contains(&shared), "{excluded:?}");
    }

    #[test]
    fn a_cycle_between_two_files_terminates() {
        // `#[path]` makes a declaration cycle expressible, and the walk has to notice it has been
        // somewhere before rather than following the edge round for ever.
        let root = Utf8PathBuf::from("/w/src/lib.rs");
        let first = Utf8PathBuf::from("/w/src/first.rs");
        let second = Utf8PathBuf::from("/w/src/second.rs");
        let declared = vec![
            (
                root.clone(),
                vec![Declaration {
                    target: Some(first.clone()),
                    excluded: true,
                    kind: DeclarationKind::Module,
                }],
            ),
            (
                first.clone(),
                vec![Declaration {
                    target: Some(second.clone()),
                    kind: DeclarationKind::Module,
                    excluded: false,
                }],
            ),
            (
                second.clone(),
                vec![Declaration {
                    target: Some(first.clone()),
                    excluded: false,
                    kind: DeclarationKind::Module,
                }],
            ),
        ];

        let excluded = excluded_files(&[root], &declared);

        assert!(excluded.contains(&first));
        assert!(excluded.contains(&second));
    }

    #[test]
    fn a_path_with_no_directory_declares_nothing() {
        // A bare file name has no parent directory to resolve a `mod` against. Returning nothing is
        // the honest answer; guessing the current directory would attribute declarations to
        // whatever happened to be beside the process.
        assert!(declarations(Utf8Path::new(""), &parse("mod raw;"), &CfgSet::unconditional()).is_empty());
    }

    #[test]
    fn a_declaration_pointing_at_no_file_remains_unresolved() {
        let found = declarations_with(
            Utf8Path::new("workspace/src/lib.rs"),
            &parse("mod nowhere;"),
            &CfgSet::unconditional(),
            |_| false,
        );
        assert!(matches!(
            found.as_slice(),
            [Declaration {
                kind: DeclarationKind::Module,
                target: None,
                excluded: false,
            }]
        ));
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn an_attribute_that_is_neither_cfg_nor_path_is_ignored() {
        // Every item carries attributes this does not care about. Reading one as a `#[path]` would
        // resolve a module to a doc string.
        let ast = parse("#[doc = \"a module\"]\n#[derive(Debug)]\nmod plain;");
        let Item::Mod(module) = &ast.items[0] else {
            panic!("expected a module")
        };

        assert_eq!(path_attribute(&module.attrs), None);
        assert!(!test_gated(&module.attrs));
    }

    #[test]
    fn a_path_attribute_on_an_inline_module_redirects_everything_below_it() {
        // `#[path] mod outer { mod inner; }` puts `inner` under the redirected directory, not under
        // one named after `outer`. Resolving it against the module's own name would find nothing.
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).unwrap();
        let target = root.join("custom").join("inner.rs");

        std::fs::create_dir_all(root.join("custom").as_std_path()).unwrap();
        std::fs::write(target.as_std_path(), "").unwrap();

        let source = "#[path = \"custom\"]\nmod outer { mod inner; }";
        let found = declarations(&root.join("lib.rs"), &parse(source), &CfgSet::unconditional());

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target, Some(target));
    }
}
