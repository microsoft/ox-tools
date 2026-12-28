// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Whether a proposed replacement would leave the program as it was.

use proc_macro2::{Group, TokenStream, TokenTree};
use rustc_lexer::{LiteralKind, TokenKind};
use syn::ext::IdentExt as _;
use syn::punctuated::Punctuated;
use syn::{Attribute, Block, Expr, Ident, Item, ItemFn, Macro, PatIdent, ReturnType, Type};

use super::super::defaults::DefaultPaths;
use super::indexes::ScopePath;
use super::types::{Types, constructor_argument_count};
use super::values::Kind;
use crate::ops::collect::Shape;
use crate::{HashMap, HashSet};

/// Positive callee evidence kept separate from the optimistic name-only return index.
#[derive(Default)]
pub(super) struct LocalCalls {
    declarations: HashMap<String, Option<ScopePath>>,
    unit_functions: HashSet<String>,
    pending_attributes: Vec<(ScopePath, Vec<Attribute>)>,
    bound_names: HashSet<String>,
    opaque_scopes: HashSet<ScopePath>,
    default_opaque_scopes: HashSet<ScopePath>,
    unit_opaque_scopes: HashSet<ScopePath>,
    macro_calls: HashMap<ScopePath, Vec<syn::Macro>>,
    local_macros: HashMap<(ScopePath, String), bool>,
    module_scopes: HashSet<ScopePath>,
    imported_names: HashSet<String>,
    glob_scopes: HashSet<ScopePath>,
}

/// Proves only the unused, effect-free primitive part of omitting a parameter shadow.
/// Callers must separately prove standard `Default` resolution and no body-transforming attributes.
pub(super) fn unused_primitive_parameter(ident: &PatIdent, ty: &Type, body: &Block, types: &Types<'_>) -> bool {
    struct Uses<'a> {
        name: &'a Ident,
        possible: bool,
    }
    impl<'ast> syn::visit::Visit<'ast> for Uses<'_> {
        fn visit_ident(&mut self, i: &'ast Ident) {
            self.possible |= i.unraw() == self.name.unraw();
        }

        // Macros and attributes may introduce uses absent from their input tokens; local
        // declarations can also shadow the inserted type or Default name.
        fn visit_macro(&mut self, _: &'ast Macro) {
            self.possible = true;
        }

        fn visit_attribute(&mut self, _: &'ast Attribute) {
            self.possible = true;
        }

        fn visit_item(&mut self, _: &'ast Item) {
            self.possible = true;
        }
    }
    if
    // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "The remaining primitive-kind gate and body-use scan still prove an unused, effect-free shadow. Primitive subpatterns and parsed identifier metadata cannot make that shadow observable; transforming function attributes are rejected by the caller.")]
    (
        // #[gamma::skip(logical.or_remove_right, logical.or_to_and, tag = "equivalent", reason = "Only these preliminary syntactic checks change; the outer primitive-kind gate and conservative body-use scan remain. An unused primitive shadow has no observable effect.")]
        ident.subpat.is_some() || !ident.attrs.is_empty() || !matches!(ty, Type::Path(_))
    ) || !matches!(
        types.supported_primitive_kind(ty),
        Some(Kind::Bool | Kind::Signed | Kind::Unsigned | Kind::Float)
    ) {
        return false;
    }
    let mut uses = Uses {
        name: &ident.ident,
        possible: false,
    };
    syn::visit::Visit::visit_block(&mut uses, body);
    !uses.possible
}

/// Recognizes standard type constructors, not same-named inherent methods on local types.
pub(super) fn is_standard_default_constructor(expression: &Expr, expected: &Type, types: &Types<'_>, defaults: &DefaultPaths) -> bool {
    if types.abstracts.iter().chain(types.defaulted).any(|name| name == "Default")
        || !defaults.is_standard_default_segments(&["Default".into(), "default".into()])
    {
        return false;
    }
    let expression = match expression {
        Expr::Paren(paren) => return is_standard_default_constructor(&paren.expr, expected, types, defaults),
        Expr::Group(group) => return is_standard_default_constructor(&group.expr, expected, types, defaults),
        expression => expression,
    };
    let Expr::Call(call) = expression else {
        return false;
    };
    let Expr::Path(callee) = &*call.func else {
        return false;
    };
    if !call.attrs.is_empty() || !call.args.is_empty() || callee.qself.is_some() {
        return false;
    }
    let mut path = callee.path.clone();
    let Some(method) = path.segments.pop() else {
        return false;
    };
    if !matches!(method.arguments, syn::PathArguments::None) || !matches!(method.ident.to_string().as_str(), "new" | "default") {
        return false;
    }
    let _separator = path.segments.pop_punct();
    if
    // #[gamma::skip(cond.always_false, reason = "After removing the empty constructor-path guard, constructor_argument_count still returns None for an empty path before the later last-segment expect is reached.", tag = "equivalent")]
    path.segments.is_empty() {
        return false;
    }
    let constructor_path = syn::TypePath {
        attrs: Vec::new(),
        qself: None,
        path,
    };
    let Some(arguments) = constructor_argument_count(&constructor_path.path) else {
        return false;
    };
    let first = constructor_path
        .path
        .segments
        .first()
        .expect("the empty constructor path was rejected above")
        .ident
        .to_string();
    if types.abstracts.contains(&first)
        || types.defaulted.contains(&first)
        || types.aliases.is_some_and(|aliases| aliases.contains_key(&first))
    {
        return false;
    }
    let expected = types.resolve_alias(expected);
    let constructor = Type::Path(constructor_path);
    if
    // #[gamma::skip(cond.always_false, logical.or_remove_left, logical.or_remove_right, logical.or_to_and, tag = "equivalent", reason = "Every accepting branch below independently requires genuine empty-constructor, primitive, or Option APIs for both types; those checks also reject shadowed roots.")]
    !types.standard_constructor_root(&constructor) || !types.standard_constructor_root(expected) {
        return false;
    }
    if method.ident == "new" {
        return types.supports_empty_default_constructor(&constructor)
            && types.supports_empty_default_constructor(expected)
            && same_standard_type(&constructor, expected, types);
    }
    if types.supports_empty_default_constructor(&constructor) && types.supports_empty_default_constructor(expected) {
        return same_standard_type(&constructor, expected, types);
    }
    let expected_arguments = match expected {
        Type::Path(path) => constructor_argument_count(&path.path),
        _ => None,
    };
    (arguments == 0
        && expected_arguments == Some(0)
        && types.supports_primitive_kind(&constructor, Kind::Bool)
        && types.supports_primitive_kind(expected, Kind::Bool))
        || (arguments <= 1
            && expected_arguments.is_some_and(|arguments| arguments <= 1)
            && types.supports_option_api(&constructor)
            && types.supports_option_api(expected))
}

fn same_standard_type(left: &Type, right: &Type, types: &Types<'_>) -> bool {
    // Imported renames are allowed only when both paths resolve to the same standard type.
    types
        .standard_type_name(left)
        .is_some_and(|left| types.standard_type_name(right).as_ref() == Some(&left))
}

pub(super) fn is_resolved_trait_default(expression: &Expr, types: &Types<'_>) -> bool {
    // Generous test-only headroom detects a stalled callee walk, not a production nesting limit.
    #[cfg(test)]
    let mut remaining = 16384;
    is_resolved_trait_default_with(expression, types, &mut || {
        #[cfg(test)]
        {
            assert!(remaining > 0, "default callee lookup must advance through its finite parentheses");
            remaining -= 1;
        }
    })
}

/// Reports each peeled callee parenthesis for deterministic progress checks. Wrappers around the
/// entire call recurse normally and do not count as callee traversal events.
fn is_resolved_trait_default_with(expression: &Expr, types: &Types<'_>, on_parenthesis: &mut impl FnMut()) -> bool {
    match expression {
        Expr::Paren(paren) => return is_resolved_trait_default_with(&paren.expr, types, on_parenthesis),
        Expr::Group(group) => return is_resolved_trait_default_with(&group.expr, types, on_parenthesis),
        _ => {}
    }
    let Expr::Call(call) = expression else {
        return false;
    };
    if !call.args.is_empty() || !call.attrs.is_empty() {
        return false;
    }
    let mut callee = &*call.func;
    while let Expr::Paren(paren) = callee {
        on_parenthesis();
        callee = &paren.expr;
    }
    let Expr::Path(callee) = callee else {
        return false;
    };
    if callee.qself.is_some() {
        return false;
    }
    let mut path = callee.path.clone();
    let Some(method) = path.segments.pop() else {
        return false;
    };
    if method.ident != "default" || !matches!(method.arguments, syn::PathArguments::None) {
        return false;
    }
    let _separator = path.segments.pop_punct();
    let generic = path.get_ident().is_some_and(|ident| types.defaulted.contains(&ident.to_string()));
    generic
        || types.supports_default_trait(&Type::Path(syn::TypePath {
            attrs: Vec::new(),
            qself: None,
            path,
        }))
}

impl LocalCalls {
    pub(super) fn function(&mut self, node: &ItemFn, scope: &ScopePath) {
        let unit = node.sig.asyncness.is_none()
            && (matches!(&node.sig.output, ReturnType::Default)
                || matches!(&node.sig.output, ReturnType::Type(_, ty) if matches!(&**ty, Type::Tuple(tuple) if tuple.elems.is_empty())));
        if !Self::nontransforming_attributes(&node.attrs) {
            self.pending_attributes.push((scope.clone(), node.attrs.clone()));
        }
        if unit {
            let _unit = self.unit_functions.insert(node.sig.ident.to_string());
        }
        let declaration = node.sig.asyncness.is_none().then(|| scope.clone());
        let _previous = self
            .declarations
            .entry(node.sig.ident.to_string())
            .and_modify(|known| *known = None)
            .or_insert(declaration);
    }

    pub(super) fn nontransforming_attributes(attributes: &[syn::Attribute]) -> bool {
        Self::nontransforming_attributes_with(attributes, |_| false)
    }

    fn nontransforming_attributes_with(attributes: &[syn::Attribute], verified: impl Fn(&syn::Meta) -> bool) -> bool {
        let mut pending = attributes.iter().map(|attribute| attribute.meta.clone()).collect::<Vec<_>>();
        while let Some(attribute) = pending.pop() {
            match attribute.path().get_ident().map(ToString::to_string).as_deref() {
                Some("cfg_attr") => {
                    let syn::Meta::List(list) = attribute else {
                        return false;
                    };
                    let Ok(nested) = list.parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated) else {
                        return false;
                    };
                    if nested.len() < 2 {
                        return false;
                    }
                    pending.extend(nested.into_iter().skip(1));
                }
                Some(
                    "cfg" | "doc" | "allow" | "expect" | "warn" | "deny" | "forbid" | "inline" | "cold" | "track_caller" | "must_use"
                    | "coverage",
                ) => {}
                _ if verified(&attribute) => {}
                _ => return false,
            }
        }
        true
    }

    pub(super) fn binding(&mut self, pattern: &PatIdent) {
        self.value_name(&pattern.ident);
    }

    pub(super) fn value_name(&mut self, name: &syn::Ident) {
        let _bound = self.bound_names.insert(name.to_string());
    }

    pub(super) fn opaque(&mut self, scope: &ScopePath) {
        let _opaque = self.opaque_scopes.insert(scope.clone());
        let _opaque = self.default_opaque_scopes.insert(scope.clone());
        let _opaque = self.unit_opaque_scopes.insert(scope.clone());
    }

    pub(super) fn macro_call(&mut self, scope: &ScopePath, mac: &syn::Macro) {
        let _opaque = self.opaque_scopes.insert(scope.clone());
        if let Some(name) = mac.path.get_ident() {
            for depth in (0..=scope.len()).rev() {
                if let Some(preserves) = self.local_macros.get(&(scope[..depth].to_vec(), name.to_string())) {
                    if *preserves {
                        return;
                    }
                    break;
                }
            }
        }
        self.macro_calls.entry(scope.clone()).or_default().push(mac.clone());
    }

    pub(super) fn macro_definition(&mut self, scope: &ScopePath, node: &syn::ItemMacro, guaranteed: bool) {
        let _opaque = self.opaque_scopes.insert(scope.clone());
        if let Some(name) = &node.ident {
            let preserves = guaranteed
                && Self::nontransforming_attributes(&node.attrs)
                && node.mac.path.is_ident("macro_rules")
                && scoped_macro_body(&node.mac);
            let _previous = self.local_macros.insert((scope.clone(), name.to_string()), preserves);
        }
    }

    pub(super) fn resolve_default_macros(
        &mut self,
        indexes: &super::indexes::Indexes,
        paths: &DefaultPaths,
        defaults: &super::super::Defaults,
        source: &str,
    ) {
        for (scope, attributes) in core::mem::take(&mut self.pending_attributes) {
            let imports = indexes.scope_imports.get(&scope).unwrap_or(&indexes.root_imports);
            let transparent = Self::nontransforming_attributes_with(&attributes, |attribute| {
                let path = attribute.path();
                if path.segments.len() != 2 || matches!(attribute, syn::Meta::NameValue(_)) {
                    return false;
                }
                let alias = path.segments[0].ident.to_string();
                path.segments[1].ident == "skip"
                    && !imports.contains_key("*")
                    && !imports.contains_key(&alias)
                    && defaults.dependency_for(source, &alias, "mutants", "0.0.4")
            });
            if !transparent {
                self.opaque(&scope);
            }
        }
        for (scope, calls) in core::mem::take(&mut self.macro_calls) {
            let imports = indexes.scope_imports.get(&scope).unwrap_or(&indexes.root_imports);
            let mut unit_transparent = true;
            let transparent = calls.iter().all(|mac| {
                let root = mac
                    .path
                    .segments
                    .first()
                    .expect("parsed macro invocations always contain at least one path segment")
                    .ident
                    .to_string();
                if imports.contains_key("*")
                    || imports.contains_key(&root)
                    || (mac.path.segments.len() == 1 && !defaults.unshadowed_macro_name(&root))
                {
                    return false;
                }
                if paths.known_value_macro(&mac.path) {
                    return true;
                }
                // #[gamma::skip(assign_value.default, tag = "equivalent", reason = "The assigned false is bool::default().")]
                unit_transparent = false;
                let names = mac
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect::<Vec<_>>();
                if matches!(names.as_slice(), [name] if name == "thread_local")
                    || matches!(names.as_slice(), [root, name] if root == "std" && name == "thread_local")
                {
                    return super::super::resource_namespaces::thread_local_body(mac);
                }
                matches!(names.as_slice(), [alias, name]
                    if matches!(name.as_str(), "error" | "warn" | "info" | "debug" | "trace" | "log" | "log_enabled")
                        && defaults.dependency_for(source, alias, "log", "0.4.35"))
            });
            if !transparent || !unit_transparent {
                let _opaque = self.unit_opaque_scopes.insert(scope.clone());
            }
            if !transparent {
                let _opaque = self.default_opaque_scopes.insert(scope);
            }
        }
    }

    pub(super) fn default_scope_is_transparent(&self, scope: &ScopePath) -> bool {
        !self.default_opaque_scopes.iter().any(|opaque| scope.starts_with(opaque))
            && !self.pending_attributes.iter().any(|(opaque, _)| scope.starts_with(opaque))
    }

    pub(super) fn module(&mut self, scope: &ScopePath) {
        let _module = self.module_scopes.insert(scope.clone());
    }

    pub(super) fn imported(&mut self, name: &str, scope: &ScopePath) {
        if name == "*" {
            let _glob = self.glob_scopes.insert(scope.clone());
        }
        let _imported = self.imported_names.insert(name.to_owned());
    }

    pub(super) fn scope_is_transparent(&self, scope: &ScopePath) -> bool {
        !self
            .opaque_scopes
            .iter()
            .chain(self.pending_attributes.iter().map(|(scope, _)| scope))
            .any(|opaque| scope.starts_with(opaque))
    }

    pub(super) fn resource_scope_is_transparent(&self, scope: &ScopePath, modules_verified: bool) -> bool {
        // Verified namespace closure supplies declarations hidden behind root/module opacity.
        // It does not resolve block-local transformations or shadowing, so inner opacity still wins.
        !self
            .opaque_scopes
            .iter()
            .chain(self.pending_attributes.iter().map(|(scope, _)| scope))
            .any(|opaque| scope.starts_with(opaque) && !(modules_verified && (opaque.is_empty() || self.module_scopes.contains(opaque))))
    }

    pub(super) fn returns_unit(&self, callee: &Expr, scope: &ScopePath, visible_imports: &HashMap<String, Option<Vec<String>>>) -> bool {
        let Expr::Path(path) = callee else {
            return false;
        };
        path.path
            .get_ident()
            .is_some_and(|name| self.unit_functions.contains(&name.to_string()))
            && self.known_scope(callee, scope, visible_imports).is_some()
    }

    pub(super) fn known_scope(
        &self,
        callee: &Expr,
        scope: &ScopePath,
        visible_imports: &HashMap<String, Option<Vec<String>>>,
    ) -> Option<&ScopePath> {
        let Expr::Path(path) = callee else {
            return None;
        };
        if
        // #[gamma::skip(cond.always_false, logical.or_remove_left, logical.or_to_and, reason = "These sites independently require Path::get_ident/is_ident after the qself guard. On parsed syn paths, <Owner>::Name has a leading_colon, so get_ident/is_ident rejects it independently; <Owner as Trait>::Name contains at least two segments and is also rejected independently. The prior simple qualified-name negative assertions therefore never distinguished this guard. The proof is for parsed production inputs, not artificially inconsistent manually constructed paths.", tag = "equivalent")]
        // #[gamma::skip(logical.or_remove_right, reason = "syn::Path::get_ident independently returns None for ::local; the local-unit-call regression checks that exact dependency behavior. Removing the earlier leading-colon guard cannot make an absolute path pass get_ident.", tag = "equivalent")]
        path.qself.is_some() || path.path.leading_colon.is_some() {
            return None;
        }
        let ident = path.path.get_ident()?;
        let name = ident.to_string();
        if self.bound_names.contains(&name)
            || self.imported_names.contains(&name)
            || visible_imports.contains_key(&name)
            || self.unit_opaque_scopes.iter().any(|opaque| scope.starts_with(opaque))
            || self.pending_attributes.iter().any(|(opaque, _)| scope.starts_with(opaque))
            || self.macro_calls.keys().any(|pending| scope.starts_with(pending))
        {
            return None;
        }
        self.declarations.get(&name).and_then(Option::as_ref).filter(|declaration| {
            scope.starts_with(declaration)
                && !self
                    .glob_scopes
                    .iter()
                    .any(|glob| glob.len() > declaration.len() && scope.starts_with(glob))
                && !self
                    .module_scopes
                    .iter()
                    .any(|module| module.len() > declaration.len() && scope.starts_with(module))
        })
    }
}

fn scoped_macro_body(mac: &Macro) -> bool {
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Both 257 and 258 exceed the 256-token rejection threshold, so every longer prefix is rejected before parsing.")]
    let tokens = mac.tokens.clone().into_iter().take(257).collect::<Vec<_>>();
    if tokens.is_empty() || tokens.len() > 256 {
        return false;
    }
    let mut cursor = 0;
    while cursor < tokens.len() {
        let Some(
            [
                TokenTree::Group(matcher),
                TokenTree::Punct(equal),
                TokenTree::Punct(arrow),
                TokenTree::Group(body),
            ],
        ) = tokens.get(cursor..cursor + 4)
        else {
            return false;
        };
        if equal.as_char() != '=' || arrow.as_char() != '>' {
            return false;
        }
        let matcher = matcher.stream().into_iter().collect::<Vec<_>>();
        let capture = match matcher.as_slice() {
            [] => None,
            [
                TokenTree::Punct(dollar),
                TokenTree::Ident(name),
                TokenTree::Punct(colon),
                TokenTree::Ident(kind),
            ] if dollar.as_char() == '$' && colon.as_char() == ':' && kind == "expr" => Some(name.to_string()),
            _ => return false,
        };
        let Some(body) = substitute_macro_expression(body.stream(), capture.as_deref(), &mut 512) else {
            return false;
        };
        let Ok(expression) = syn::parse2::<Expr>(body) else {
            return false;
        };
        // These roots keep every generated declaration inside a lexical scope, regardless of
        // the captured expression's value or any calls made by the expansion.
        if !super::predicates::expr_attrs(&expression).is_empty() || !matches!(expression, Expr::Block(_) | Expr::If(_)) {
            return false;
        }
        // #[gamma::skip(stmt.delete_assign, assign.add_to_mul, literal.int_to_zero, tag = "timeout", reason = "The cursor starts at zero. Deleting its advance, multiplying it, or adding zero processes the same opening matcher forever.")]
        cursor += 4;
        if matches!(tokens.get(cursor), Some(TokenTree::Punct(separator)) if matches!(separator.as_char(), ';' | ',')) {
            cursor += 1;
        }
    }
    true
}

fn substitute_macro_expression(stream: TokenStream, capture: Option<&str>, remaining: &mut usize) -> Option<TokenStream> {
    let mut result = TokenStream::new();
    let mut tokens = stream.into_iter();
    while let Some(token) = tokens.next() {
        *remaining = remaining.checked_sub(1)?;
        let token = match token {
            TokenTree::Group(group) => TokenTree::Group(Group::new(
                group.delimiter(),
                substitute_macro_expression(group.stream(), capture, remaining)?,
            )),
            TokenTree::Punct(dollar) if dollar.as_char() == '$' => {
                *remaining = remaining.checked_sub(1)?;
                let TokenTree::Ident(name) = tokens.next()? else {
                    return None;
                };
                if capture != Some(name.to_string().as_str()) {
                    return None;
                }
                TokenTree::Ident(Ident::new("true", name.span()))
            }
            token => token,
        };
        result.extend([token]);
    }
    Some(result)
}

/// Returns whether a replacement reproduces the code it would replace.
///
/// Such a mutant is not a weak one, it is not a mutant at all: the compiled program is unchanged,
/// so no test can distinguish it and it survives every suite that will ever be written. Left in, it
/// is charged for like any other mutant and then reported as a survivor, which is an accusation
/// against tests that had nothing to answer for.
///
/// It arises whenever a function already returns one of the values the `fn_value` family offers —
/// `fn ready() -> bool { true }` is the everyday case, and `{ 0 }`, `{ None }` and `{ "" }` are the
/// others. The comparison is made on tokens rather than text so that layout, comments and the
/// braces around a body do not decide the answer; a body is stripped of its braces first, since
/// what replaces it is an expression rather than a block.
///
/// Both sides must parse for the answer to be yes. A replacement this tool cannot itself tokenise
/// is not one it can claim to have recognised as a no-op.
///
/// One shape is compared more closely than tokens allow. The reference family wraps its values in
/// `Box::leak(Box::new(...))`, and a body already written that way differs from the replacement
/// only in how the value inside spells its default: a type parameter explicitly bounded by the
/// standard `Default` trait can write `T::default()` instead of `Default::default()`. Those are
/// the same call, so the mutant is the original program under another name.
pub(super) fn is_noop(replacement: &str, original: &str, shape: Shape, defaults: &DefaultPaths, defaulted_types: &[String]) -> bool {
    let original = if matches!(shape, Shape::Block | Shape::IterBlock | Shape::IterWrappedBlock { .. }) {
        let trimmed = original.trim();

        trimmed
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .unwrap_or(original)
    } else {
        original
    };

    if same_tokens(replacement, original) {
        return true;
    }

    is_same_leak(replacement, original, defaults, defaulted_types)
}

/// Returns whether two expressions are the same `Box::leak(Box::new(...))`, up to how the value
/// inside names its `Default`.
///
/// Deliberately narrow: it answers for this one shape and nothing else, rather than pretending to
/// decide equivalence in general.
pub(super) fn is_same_leak(replacement: &str, original: &str, defaults: &DefaultPaths, defaulted_types: &[String]) -> bool {
    // Every match requires the terminal method identifier checked later by `path_ends_with` in
    // both expressions, so its absence from either raw text rules out a match without tokenizing
    // either one. Almost no replacement or original has this shape, so this skips the two token
    // passes below for the overwhelming majority of candidates.
    // #[gamma::skip(cond.always_false, logical.or_remove_left, logical.or_remove_right, logical.or_to_and, literal.str_to_empty, reason = "both parsed calls must end in Box::leak; weakening this substring prefilter only performs extra parsing before the same answer")]
    if !replacement.contains("leak") || !original.contains("leak") {
        return false;
    }

    let (Some(replacement), Some(original)) = (leaked_value(replacement), leaked_value(original)) else {
        return false;
    };

    if is_default_call(replacement, defaults, defaulted_types) && is_default_call(original, defaults, defaulted_types) {
        return true;
    }

    same_tokens(replacement, original)
}

/// The value a `Box::leak(Box::new(value))` leaks, or `None` for any other expression.
///
/// A leading `&*` is stripped first. A shared reference is offered as `&*Box::leak(..)`, and
/// without this the reborrow would hide the shape from the no-op check — so a body that already
/// leaks a default would be handed a mutant that is the same program, and it would survive every
/// suite that will ever be written.
pub(super) fn leaked_value(text: &str) -> Option<&str> {
    let tokens = lexemes(text)?;
    let mut expression = strip_parentheses(&tokens);

    if expression.first()?.kind == TokenKind::And && expression.get(1)?.kind == TokenKind::Star {
        // #[gamma::skip(try.propagate_to_unwrap, reason = "the preceding checks found two tokens, so removing those tokens always yields a valid suffix slice")]
        expression = strip_parentheses(expression.get(2..)?);
    }

    let leaked = call_argument(text, expression, "Box", "leak")?;
    // #[gamma::skip(try.propagate_to_unwrap, reason = "call_argument returns a complete token-bounded subslice of the text already accepted by lexemes, including any intervening comments intact")]
    let tokens = lexemes(leaked)?;

    call_argument(leaked, strip_parentheses(&tokens), "Box", "new")
}

#[derive(Clone, Copy, Debug)]
struct Lexeme<'a> {
    kind: TokenKind,
    text: &'a str,
    start: usize,
    end: usize,
}

fn call_argument<'a>(text: &'a str, expression: &[Lexeme<'a>], qualifier: &str, name: &str) -> Option<&'a str> {
    let expression = strip_parentheses(expression);
    let open = expression.iter().position(|token| token.kind == TokenKind::OpenParen)?;
    let (callee, call) = expression.split_at(open);

    // #[gamma::skip(try.propagate_to_unwrap, reason = "position found an opening parenthesis, so split_at leaves a nonempty call suffix and last cannot be None")]
    if
    // #[gamma::skip(logical.or_remove_right, reason = "The balanced-parenthesis scan accepts only when the first depth-zero closing parenthesis is the final token; otherwise it returns failure or the unchanged token slice. The redundant final CloseParen guard changes no accepted parse.", tag = "equivalent")]
    !path_ends_with(callee, qualifier, name) || call.last()?.kind != TokenKind::CloseParen {
        return None;
    }

    let mut depth = 0_usize;
    for (index, token) in call.iter().enumerate() {
        match token.kind {
            // #[gamma::skip(try.propagate_to_unwrap, reason = "each increment consumes a distinct token in a slice, so depth cannot overflow usize")]
            TokenKind::OpenParen => depth = depth.checked_add(1)?,
            TokenKind::CloseParen => {
                // #[gamma::skip(try.propagate_to_unwrap, reason = "the call starts with an opener and returns at the first zero depth, before any unmatched closer can underflow")]
                depth = depth.checked_sub(1)?;
                if depth == 0 && index + 1 != call.len() {
                    return None;
                }
            }
            TokenKind::Comma if depth == 1 => {
                return None;
            }
            _ => {}
        }
    }

    // #[gamma::skip(logical.or_remove_right, literal.int_decrement, literal.int_to_one, literal.int_to_zero, reason = "a two-token empty call yields an empty argument slice and first returns None; relaxing this size check cannot create an argument")]
    if depth != 0 || call.len() < 3 {
        return None;
    }

    // #[gamma::skip(try.propagate_to_unwrap, reason = "the preceding length guard guarantees both slice bounds exist and are ordered")]
    let argument = call.get(1..call.len() - 1)?;
    // #[gamma::skip(try.propagate_to_unwrap, reason = "call.len is at least three, so stripping two delimiters leaves a nonempty argument slice with both endpoints")]
    text.get(argument.first()?.start..argument.last()?.end)
}

fn path_ends_with(path: &[Lexeme<'_>], qualifier: &str, name: &str) -> bool {
    let Some(segments) = path_segments(path) else {
        return false;
    };

    matches!(segments.as_slice(), [.., found_qualifier, found_name] if *found_qualifier == qualifier && *found_name == name)
}

fn path_segments<'a>(path: &[Lexeme<'a>]) -> Option<Vec<&'a str>> {
    let path = strip_parentheses(path);
    let mut segments = Vec::new();
    let mut index = usize::from(
        path.first().is_some_and(|token| token.kind == TokenKind::Colon) && path.get(1).is_some_and(|token| token.kind == TokenKind::Colon),
    ) * 2;

    loop {
        let token = path.get(index)?;
        if !matches!(token.kind, TokenKind::Ident | TokenKind::RawIdent) {
            return None;
        }
        segments.push(token.text);
        index += 1;

        if index == path.len() {
            return Some(segments);
        }
        if (
            // #[gamma::skip(try.propagate_to_unwrap, reason = "This is the second path.get(index), after a successful token read increments index and the index==len branch returns. Therefore index is strictly below len and the lookup cannot fail.", tag = "equivalent")]
            path.get(index)?
        )
        .kind
            != TokenKind::Colon
            || path.get(index + 1)?.kind != TokenKind::Colon
        {
            return None;
        }
        index += 2;
    }
}

fn strip_parentheses<'slice, 'text>(mut expression: &'slice [Lexeme<'text>]) -> &'slice [Lexeme<'text>] {
    loop {
        if
        // #[gamma::skip(logical.or_remove_right, reason = "The balanced-parenthesis scan accepts only when the first depth-zero closing parenthesis is the final token; otherwise it returns failure or the unchanged token slice. The redundant final CloseParen guard changes no accepted parse.", tag = "equivalent")]
        expression.first().is_none_or(|token| token.kind != TokenKind::OpenParen)
            || expression.last().is_none_or(|token| token.kind != TokenKind::CloseParen)
        {
            return expression;
        }

        let mut depth = 0_usize;
        let mut closes_at_end = false;
        for (index, token) in expression.iter().enumerate() {
            match token.kind {
                TokenKind::OpenParen => depth += 1,
                TokenKind::CloseParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        closes_at_end = index + 1 == expression.len();
                        break;
                    }
                }
                _ => {}
            }
        }
        if !closes_at_end {
            return expression;
        }
        // #[gamma::skip(stmt.delete_assign, reason = "not removing the enclosing pair leaves the loop on the same expression forever")]
        expression = &expression[1..expression.len() - 1];
    }
}

fn is_default_call(text: &str, defaults: &DefaultPaths, defaulted_types: &[String]) -> bool {
    let Some(tokens) = lexemes(text) else {
        return false;
    };
    let expression = strip_parentheses(&tokens);
    let Some(open) = expression.iter().position(|token| token.kind == TokenKind::OpenParen) else {
        return false;
    };
    let (callee, call) = expression.split_at(open);
    if !matches!(call, [open, close] if open.kind == TokenKind::OpenParen && close.kind == TokenKind::CloseParen) {
        return false;
    }
    let Some(segments) = path_segments(callee) else {
        return false;
    };
    let segments: Vec<String> = segments.into_iter().map(str::to_owned).collect();

    defaults.is_standard_default_segments(&segments)
        || matches!(segments.as_slice(), [qualifier, method] if method == "default" && defaulted_types.contains(qualifier))
}

fn same_tokens(left: &str, right: &str) -> bool {
    let (Some(left), Some(right)) = (lexemes(left), lexemes(right)) else {
        return false;
    };

    if left.len() != right.len()
        || !left.iter().zip(&right).all(|(left, right)| {
            // #[gamma::skip(logical.and_remove_left, reason = "the deterministic lexer assigns the same token kind to identical complete token text, so text equality already proves kind equality")]
            left.kind == right.kind && left.text == right.text
        })
    {
        return false;
    }

    left.windows(2).zip(right.windows(2)).all(|(left, right)| {
        let left_first = &left[0];
        let left_second = &left[1];
        let right_first = &right[0];
        let right_second = &right[1];
        let spacing_matters = spacing_matters(left_first.kind, left_second.kind);

        !spacing_matters || (left_first.end == left_second.start) == (right_first.end == right_second.start)
    })
}

fn lexemes(text: &str) -> Option<Vec<Lexeme<'_>>> {
    let mut at = 0;
    let mut lexemes = Vec::new();

    for token in rustc_lexer::tokenize(text) {
        let start = at;
        at += token.len;

        match token.kind {
            TokenKind::Whitespace | TokenKind::LineComment | TokenKind::BlockComment { terminated: true } => {}
            kind if valid(kind) => lexemes.push(Lexeme {
                kind,
                // #[gamma::skip(try.propagate_to_unwrap, reason = "rustc_lexer token lengths partition this same UTF-8 source into in-bounds character-boundary slices")]
                text: text.get(start..at)?,
                start,
                end: at,
            }),
            _invalid => {
                return None;
            }
        }
    }

    Some(lexemes)
}

const fn valid(kind: TokenKind) -> bool {
    match kind {
        TokenKind::Unknown | TokenKind::BlockComment { terminated: false } | TokenKind::Lifetime { starts_with_number: true } => false,
        TokenKind::Literal { kind, .. } => valid_literal(kind),
        _ => true,
    }
}

const fn valid_literal(kind: LiteralKind) -> bool {
    matches!(
        kind,
        LiteralKind::Int { empty_int: false, .. }
            | LiteralKind::Float { empty_exponent: false, .. }
            | LiteralKind::Char { terminated: true }
            | LiteralKind::Byte { terminated: true }
            | LiteralKind::Str { terminated: true }
            | LiteralKind::ByteStr { terminated: true }
            | LiteralKind::RawStr {
                started: true,
                terminated: true,
                ..
            }
            | LiteralKind::RawByteStr {
                started: true,
                terminated: true,
                ..
            }
    )
}

const fn is_punctuation(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Semi
            | TokenKind::Comma
            | TokenKind::Dot
            | TokenKind::At
            | TokenKind::Pound
            | TokenKind::Tilde
            | TokenKind::Question
            | TokenKind::Colon
            | TokenKind::Dollar
            | TokenKind::Eq
            | TokenKind::Not
            | TokenKind::Lt
            | TokenKind::Gt
            | TokenKind::Minus
            | TokenKind::And
            | TokenKind::Or
            | TokenKind::Plus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Caret
            | TokenKind::Percent
    )
}

const fn spacing_matters(left: TokenKind, right: TokenKind) -> bool {
    if is_punctuation(left) && is_punctuation(right) {
        return true;
    }

    is_word(left) && is_word(right)
}

const fn is_word(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident | TokenKind::RawIdent | TokenKind::Literal { .. } | TokenKind::Lifetime { .. }
    )
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use syn::parse_quote;

    use super::*;
    use crate::cfg::CfgSet;
    use crate::ops::collect::collector::indexes::{ABSOLUTE_ROOT, EXTERN_ROOT_PREFIX, indexes_in};
    use crate::ops::registry::Selection;

    #[test]
    fn scoped_macro_proofs_reject_escaping_or_unknown_expansions() {
        for (arms, expected) in [
            ("() => { if true {} };", true),
            ("() => {{}}", true),
            ("() => {{ struct Default; }};", true),
            ("() => {{}}; ($value:expr) => { if ($value) { let _ = ($value); } },", true),
            ("", false),
            ("() -> {{}};", false),
            ("() =+ {{}};", false),
            ("() => value;", false),
            ("() => { let value = 0; };", false),
            ("($value:ident) => {{}};", false),
            ("(+value:expr) => {{}};", false),
            ("($value+expr) => {{}};", false),
            ("($value:expr) => { #[custom] if $value {} };", false),
            ("($value:expr) => {{ $value {} }};", false),
            ("() => {{}} unexpected", false),
            ("($value:expr) => { if $other {} };", false),
            ("($value:expr) => { if $($value)* {} };", false),
            ("() => { #[custom] {} };", false),
            ("() => { if true {} struct Default; };", false),
            ("() => { unknown!() };", false),
        ] {
            let node: syn::ItemMacro = syn::parse_str(&format!("macro_rules! scoped {{ {arms} }}")).unwrap();
            assert_eq!(scoped_macro_body(&node.mac), expected, "{arms}");
        }
        for arms in [
            "() => {{}};".repeat(60),
            format!("() => {{ if true {{ {} }} }};", "let _ = 0;".repeat(130)),
        ] {
            let node: syn::ItemMacro = syn::parse_str(&format!("macro_rules! scoped {{ {arms} }}")).unwrap();
            assert!(!scoped_macro_body(&node.mac));
        }
    }

    #[test]
    fn scoped_macro_substitution_requires_a_complete_capture_within_its_token_budget() {
        for (text, budget, accepted) in [
            ("$value", 1, false),
            ("$value", 2, true),
            ("$value", 3, true),
            ("{$value}", 2, false),
            ("{$value}", 3, true),
            ("$", 2, false),
            ("$0", 2, false),
            ("$other", 2, false),
        ] {
            let mut remaining = budget;
            let replacement = substitute_macro_expression(text.parse().unwrap(), Some("value"), &mut remaining);
            assert_eq!(replacement.is_some(), accepted, "{text}, budget={budget}");
            if let Some(replacement) = replacement {
                assert!(syn::parse2::<Expr>(replacement).is_ok(), "{text}");
                assert_eq!(remaining, budget - if text.starts_with('{') { 3 } else { 2 }, "{text}");
            }
        }
    }

    #[test]
    fn scoped_macro_body_respects_its_top_level_token_budget() {
        let full = "() => {{}}".repeat(64);
        for (body, accepted) in [
            ("() => {{}};".repeat(51), true),
            (full.clone(), true),
            (format!("{full};"), false),
            (format!("{full};;"), false),
        ] {
            let node: syn::ItemMacro = syn::parse_str(&format!("macro_rules! scoped {{ {body} }}")).unwrap();
            assert_eq!(scoped_macro_body(&node.mac), accepted, "{body}");
        }
    }

    #[test]
    fn malformed_conditional_attributes_do_not_establish_unit_call_proofs() {
        let scope = vec![(1, 0)];
        for attribute in ["#[cfg_attr]", "#[cfg_attr(flag, =)]"] {
            let function: ItemFn = syn::parse_str(&format!("{attribute} fn local() {{}}")).unwrap();
            let mut calls = LocalCalls::default();
            calls.function(&function, &scope);
            assert!(!calls.scope_is_transparent(&scope), "{attribute}");
            assert!(
                !calls.returns_unit(&parse_quote!(local), &scope, &HashMap::default()),
                "{attribute}"
            );
        }
    }

    #[test]
    fn unnamed_macro_invocations_cannot_register_a_preserving_definition() {
        let scope = vec![(1, 0)];
        let mut calls = LocalCalls::default();
        calls.macro_definition(&scope, &parse_quote!(emit!();), true);
        assert!(calls.local_macros.is_empty());
        assert!(!calls.scope_is_transparent(&scope));
    }

    #[test]
    fn scoped_macro_definitions_only_clear_calls_when_guaranteed_and_untransformed() {
        let root = Vec::new();
        let scope = vec![(1, 0)];
        for (source, guaranteed, preserving) in [
            ("macro_rules! scoped { () => {{}}; }", true, true),
            ("macro_rules! scoped { () => {{}}; }", false, false),
            ("custom! scoped { () => {{}}; }", true, false),
            ("#[custom] macro_rules! scoped { () => {{}}; }", true, false),
            (
                "#[cfg_attr(feature=\"transform\", custom)] macro_rules! scoped { () => {{}}; }",
                true,
                false,
            ),
        ] {
            for definition_scope in [&root, &scope] {
                let mut calls = LocalCalls::default();
                calls.macro_definition(definition_scope, &syn::parse_str(source).unwrap(), guaranteed);
                calls.macro_call(&scope, &parse_quote!(scoped!()));
                assert_eq!(calls.macro_calls.contains_key(&scope), !preserving, "{source}");
            }
        }
    }

    #[test]
    fn pending_transformations_only_block_descendant_default_and_unit_proofs() {
        let root = Vec::new();
        let parent = vec![(1, 0)];
        let child = vec![(1, 0), (2, 0)];
        let suffix = vec![(9, 0), (1, 0)];
        let imports = HashMap::default();
        for opaque in ["unit", "attribute", "macro"] {
            let mut calls = LocalCalls::default();
            calls.function(
                &parse_quote!(
                    fn local() {}
                ),
                &root,
            );
            match opaque {
                "unit" => calls.opaque(&parent),
                "attribute" => calls.function(
                    &parse_quote!(
                        #[custom]
                        fn other() {}
                    ),
                    &parent,
                ),
                "macro" => calls.macro_call(&parent, &parse_quote!(unknown!())),
                _ => unreachable!(),
            }
            assert!(calls.known_scope(&parse_quote!(local), &child, &imports).is_none(), "{opaque}");
            assert_eq!(calls.known_scope(&parse_quote!(local), &suffix, &imports), Some(&root), "{opaque}");
            if opaque != "macro" {
                assert!(!calls.default_scope_is_transparent(&child), "{opaque}");
                assert!(calls.default_scope_is_transparent(&suffix), "{opaque}");
            }
        }
    }

    #[test]
    fn resolved_macros_distinguish_default_transparency_from_unit_transparency() {
        let scope = vec![(1, 0)];
        for (source, shadowed, default_transparent, unit_transparent) in [
            ("vec![]", false, true, true),
            ("thread_local!(static FLAG: usize = 0;)", false, true, false),
            ("unknown!()", false, false, false),
            ("vec![]", true, false, false),
        ] {
            let mut calls = LocalCalls::default();
            calls.function(
                &parse_quote!(
                    fn local() {}
                ),
                &scope,
            );
            calls.macro_call(&scope, &syn::parse_str(source).unwrap());
            let mut indexes = indexes_in(
                &syn::parse_file("").unwrap(),
                &Selection::parse("literal.int_increment").unwrap(),
                &CfgSet::unconditional(),
            );
            if shadowed {
                indexes.root_imports.insert("vec".into(), None);
            }
            calls.resolve_default_macros(
                &indexes,
                &DefaultPaths::default(),
                &crate::ops::collect::Defaults::default(),
                "fixture.rs",
            );
            assert_eq!(calls.default_scope_is_transparent(&scope), default_transparent, "{source}");
            assert_eq!(
                calls.returns_unit(&parse_quote!(local), &scope, &HashMap::default()),
                unit_transparent,
                "{source}, shadowed={shadowed}"
            );
        }
    }

    #[test]
    fn named_imports_do_not_make_unrelated_local_unit_calls_opaque() {
        let root = Vec::new();
        let child = vec![(1, 0)];
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                fn local() {}
            ),
            &root,
        );
        calls.imported("other", &child);
        assert!(calls.returns_unit(&parse_quote!(local), &child, &HashMap::default()));
        calls.imported("*", &child);
        assert!(!calls.returns_unit(&parse_quote!(local), &child, &HashMap::default()));
    }

    #[test]
    fn verified_resource_modules_can_clear_root_or_module_opacity_but_never_block_opacity() {
        let module = vec![(1, 0)];
        let block = vec![(1, 0), (2, 0)];
        let nested = vec![(1, 0), (2, 0), (3, 0)];
        let mut calls = LocalCalls::default();
        calls.opaque(&Vec::new());
        assert!(!calls.resource_scope_is_transparent(&nested, false));
        assert!(calls.resource_scope_is_transparent(&nested, true));
        let mut calls = LocalCalls::default();
        calls.module(&module);
        calls.opaque(&module);
        assert!(!calls.resource_scope_is_transparent(&nested, false));
        assert!(calls.resource_scope_is_transparent(&nested, true));
        calls.opaque(&block);
        assert!(!calls.resource_scope_is_transparent(&nested, true));
        let mut calls = LocalCalls::default();
        calls.opaque(&module);
        assert!(calls.resource_scope_is_transparent(&vec![(9, 0), (1, 0)], false));
    }

    #[test]
    fn local_unit_calls_reject_async_qualified_and_unrelated_scope_declarations() {
        let root = vec![(1, 0)];
        let unrelated = vec![(2, 0)];
        let imports = HashMap::default();
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                fn local() {}
            ),
            &root,
        );
        assert!(calls.returns_unit(&parse_quote!(local), &root, &imports));
        assert!(!calls.returns_unit(&parse_quote!(local), &unrelated, &imports));
        assert!(!calls.returns_unit(&parse_quote!(<Owner>::local), &root, &imports));
        let absolute: Expr = parse_quote!(::local);
        assert!(matches!(&absolute, Expr::Path(path) if path.path.get_ident().is_none()));
        assert!(!calls.returns_unit(&absolute, &root, &imports));
        assert!(calls.known_scope(&parse_quote!(local()), &root, &imports).is_none());
        assert!(calls.known_scope(&parse_quote!(module::local), &root, &imports).is_none());
        assert!(calls.known_scope(&parse_quote!(<Owner>::local), &root, &imports).is_none());
        assert!(
            calls
                .known_scope(&parse_quote!(local), &root, &HashMap::from_iter([("local".into(), None)]))
                .is_none()
        );
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                async fn local() {}
            ),
            &root,
        );
        assert!(!calls.returns_unit(&parse_quote!(local), &root, &imports));
        let declarations = crate::ops::collect::Defaults::default();
        let parameters = ["T".into()];
        let types = Types {
            abstracts: &parameters,
            defaulted: &parameters,
            imports: &imports,
            defaults: &declarations,
            aliases: None,
            self_type: None,
            self_associated: None,
        };
        let mut visits = 0;
        assert!(is_resolved_trait_default_with(&parse_quote!((T::default)()), &types, &mut || {
            visits += 1;
            assert_eq!(visits, 1, "the callee has one parenthesis layer");
        }));
        assert_eq!(visits, 1);
    }

    #[test]
    fn incomplete_outer_parentheses_cannot_be_stripped_as_a_complete_default_expression() {
        for text in ["((value)", "(((value))", "(value", "(value) + other"] {
            let tokens = super::lexemes(text).unwrap();
            let stripped = super::strip_parentheses(&tokens);
            assert_eq!(stripped.first().map(|token| token.start), Some(0), "{text}");
            assert_eq!(stripped.last().map(|token| token.end), Some(text.len()), "{text}");
        }
        let tokens = super::lexemes("((value))").unwrap();
        assert_eq!(
            super::strip_parentheses(&tokens).iter().map(|token| token.text).collect::<Vec<_>>(),
            ["value"]
        );
    }

    fn defaults() -> DefaultPaths {
        DefaultPaths::of(&syn::parse_file("").expect("an empty file parses"))
    }

    #[test]
    fn constructor_noop_proofs_require_matching_types_and_both_generic_arities() {
        let imports = HashMap::default();
        let declarations = crate::ops::collect::Defaults::default();
        let types = Types {
            abstracts: &[],
            defaulted: &[],
            imports: &imports,
            defaults: &declarations,
            aliases: None,
            self_type: None,
            self_associated: None,
        };
        let paths = defaults();
        for (expression, expected_type, expected) in [
            ("((String::new()))", "String", true),
            ("(factory())()", "String", false),
            ("Vec::<u8>::new()", "String", false),
            ("String::default()", "Vec<u8>", false),
            ("String::default()", "String<u8>", false),
            ("Vec::<u8>::default()", "String", false),
            ("String::new()", "String<u8>", false),
            ("String::<u8>::default()", "String", false),
            ("bool::new()", "bool", false),
            ("bool::default()", "u8", false),
            ("u8::default()", "bool", false),
            ("bool::<u8>::default()", "bool", false),
            ("bool::default()", "bool<u8>", false),
            ("bool::default()", "()", false),
            ("bool::default()", "(bool)", false),
            ("Option::default()", "Option", true),
            ("Option::<u8>::default()", "Option", true),
            ("Option::default()", "Option<u8>", true),
            ("Option::<u8,u16>::default()", "Option<u8>", false),
            ("Option::<u8>::default()", "Option<u8,u16>", false),
            ("Option::<u8>::default()", "bool", false),
            ("bool::default()", "Option<u8>", false),
            ("Option::new()", "Option<u8>", false),
            ("String::new::<u8>()", "String", false),
            ("String::<u8>::new()", "String", false),
            ("std::<u8>::string::String::new()", "String", false),
            ("#[cfg(any())] String::new()", "String", false),
            ("String::new(1)", "String", false),
            ("String::other()", "String", false),
            ("<String as Default>::default()", "String", false),
            ("<Owner>::bool::default()", "bool", false),
            ("default()", "String", false),
        ] {
            assert_eq!(
                is_standard_default_constructor(
                    &syn::parse_str(expression).unwrap(),
                    &syn::parse_str(expected_type).unwrap(),
                    &types,
                    &paths
                ),
                expected,
                "{expression} -> {expected_type}"
            );
        }
        for bounded in [false, true] {
            let names = ["std".into(), "Default".into()];
            let shadowed = if bounded {
                Types {
                    defaulted: &names,
                    ..types
                }
            } else {
                Types {
                    abstracts: &names,
                    ..types
                }
            };
            assert!(!is_standard_default_constructor(
                &parse_quote!(std::string::String::new()),
                &parse_quote!(String),
                &shadowed,
                &paths
            ));
        }
        let shadowed_paths = DefaultPaths::of(&syn::parse_file("struct Default;").unwrap());
        assert!(!is_standard_default_constructor(
            &parse_quote!(String::new()),
            &parse_quote!(String),
            &types,
            &shadowed_paths
        ));
    }

    #[test]
    fn constructor_name_shadows_are_independent_from_the_default_trait_shadow() {
        let imports = HashMap::default();
        let declarations = crate::ops::collect::Defaults::default();
        let plain = Types {
            abstracts: &[],
            defaulted: &[],
            imports: &imports,
            defaults: &declarations,
            aliases: None,
            self_type: None,
            self_associated: None,
        };
        for (shadow, text) in [("bool", "bool::default()"), ("std", "std::primitive::bool::default()")] {
            let names = [shadow.into()];
            for bounded in [false, true] {
                let types = if bounded {
                    Types {
                        defaulted: &names,
                        ..plain
                    }
                } else {
                    Types {
                        abstracts: &names,
                        ..plain
                    }
                };
                assert!(
                    !is_standard_default_constructor(&syn::parse_str(text).unwrap(), &parse_quote!(bool), &types, &defaults()),
                    "{text}"
                );
            }
        }
        let aliases = HashMap::from_iter([("bool".into(), None)]);
        let types = Types {
            aliases: Some(&aliases),
            ..plain
        };
        assert!(!is_standard_default_constructor(
            &parse_quote!(bool::default()),
            &parse_quote!(bool),
            &types,
            &defaults()
        ));
        for (expression, expected) in [(parse_quote!(String::new()), true), (parse_quote!(String::other()), false)] {
            let grouped = Expr::Group(syn::ExprGroup {
                attrs: Vec::new(),
                group_token: syn::token::Group::default(),
                expr: Box::new(expression),
            });
            assert_eq!(
                is_standard_default_constructor(&grouped, &parse_quote!(String), &plain, &defaults()),
                expected
            );
        }
    }

    #[test]
    fn resolved_defaults_reject_attributed_generic_methods_and_preserve_grouped_callees() {
        let imports = HashMap::default();
        let declarations = crate::ops::collect::Defaults::default();
        let names = ["T".into()];
        let types = Types {
            abstracts: &[],
            defaulted: &names,
            imports: &imports,
            defaults: &declarations,
            aliases: None,
            self_type: None,
            self_associated: None,
        };
        for (text, expected) in [
            ("((T::default()))", true),
            ("((T::default))()", true),
            ("(core::default::Default::default)()", true),
            ("#[cfg(any())] T::default()", false),
            ("T::default::<u8>()", false),
            ("<T as Trait>::default()", false),
            ("<Owner>::Default::default()", false),
            ("(factory())()", false),
            ("T::default(1)", false),
            ("T::other()", false),
        ] {
            assert_eq!(
                is_resolved_trait_default(&syn::parse_str(text).unwrap(), &types),
                expected,
                "{text}"
            );
        }
        let grouped = |expr| {
            Expr::Group(syn::ExprGroup {
                attrs: Vec::new(),
                group_token: syn::token::Group::default(),
                expr: Box::new(expr),
            })
        };
        assert!(is_resolved_trait_default(&grouped(parse_quote!(T::default())), &types));
        assert!(!is_resolved_trait_default(&grouped(parse_quote!(T::other())), &types));
        let paths = defaults();
        assert!(is_standard_default_constructor(
            &grouped(parse_quote!(String::new())),
            &parse_quote!(String),
            &types,
            &paths
        ));
        assert!(!is_standard_default_constructor(
            &grouped(parse_quote!(String::other())),
            &parse_quote!(String),
            &types,
            &paths
        ));
    }

    #[test]
    fn constructor_proofs_check_absolute_roots_on_both_sides_of_the_comparison() {
        let imports = HashMap::from_iter([
            ("std".into(), None),
            (
                format!("{EXTERN_ROOT_PREFIX}std"),
                Some(vec![ABSOLUTE_ROOT.into(), "foreign".into()]),
            ),
        ]);
        let declarations = crate::ops::collect::Defaults::default();
        let types = Types {
            abstracts: &[],
            defaulted: &[],
            imports: &imports,
            defaults: &declarations,
            aliases: None,
            self_type: None,
            self_associated: None,
        };
        for (expression, expected) in [
            ("::std::primitive::bool::default()", "bool"),
            ("bool::default()", "::std::primitive::bool"),
        ] {
            assert!(
                !is_standard_default_constructor(
                    &syn::parse_str(expression).unwrap(),
                    &syn::parse_str(expected).unwrap(),
                    &types,
                    &defaults()
                ),
                "{expression} -> {expected}"
            );
        }
    }

    #[test]
    fn leaked_default_equivalence_requires_exact_shared_reborrow_and_complete_callees() {
        for (text, expected) in [
            (
                "&*((::std::boxed::Box::leak(Box::new(Default::default()))))",
                Some("Default::default()"),
            ),
            ("&mut Box::leak(Box::new(Default::default()))", None),
            ("-*Box::leak(Box::new(Default::default()))", None),
            ("Box::leak(Box::new((left, right)))", Some("(left, right)")),
            ("::(Box::new(Default::default()))", None),
            ("Box::leak(Box::new(value)", None),
            ("(Box::leak(Box::new(value))", None),
            ("Box::leak(Box::new(value)) + tail", None),
        ] {
            assert_eq!(leaked_value(text), expected, "{text}");
        }
        for original in [
            "&mut Box::leak(Box::new(Default::default()))",
            "-*Box::leak(Box::new(Default::default()))",
        ] {
            assert!(
                !is_same_leak("&*Box::leak(Box::new(Default::default()))", original, &defaults(), &[]),
                "{original}"
            );
        }
    }

    #[test]
    fn local_unit_proofs_respect_module_ancestry_imports_and_opaque_prefixes() {
        let root = vec![(1, 0)];
        let child = vec![(1, 0), (2, 0)];
        let grandchild = vec![(1, 0), (2, 0), (3, 0)];
        let sibling = vec![(1, 0), (9, 0)];
        let empty = HashMap::default();
        let expression: Expr = parse_quote!(local);
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                fn local() {}
            ),
            &root,
        );
        assert!(calls.returns_unit(&expression, &grandchild, &empty));
        calls.module(&child);
        assert!(!calls.returns_unit(&expression, &grandchild, &empty));
        assert!(calls.returns_unit(&expression, &sibling, &empty));
        assert!(calls.returns_unit(&expression, &root, &empty));
        calls.opaque(&root);
        assert!(!calls.scope_is_transparent(&grandchild));
        assert!(calls.scope_is_transparent(&vec![(8, 0), (1, 0)]));
        assert!(!calls.returns_unit(&expression, &grandchild, &empty));
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                fn local() {}
            ),
            &root,
        );
        let imports = HashMap::from_iter([("*".into(), None)]);
        assert!(calls.returns_unit(&expression, &root, &imports));
        calls.imported("*", &child);
        assert!(!calls.returns_unit(&expression, &grandchild, &imports));
        assert!(calls.returns_unit(&expression, &root, &imports));
        calls.imported("local", &root);
        assert!(!calls.returns_unit(&expression, &root, &empty));
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                #[transform]
                fn local() {}
            ),
            &root,
        );
        assert!(!calls.returns_unit(&expression, &root, &empty));
        assert!(!calls.scope_is_transparent(&grandchild));
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                fn local() {}
            ),
            &root,
        );
        for text in ["::local", "<T>::local", "<T as Trait>::local", "other::local", "1"] {
            assert!(!calls.returns_unit(&syn::parse_str(text).unwrap(), &root, &empty), "{text}");
        }
    }

    #[test]
    fn default_constructor_proofs_reject_shadowing_and_nonconstructor_shapes() {
        let imports = HashMap::default();
        let declarations = crate::ops::collect::Defaults::of(&syn::parse_file("").unwrap());
        let types = Types {
            abstracts: &[],
            defaulted: &[],
            imports: &imports,
            defaults: &declarations,
            aliases: None,
            self_type: None,
            self_associated: None,
        };
        let paths = defaults();
        for (expression, expected_type, expected) in [
            ("(String::new())", "String", true),
            ("String::default()", "String", true),
            ("String::new()", "Vec<u8>", false),
            ("String::new()", "&str", false),
            ("true", "bool", false),
            ("(factory())()", "String", false),
            ("String::new(1)", "String", false),
            ("<String as Default>::default()", "String", false),
            ("String::new::<u8>()", "String", false),
            ("String::other()", "String", false),
            ("default()", "String", false),
            ("bool::default()", "bool", true),
            ("Option::<u8>::default()", "Option<u8>", true),
            ("Vec::<u8>::new()", "Vec<u8>", true),
            ("Option::<u8,u8>::default()", "Option<u8>", false),
        ] {
            assert_eq!(
                is_standard_default_constructor(
                    &syn::parse_str(expression).unwrap(),
                    &syn::parse_str(expected_type).unwrap(),
                    &types,
                    &paths
                ),
                expected,
                "{expression}: {expected_type}"
            );
        }
        let grouped = Expr::Group(syn::ExprGroup {
            attrs: Vec::new(),
            group_token: syn::token::Group::default(),
            expr: Box::new(parse_quote!(String::new())),
        });
        assert!(is_standard_default_constructor(&grouped, &parse_quote!(String), &types, &paths));
        let aliases = HashMap::from_iter([("String".to_owned(), None)]);
        for shadow in [
            Types {
                abstracts: &["Default".to_owned()],
                ..types
            },
            Types {
                aliases: Some(&aliases),
                ..types
            },
            Types {
                abstracts: &["String".to_owned()],
                ..types
            },
        ] {
            assert!(!is_standard_default_constructor(
                &parse_quote!(String::new()),
                &parse_quote!(String),
                &shadow,
                &paths
            ));
        }
        let mut call: syn::ExprCall = parse_quote!(String::new());
        let Expr::Path(path) = &mut *call.func else { unreachable!() };
        path.path.segments.clear();
        assert!(!is_standard_default_constructor(
            &Expr::Call(call),
            &parse_quote!(String),
            &types,
            &paths
        ));
    }

    #[test]
    fn resolved_trait_defaults_and_local_calls_require_unambiguous_paths() {
        let imports = HashMap::default();
        let declarations = crate::ops::collect::Defaults::of(&syn::parse_file("").unwrap());
        let types = Types {
            abstracts: &[],
            defaulted: &["T".to_owned()],
            imports: &imports,
            defaults: &declarations,
            aliases: None,
            self_type: None,
            self_associated: None,
        };
        for (text, expected) in [
            ("(T::default())", true),
            ("(T::default)()", true),
            ("T::default(1)", false),
            ("(factory())()", false),
            ("<T as Default>::default()", false),
            ("T::default::<u8>()", false),
            ("T::other()", false),
            ("default()", false),
        ] {
            assert_eq!(
                is_resolved_trait_default(&syn::parse_str(text).unwrap(), &types),
                expected,
                "{text}"
            );
        }
        let grouped = Expr::Group(syn::ExprGroup {
            attrs: Vec::new(),
            group_token: syn::token::Group::default(),
            expr: Box::new(parse_quote!(T::default())),
        });
        assert!(is_resolved_trait_default(&grouped, &types));
        let mut call: syn::ExprCall = parse_quote!(T::default());
        let Expr::Path(path) = &mut *call.func else { unreachable!() };
        path.path.segments.clear();
        assert!(!is_resolved_trait_default(&Expr::Call(call), &types));
        let mut calls = LocalCalls::default();
        calls.function(
            &parse_quote!(
                fn local() {}
            ),
            &Vec::new(),
        );
        assert!(calls.returns_unit(&parse_quote!(local), &Vec::new(), &imports));
        for text in ["1", "::local", "module::local", "<T as Trait>::local", "<T>::local"] {
            assert!(!calls.returns_unit(&syn::parse_str(text).unwrap(), &Vec::new(), &imports), "{text}");
        }
    }

    #[test]
    fn leak_equivalence_requires_both_defaults_and_complete_balanced_calls() {
        let defaults = defaults();
        let defaulted = vec!["T".to_owned()];
        for (left, right, expected) in [
            ("Box::leak(Box::new(T::default()))", "Box::leak(Box::new(Default::default()))", true),
            ("Box::leak(Box::new(1))", "Box::leak(Box::new(Default::default()))", false),
            ("Box::leak(Box::new(T::default()))", "Box::leak(Box::new(1))", false),
            ("Box::leak(Box::new(1))", "Box::leak(Box::new(2))", false),
            ("Box::leak(Box::new((1)))", "Box::leak(Box::new((1)))", true),
        ] {
            assert_eq!(is_same_leak(left, right, &defaults, &defaulted), expected, "{left} / {right}");
        }
        for (text, expected) in [
            ("", None),
            ("&", None),
            ("*", None),
            ("&*", None),
            ("/*", None),
            ("Box::leak(Box::new())", None),
            ("Box::leak(Box::new((value))", None),
            ("Box::leak(Box::new(value", None),
            ("Box::leak(Box::new(value)) extra", None),
            ("Box::leak(Box::new(value))", Some("value")),
        ] {
            assert_eq!(leaked_value(text), expected, "{text}");
        }
        for malformed in ["Box : new", "Box +: new", "Box :+ new", "(Box::new", "Box::new)"] {
            let tokens = lexemes(malformed).unwrap();
            assert_eq!(path_segments(&tokens), None, "{malformed}");
        }
        for text in ["(x", "x)", "((x)) + ((y))"] {
            let tokens = lexemes(text).unwrap();
            assert_eq!(strip_parentheses(&tokens).len(), tokens.len(), "{text}");
        }
    }

    #[test]
    fn layout_and_comments_do_not_change_token_equality() {
        assert!(same_tokens("Some(1)", "Some /* note */ ( 1 )"));
    }

    #[test]
    fn punctuation_jointness_remains_semantic() {
        assert!(!same_tokens("a >= b", "a > = b"));
        assert!(!same_tokens("c\"text\"", "c \"text\""));
    }

    #[test]
    #[cfg_attr(miri, ignore = "10,000 tokenization checks are a native source-map stress regression")]
    fn repeated_noop_checks_do_not_advance_the_proc_macro_source_map() {
        let marker = || {
            "source_map_marker"
                .parse::<proc_macro2::TokenStream>()
                .expect("the marker tokenizes")
                .into_iter()
                .next()
                .expect("the marker has one token")
                .span()
                .byte_range()
                .start
        };
        let first = marker();
        let second = marker();
        let expected_growth = second.saturating_sub(first);
        let defaults = DefaultPaths::of(&syn::parse_file("").expect("an empty file parses"));
        let defaulted = vec!["T".to_owned()];

        for _candidate in 0..10_000 {
            assert!(is_noop(
                "&*Box::leak(Box::new(Default::default()))",
                "{ Box::leak(Box::new(T::default())) }",
                Shape::Block,
                &defaults,
                &defaulted,
            ));
        }

        assert_eq!(marker().saturating_sub(second), expected_growth);
    }

    /// The substring pre-check that skips tokenizing non-leak shapes must not change the answer:
    /// it has to still recognize a genuine match and still reject anything lacking the literal
    /// `leak` text, which is the only case it fast-paths.
    #[test]
    fn the_leak_prefilter_rejects_and_accepts_the_same_pairs_as_full_tokenization() {
        let defaults = defaults();

        assert!(is_same_leak(
            "Box::leak(Box::new(Default::default()))",
            "Box::leak(Box::new(T::default()))",
            &defaults,
            &[String::from("T")],
        ));
        assert!(!is_same_leak("None", "0", &defaults, &[]));
        assert!(!is_same_leak("Box::leak(Box::new(1))", "0", &defaults, &[]));
        assert!(is_same_leak("Box::leak(Box::new(1))", "Box::leak(Box::new(1))", &defaults, &[],));
        assert!(!is_same_leak("Box::leak(Box::new(1))", "Box::leak(Box::new(2))", &defaults, &[],));
    }

    #[test]
    fn literal_validation_accepts_only_complete_rust_literals() {
        assert!(valid_literal(LiteralKind::Int {
            base: rustc_lexer::Base::Decimal,
            empty_int: false,
        }));
        assert!(!valid_literal(LiteralKind::Int {
            base: rustc_lexer::Base::Decimal,
            empty_int: true,
        }));
    }

    #[test]
    fn leaked_values_and_call_arguments_reject_non_plain_calls() {
        let leaked = "&*(Box::leak(Box::new((value))))";

        assert_eq!(leaked_value(leaked), Some("(value)"));
        assert_eq!(leaked_value("Box::leak(Box::new(value))"), Some("value"));
        assert_eq!(leaked_value("&Box::leak(Box::new(value))"), None);
        assert_eq!(leaked_value("*Box::leak(Box::new(value))"), None);
        assert_eq!(leaked_value("Box::leak(Box::new((left, right)))"), Some("(left, right)"));

        let extra = "Box::new(value)()";
        let extra_tokens = lexemes(extra).expect("the extra call tokenizes");
        assert_eq!(call_argument(extra, &extra_tokens, "Box", "new"), None);

        let multiple = "Box::new(value, other)";
        let multiple_tokens = lexemes(multiple).expect("the multi-argument call tokenizes");
        assert_eq!(call_argument(multiple, &multiple_tokens, "Box", "new"), None);

        let empty = "Box::new()";
        let empty_tokens = lexemes(empty).expect("the empty call tokenizes");
        assert_eq!(call_argument(empty, &empty_tokens, "Box", "new"), None);

        let wrong_callee = "Vec::new(value)";
        let wrong_tokens = lexemes(wrong_callee).expect("the wrong callee tokenizes");
        assert_eq!(call_argument(wrong_callee, &wrong_tokens, "Box", "new"), None);

        let unterminated = "Box::new(value";
        let unterminated_tokens = lexemes(unterminated).expect("the unterminated call tokenizes");
        assert_eq!(call_argument(unterminated, &unterminated_tokens, "Box", "new"), None);

        let malformed_path = "Box.new(value)";
        let malformed_tokens = lexemes(malformed_path).expect("the malformed path tokenizes");
        assert!(!path_ends_with(&malformed_tokens[..2], "Box", "new"));

        let absolute = "::alloc::boxed::Box::new";
        let absolute_tokens = lexemes(absolute).expect("the absolute path tokenizes");
        assert!(path_ends_with(&absolute_tokens, "Box", "new"));
        assert!(!path_ends_with(&absolute_tokens, "Vec", "new"));

        let interrupted_leading_colon = ": + Box::new";
        let interrupted_tokens = lexemes(interrupted_leading_colon).expect("the interrupted path tokenizes");
        assert!(!path_ends_with(&interrupted_tokens, "Box", "new"));

        for malformed in ["::", "Box:", "Box:::new", "Box::new::", "Box::0"] {
            let tokens = lexemes(malformed).expect("the malformed path still tokenizes");
            assert!(path_segments(&tokens).is_none(), "{malformed}");
        }

        let partly_parenthesized = "(value) + other";
        let partly_parenthesized_tokens = lexemes(partly_parenthesized).expect("the expression tokenizes");
        assert_eq!(
            strip_parentheses(&partly_parenthesized_tokens).len(),
            partly_parenthesized_tokens.len()
        );

        let two_parenthesized_terms = "(left) + (right)";
        let two_parenthesized_tokens = lexemes(two_parenthesized_terms).expect("the expression tokenizes");
        assert_eq!(strip_parentheses(&two_parenthesized_tokens).len(), two_parenthesized_tokens.len());

        let unterminated_parenthesis = "(value";
        let unterminated_parenthesis_tokens = lexemes(unterminated_parenthesis).expect("the expression tokenizes");
        assert_eq!(
            strip_parentheses(&unterminated_parenthesis_tokens).len(),
            unterminated_parenthesis_tokens.len()
        );
    }

    #[test]
    fn leak_comparison_rejects_text_that_only_mentions_leak() {
        assert!(!is_same_leak("leak + 1", "leak + 1", &defaults(), &[]));
    }

    #[test]
    fn default_call_checks_reject_invalid_shapes() {
        let defaults = defaults();

        assert!(!is_default_call("/*", &defaults, &[]));
        assert!(!is_default_call("Default::default", &defaults, &[]));
        assert!(!is_default_call("Default::default(value)", &defaults, &[]));
        assert!(!is_default_call("1()", &defaults, &[]));
        assert!(!is_default_call("Default::default() + 1", &defaults, &[]));
        assert!(is_default_call("(Default::default())", &defaults, &[]));
    }

    #[test]
    fn noop_block_stripping_applies_only_to_block_shapes() {
        let defaults = defaults();

        assert!(is_noop("true", "{ true }", Shape::Block, &defaults, &[]));
        assert!(is_noop("true", "{ true }", Shape::IterBlock, &defaults, &[]));
        assert!(!is_noop("true", "{ true }", Shape::Expr, &defaults, &[]));
        assert!(!is_noop("true", "{ true }", Shape::Continue, &defaults, &[]));
    }

    #[test]
    fn invalid_tokens_are_rejected_while_literals_remain_valid() {
        assert!(!same_tokens("/*", "/*"));
        assert!(lexemes("/*").is_none());

        let invalid = rustc_lexer::tokenize("/*")
            .next()
            .expect("the unterminated block comment yields one token")
            .kind;
        assert!(!valid(invalid));

        #[rustfmt::skip]
        let literal_kind = rustc_lexer::tokenize("1").find_map(|token| match token.kind { TokenKind::Literal { kind, .. } => Some(kind), _ => None }).expect("an integer tokenizes as a literal");
        let valid_literal_fn: fn(LiteralKind) -> bool = valid_literal;
        assert!(valid_literal_fn(literal_kind));
    }
}
