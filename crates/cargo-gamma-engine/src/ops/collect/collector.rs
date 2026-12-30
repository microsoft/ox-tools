// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Display;
use core::iter::once;
use core::mem::{replace, take};
use core::num::NonZeroU8;
use core::ops::Range;
use std::sync::Arc;

use compact_str::{CompactString, format_compact};
use proc_macro2::Span;
use rustc_lexer::TokenKind;
use syn::punctuated::Punctuated;
use syn::token::Comma;
use syn::visit::{self, Visit};
use syn::{
    Arm, Attribute, BinOp, Block, Expr, ExprArray, ExprAsync, ExprBinary, ExprBreak, ExprCall, ExprCast, ExprClosure, ExprContinue,
    ExprField, ExprForLoop, ExprIf, ExprIndex, ExprLet, ExprLit, ExprLoop, ExprMatch, ExprMethodCall, ExprRange, ExprReference, ExprRepeat,
    ExprReturn, ExprStruct, ExprTry, ExprUnary, ExprWhile, FnArg, GenericArgument, Generics, ImplItem, ImplItemConst, ImplItemFn, Item,
    ItemConst, ItemFn, ItemImpl, ItemMod, ItemStatic, ItemTrait, Lit, Local, Macro, Member, Pat, PathArguments, RangeLimits, ReturnType,
    Signature, Stmt, TraitItemConst, TraitItemFn, Type, UnOp, Variant,
};

use super::stated::stated_range;
use super::{Candidate, Defaults, Shape};
use crate::cfg::CfgSet;
use crate::model::{normalize_site_text, site_key};
use crate::ops::collect::defaults::Declarations;
use crate::ops::registry::Selection;
use crate::parse::{Extent as _, SourceFile};
use crate::{HashMap, HashSet};

mod api_identity;
mod calls;
mod enum_semantics;
mod indexes;
mod infallible;
mod lexical;
mod noop;
mod operators;
mod ownership;
pub(super) mod phase_one;
mod predicates;
mod read_only;
mod resource;
mod tables;
mod temporaries;
mod types;
mod values;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod survivor_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod ownership_tests;

#[cfg(test)]
use indexes::ABSOLUTE_ROOT;
use indexes::{Indexes, NumericUses, ScopePath, block_id, indexes_in, module_id};
use noop::{LocalCalls, is_noop, unused_primitive_parameter};
use predicates::{
    active_statements, binds_a_pattern, boolean_literal, callee_name, callee_type, declared_name, diverges, expr_attrs,
    ident_returns_float, is_assign_op, is_capacity_call, is_capacity_result, is_catch_all, is_default_call, is_diagnostic_message,
    is_int_literal, is_integer_zero_literal, is_numeric_binding, is_numeric_return, is_promotable, is_textual, is_unsigned_binding,
    loop_produces_value, primitive_numeric_method, returns_numeric, returns_result, stmt_attrs, supports_unit_arithmetic_type,
    tail_uses_block_locals, uses_pattern_bindings,
};
use tables::{binary_replacements, in_place_reorder, method_renames};
use types::{Types, returns_undefaultable_error, undefaulted_parameters};
use values::{Kind, resolve_type, return_values};

use super::Confidence;
use super::defaults::{impl_item_attrs, item_attrs, standard_defaulted_parameters, trait_item_attrs};

/// The marker string every string-valued mutant is replaced by.
///
/// It is deliberately implausible: a test that happens to accept it was almost certainly not
/// asserting on the string at all.
const XYZZY: &str = "xyzzy";

fn numeric_associated_call(call: &ExprCall) -> bool {
    callee_type(&call.func).is_some_and(|name| supports_unit_arithmetic_type(&name))
        && callee_name(&call.func).is_some_and(|name| {
            matches!(
                name.as_str(),
                "from" | "from_be" | "from_le" | "from_be_bytes" | "from_le_bytes" | "from_ne_bytes"
            )
        })
}

fn saturating_ordinal(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

fn compare_identity_sites(
    (left_key, left_span): &(u128, Range<usize>),
    (right_key, right_span): &(u128, Range<usize>),
) -> core::cmp::Ordering {
    left_key
        .cmp(right_key)
        .then_with(|| left_span.start.cmp(&right_span.start))
        .then_with(|| left_span.end.cmp(&right_span.end))
}

fn lifetime_only_arguments(arguments: &PathArguments) -> bool {
    match arguments {
        PathArguments::None => true,
        PathArguments::AngleBracketed(arguments) => arguments
            .args
            .iter()
            .all(|argument| matches!(argument, syn::GenericArgument::Lifetime(_))),
        PathArguments::Parenthesized(_) => false,
    }
}

fn impl_receiver_type(receiver: &syn::Receiver, ty: Type) -> Option<Type> {
    with_receiver_type(receiver, |receiver| match receiver {
        ReceiverType::Reference { mutability, .. } => {
            // `&` binds tighter than `+`: `&dyn Trait + 'a` is not a type, `&(dyn Trait + 'a)` is.
            let ty = match ty {
                Type::TraitObject(object) if object.bounds.len() > 1 => syn::parse_quote!((#object)),
                ty => ty,
            };

            if mutability.is_some() {
                syn::parse_quote!(&mut #ty)
            } else {
                syn::parse_quote!(&#ty)
            }
        }
        ReceiverType::Value => ty,
        ReceiverType::Typed(annotated) => types::substitute_type(annotated, &HashMap::from_iter([("Self".into(), ty)])),
    })
}

enum ReceiverType<'a> {
    Value,
    Reference {
        lifetime: &'a Option<syn::Lifetime>,
        mutability: &'a Option<syn::token::Mut>,
    },
    Typed(&'a Type),
}

// Preserve syn's future-variant fallback while measuring each supported receiver operation.
#[cfg_attr(coverage_nightly, coverage(off))]
fn with_receiver_type<T>(receiver: &syn::Receiver, apply: impl FnOnce(ReceiverType<'_>) -> T) -> Option<T> {
    Some(apply(match &receiver.kind {
        syn::ReceiverKind::Value => ReceiverType::Value,
        syn::ReceiverKind::Reference(_, lifetime, mutability) => ReceiverType::Reference { lifetime, mutability },
        syn::ReceiverKind::Typed(_, ty) => ReceiverType::Typed(ty),
        _ => return None,
    }))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn with_source_slices(source: &str, [before, after]: [Range<usize>; 2], apply: impl FnOnce(&str, &str)) {
    if let (Some(before), Some(after)) = (source.get(before), source.get(after)) {
        apply(before, after);
    }
}

type ScopedType<'a> = (&'a Type, &'a ScopePath, &'a HashMap<String, Option<Vec<String>>>);

struct ReceiverFacts<'a> {
    ty: Type,
    origin: ScopePath,
    imports: &'a HashMap<String, Option<Vec<String>>>,
}

struct LocalBinding {
    numeric: bool,
    scope: ScopePath,
}

/// One reversible change to the block-scoped binding evidence.
///
/// Remembered so a lexical block can undo exactly what it wrote — its own insertions and shadows —
/// rather than restoring a saved copy of the whole in-scope set. Replaying every entry recorded
/// since a block was entered, in reverse, returns `bindings` and `deferred` to the state they held
/// on entry even when a name was touched more than once.
struct BindingType {
    ty: Type,
    imports: HashMap<String, Option<Vec<String>>>,
    scope: ScopePath,
    resource_trusted: bool,
}

enum Undo {
    /// Restores `bindings[name]` to the value it held before the block wrote it: `Some(was)` puts
    /// the prior type evidence back, `None` removes a name the block introduced.
    Binding(String, Option<LocalBinding>),
    BindingType(String, Option<Box<BindingType>>),
    InferredUnsigned(String, bool),
    InferredFloating(String, bool),
    ResourceIterator(String, Option<resource::Binding>),

    /// Restores whether `deferred` contained `name` before the block changed it.
    Deferred(String, bool),
}

struct LoopContext {
    label: Option<String>,
    produces_value: bool,
    proof: Option<resource::LoopProof>,
}

#[derive(Clone, Copy)]
enum UnsignedReturn {
    Other,
    BodyPending,
    BodyEntered,
}

/// The traversal state.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent lexical and type-evidence flags describe overlapping traversal contexts, not a single state machine"
)]
pub(super) struct Collector<'a> {
    file: &'a SourceFile,
    selection: &'a Selection,

    /// The enclosing item path at each nesting level, each entry already fully joined.
    ///
    /// Storing the joined form rather than the segments means emitting a candidate rebuilds nothing,
    /// and a large tree emits far more candidates than it opens scopes. Shared rather than owned so
    /// that emitting is a pointer copy: every candidate under one scope names the same path.
    scope: Vec<Arc<str>>,

    /// The path of a candidate outside any item, shared for the same reason.
    outermost: Arc<str>,

    /// Terminal name of the enclosing implemented trait.
    trait_impl: Option<Arc<str>>,

    candidates: Vec<Candidate>,
    discarded_result: Option<Range<usize>>,
    expression_contents: HashMap<Range<usize>, Range<usize>>,
    statement_blocks: HashSet<Range<usize>>,
    consuming_sites: HashMap<Range<usize>, Range<usize>>,
    ownership_lifts: HashMap<Range<usize>, Range<usize>>,
    identity_sites: HashMap<(u128, Range<usize>), u32>,
    candidate_identity_sites: Vec<(u128, Range<usize>)>,

    /// Depth of nesting inside a context where mutation is not possible or not useful.
    ///
    /// Const and static initializers are the important case: the encoding wraps the original
    /// expression in an `if` over a function call, which is not permitted in a const context. A
    /// mutant that cannot compile is not a weak test, it is noise, so these are never generated
    /// rather than generated and then rolled back.
    inert_depth: usize,
    const_guard_depth: usize,

    /// Whether the `impl` block being traversed implements `Default`.
    ///
    /// Replacing a function body with `Default::default()` is the fallback for a type this tool
    /// cannot name a value of, and inside `impl Default for T` that fallback names the very
    /// function being replaced. The mutant is unbounded recursion, so it neither compiles into
    /// something meaningful nor fails fast: it exhausts the stack, which costs a full timeout to
    /// discover and says nothing about the tests.
    in_default_impl: bool,

    /// Whether enclosing impl attributes may introduce parameter uses during expansion.
    impl_parameters_opaque: bool,

    /// The type named by `Self` inside the enclosing `impl` block.
    impl_self_type: Option<Type>,

    /// Whether the impl owner resolves through a type parameter declared by that impl.
    impl_self_generic: bool,

    /// The declaration scope in which the enclosing impl owner resolves.
    impl_self_scope: ScopePath,

    /// Concrete associated types declared by the enclosing `impl` block.
    impl_self_associated: HashMap<String, Type>,

    /// The names this file uses for the standard `Default` trait and its fallback spelling.
    ///
    /// The fallback values this collector emits use `Default::default()`, but inherent methods and
    /// custom traits can have the same spelling. This resolver keeps no-op elimination tied to
    /// the standard trait while recognizing a bare shadow that the fallback text would recurse
    /// through.
    declarations: Arc<Declarations>,

    /// Caller-supplied `Err(...)` payloads, from `--error`.
    errors: &'a [String],

    /// Whether the function being traversed returns a number.
    ///
    /// Perturbing a returned value only makes sense when the value is one that can be off by one.
    /// Without this the family offered `(Vec::new()) + 1` for every function returning a
    /// collection, and each of those costs a rollback round to discover it never compiled.
    numeric_return: bool,

    /// Whether an unsigned-returning function is awaiting or traversing its body.
    unsigned_return: UnsignedReturn,

    /// Zero literals in value-producing positions whose surrounding syntax requires unsigned.
    unsigned_zeros: Vec<Range<usize>>,

    /// Zero literals in value-producing positions whose surrounding syntax requires signed.
    signed_zeros: Vec<Range<usize>>,

    /// Default-valued variant replacements proved by an explicit expected type.
    admissible_defaults: Vec<Range<usize>>,

    /// Copy-safe parameter values reusable as opposite-variant payloads.
    reusable_payloads: Vec<(Range<usize>, CompactString)>,

    /// The explicit return type of the function or closure currently being traversed.
    expected_return: Option<Type>,

    /// `continue;` statements whose deletion would give a value-producing branch the unit type.
    undeletable_statements: Vec<Range<usize>>,

    /// Loop expressions whose surrounding expected type cannot accept a valueless `break`.
    value_required_loops: Vec<Range<usize>>,

    /// Whether the enclosing function returns a `Result` whose error type comes from another crate.
    ///
    /// `Ok(v)` becoming `Err(Default::default())` needs an error value, and the error type is fixed
    /// by the signature rather than visible at the call site. Recording it on the way in is what
    /// lets the site be screened.
    foreign_error_return: bool,

    /// Numeric evidence and declaration scopes for bindings in the enclosing function.
    ///
    /// The perturbation family adds one to an expression, and the commonest thing it is offered is
    /// a bare identifier — for which nothing in the syntax says whether it is an integer or a
    /// `String`. Function parameters and annotated `let`s are the two places a local type is
    /// written down in the source, and recording them converts most of those guesses into an
    /// answer. A binding that is not here was never written down, and is left alone rather than
    /// assumed either way.
    ///
    /// `numeric` means the source says the name holds a number. Absent and `false` both mean
    /// the source does not say so: the family is only offered on positive evidence.
    bindings: HashMap<String, LocalBinding>,

    /// Source-written types of in-scope parameters and locals.
    binding_types: HashMap<String, BindingType>,
    closure_inputs: HashMap<Range<usize>, Type>,
    /// Bindings known to be unsigned from their initializer or use, without inventing an exact
    /// source type for them.
    inferred_unsigned: HashSet<String>,
    inferred_floating: HashSet<String>,
    parameter_types: HashMap<String, Type>,
    parameter_scope: ScopePath,

    /// Whether each field name declared anywhere in this file holds a number.
    ///
    /// Collected in one pass before traversal, because a field is very often read above the
    /// `struct` that declares it and an in-order record would miss exactly those uses. A name two
    /// structs declare with disagreeing types is recorded as unknown: without type resolution
    /// there is no way to tell which one a given `x.count` refers to.
    fields: HashMap<String, bool>,

    /// Names the file uses somewhere in a way only a number can be used.
    ///
    /// Read as evidence of last resort, after annotations and initialisers have had their say.
    numeric_uses: NumericUses,
    numeric_evidence: lexical::Evidence<'a>,
    #[cfg(test)]
    reuse_receivers: bool,
    #[cfg(test)]
    receiver_queries: core::cell::Cell<usize>,
    #[cfg(test)]
    signature_freezes: core::cell::Cell<usize>,

    /// Whether each constant and static declared anywhere in this file holds a number.
    ///
    /// Constant-style spelling says nothing about type: `MAX` may be numeric, while
    /// `JUSTFILE_PATH` and `UNIX_EPOCH` are not. The declaration says which is which, in the file,
    /// in writing, so it is read rather than guessed.
    /// Collected in one pass ahead of traversal for the same reason the field index is: a constant
    /// is very often used above the item that declares it.
    constants: HashMap<String, bool>,

    /// Unambiguous source-written field and constant types.
    declared_types: HashMap<String, Option<Type>>,

    /// Locally visible function return types and aliases.
    calls: calls::Calls,
    local_calls: LocalCalls,
    implicit_prelude: bool,
    aliases: HashMap<String, Option<types::Alias>>,
    scope_aliases: HashMap<ScopePath, HashMap<String, Option<types::Alias>>>,
    scope_value_items: HashMap<ScopePath, HashSet<String>>,
    #[cfg(test)]
    block_scopes: HashSet<ScopePath>,

    /// Names in the enclosing function declared by a `let` that supplies no initialiser.
    ///
    /// A `let scanned;` whose value is settled later by a plain assignment makes that assignment
    /// load-bearing: delete it and the binding is still uninitialised at its first use. That is a
    /// compile error rather than a mutant, and an unusually awkward one, because rustc reports
    /// E0381 at the *use*, which is a different statement from the one that was mutated. Withdrawal
    /// attributes a diagnostic to the mutant occupying its span, finds no mutant there, and gives
    /// up on the whole run rather than on the one bad mutant. Recording the deferred names lets
    /// their initialising assignments be passed over before any of that can happen.
    deferred: HashSet<String>,

    /// The undo log a lexical block replays on the way out, so leaving a block restores the binding
    /// evidence it changed without copying the whole in-scope set.
    ///
    /// A block can see its enclosing scope's `bindings` and `deferred`, so it inherits them rather
    /// than starting fresh; what it must not do is let its own insertions and shadows outlive it.
    /// Each entry records one touched name's prior state, and [`Collector::in_scope`] reverses its
    /// own suffix in reverse order on exit — undoing exactly what the block added, at a cost that
    /// grows with the names the block touches rather than with every name in scope. A nested
    /// function ([`Collector::in_function`]) swaps the maps out wholesale instead, so it discards
    /// its own suffix rather than replaying it.
    undo: Vec<Undo>,

    /// Type parameters in scope that are not known to implement `Default`.
    ///
    /// The `fn_value` family reaches for `Default::default()` whenever it cannot name a value of a
    /// type, and for an abstract type that is a guess rather than a fact: nothing says a caller's
    /// `E` or a trait's `Self::Value` has a `Default`, and on a serde-shaped API almost none of
    /// them do. Holding the names lets the guess be withheld exactly where it is unfounded.
    generics: Vec<String>,
    /// Type-parameter declarations and their lexical scopes, innermost last.
    generic_declarations: Vec<(String, ScopePath)>,
    ownership_generics: Vec<String>,
    format_macro_shadowed: bool,

    /// Type parameters in scope that are known to implement the standard `Default` trait.
    ///
    /// This is intentionally separate from `generics`: one controls whether a fallback value can
    /// be emitted, while this one says whether `T::default()` is exactly the standard fallback
    /// already present in a body.
    defaulted: Vec<String>,

    /// Const-generic names occupying the value namespace.
    const_parameters: Vec<String>,

    /// Type parameters in scope that are known to implement a standard iterator trait.
    iterator_bounded: Vec<String>,
    reader_bounded: Vec<String>,
    function_bound_depth: Option<(usize, usize)>,

    /// The configuration predicates that hold for the build this file will be part of.
    ///
    /// Code behind a predicate that does not hold is stripped by the compiler, so a guard there is
    /// never compiled, no test can activate it, and the mutant would be reported as a survivor no
    /// test could ever have caught.
    cfg: &'a CfgSet,

    /// Imports written directly in the file's root module.
    root_imports: HashMap<String, Option<Vec<String>>>,

    /// Imports and shadows visible in each nested lexical scope.
    scope_imports: HashMap<ScopePath, HashMap<String, Option<Vec<String>>>>,

    /// Lexical scope path during the mutation pass.
    scope_path: ScopePath,

    /// What the rest of the workspace implements `Default` for.
    defaults: &'a Defaults,

    /// The spans and replacement texts already recorded, so no two candidates can be the same edit.
    ///
    /// Mutators are written independently and several of them converge on the same small integers:
    /// `int_increment` and `int_to_one` both turn a literal `0` into `1`, and `int_decrement` and
    /// `int_to_zero` both turn a `1` into `0`. Two names for one edit is still one edit — the same
    /// build, the same tests, the same verdict — so the second is pure cost, and it also weights
    /// its site twice in the score.
    /// Keyed by span, holding the indices into `candidates` already emitted there.
    ///
    /// Indices rather than the replacement text: the text is already owned by the candidate, and
    /// copying it into a key would be one heap allocation per site for a value thrown away at the
    /// end of collection. A span carries one or two candidates in almost every case, so the scan is
    /// shorter than hashing the string would be.
    seen: HashMap<(usize, usize), Vec<u32>>,
    retain_mutator_identities: bool,

    /// Enclosing loops, used to reject a valueless `break` when its target requires a value.
    loops: Vec<LoopContext>,
    resource_transparent: bool,
    resource_iterators: HashMap<String, resource::Binding>,
    resource_callers: Option<Vec<resource::LoopProof>>,
    infallible_tries: HashSet<Range<usize>>,
}

impl<'a> Collector<'a> {
    /// Creates a collector rooted at the file's top-level scope.
    pub(super) fn new(
        file: &'a SourceFile,
        selection: &'a Selection,
        errors: &'a [String],
        cfg: &'a CfgSet,
        defaults: &'a Defaults,
    ) -> Self {
        Self::with_indexes(file, selection, errors, cfg, defaults, indexes_in(&file.ast, selection, cfg))
    }

    /// Creates a collector from indexes a caller already built.
    ///
    /// Lets the fused phase-one pass (`collector::phase_one`) hand over the indexes it computed in
    /// its own single walk, so the collector's traversal does not pay for computing them a second
    /// time the way [`Collector::new`] otherwise would.
    pub(super) fn with_indexes(
        file: &'a SourceFile,
        selection: &'a Selection,
        errors: &'a [String],
        cfg: &'a CfgSet,
        defaults: &'a Defaults,
        mut indexes: Indexes,
    ) -> Self {
        let declarations = defaults.declarations_for(file, cfg);
        let calls = calls::Calls::with_declarations(&file.ast, cfg, &indexes, Arc::clone(&declarations));
        calls.annotate_imports(&mut indexes.scope_imports);
        for imports in once(&mut indexes.root_imports).chain(indexes.scope_imports.values_mut()) {
            let _old = imports.insert(types::SOURCE_FILE.to_owned(), Some(vec![file.path.as_str().to_owned()]));
        }
        let mut local_calls = core::mem::take(&mut indexes.local_calls);
        local_calls.resolve_default_macros(&indexes, &declarations.paths, defaults, file.path.as_ref());
        let mut numeric_evidence = lexical::evidence(&file.ast, cfg);
        let read_only = core::mem::take(&mut numeric_evidence.read_only);

        Self {
            file,
            selection,
            scope: Vec::new(),
            outermost: Arc::from(""),
            trait_impl: None,
            candidates: Vec::new(),
            discarded_result: None,
            expression_contents: read_only.expressions,
            statement_blocks: read_only.statement_blocks,
            consuming_sites: read_only.temporaries,
            identity_sites: HashMap::default(),
            candidate_identity_sites: Vec::new(),
            ownership_lifts: HashMap::default(),
            inert_depth: 0,
            const_guard_depth: 0,
            in_default_impl: false,
            impl_parameters_opaque: false,
            impl_self_type: None,
            impl_self_generic:
            // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "The initial impl_self_type is None, so Self is not an enum constructor regardless of this flag. Entering an impl replaces both owner and flag before visiting its body, and leaving restores both. Traits clear the owner. Flipping only this initial flag cannot change constructor classification or candidates.")]
            false,
            impl_self_scope: Vec::new(),
            impl_self_associated: HashMap::default(),
            declarations,
            numeric_return: false,
            unsigned_return: UnsignedReturn::Other,
            unsigned_zeros: Vec::new(),
            signed_zeros: Vec::new(),
            admissible_defaults: Vec::new(),
            reusable_payloads: Vec::new(),
            expected_return: None,
            undeletable_statements: Vec::new(),
            value_required_loops: Vec::new(),
            foreign_error_return: false,
            bindings: HashMap::default(),
            binding_types: HashMap::default(),
            closure_inputs: HashMap::default(),
            inferred_unsigned: HashSet::default(),
            inferred_floating: HashSet::default(),
            parameter_types: HashMap::default(),
            parameter_scope: Vec::new(),
            fields: indexes.fields,
            root_imports: indexes.root_imports,
            scope_imports: indexes.scope_imports,
            scope_path: Vec::new(),
            defaults,
            numeric_uses: indexes.numeric_uses,
            numeric_evidence,
            #[cfg(test)]
            reuse_receivers: true,
            #[cfg(test)]
            receiver_queries: core::cell::Cell::new(0),
            #[cfg(test)]
            signature_freezes: core::cell::Cell::new(0),
            constants: indexes.constants,
            declared_types: indexes.declared_types,
            calls,
            local_calls,
            implicit_prelude: !file
                .ast
                .attrs
                .iter()
                .any(|attribute| attribute.path().is_ident("no_implicit_prelude")),
            aliases: indexes.scope_aliases.get(&Vec::new()).cloned().unwrap_or_default(),
            scope_aliases: indexes.scope_aliases,
            scope_value_items: indexes.scope_value_items,
            #[cfg(test)]
            block_scopes: indexes.block_scopes,
            deferred: HashSet::default(),
            undo: Vec::new(),
            generics: Vec::new(),
            generic_declarations: Vec::new(),
            ownership_generics: Vec::new(),
            format_macro_shadowed: read_only.format_macro_shadowed,
            defaulted: Vec::new(),
            const_parameters: Vec::new(),
            iterator_bounded: Vec::new(),
            reader_bounded: Vec::new(),
            function_bound_depth: None,
            errors,
            cfg,
            seen: HashMap::default(),
            retain_mutator_identities: false,
            loops: Vec::new(),
            resource_transparent: super::resource_namespaces::declaration_attributes(&file.ast.attrs),
            resource_iterators: HashMap::default(),
            resource_callers: defaults.resource_sources().complete_single_source(file.path.as_ref()).then(Vec::new),
            infallible_tries: HashSet::default(),
        }
    }

    pub(super) fn retaining_mutator_identities(mut self) -> Self {
        self.retain_mutator_identities = true;
        self
    }

    /// Consumes the collector, returning what it found.
    pub(super) fn finish(mut self) -> Vec<Candidate> {
        let mut sites = self.identity_sites.into_keys().collect::<Vec<_>>();
        sites.sort_by(compare_identity_sites);
        let mut occurrences = HashMap::<u128, u32>::default();
        let mut reserved = HashMap::default();
        for (key, span) in sites {
            let occurrence = occurrences.entry(key).or_insert(0);
            let index = *occurrence;
            *occurrence = occurrence.saturating_add(1);
            let _previous = reserved.insert((key, span), index);
        }
        for (candidate, site) in self.candidates.iter_mut().zip(self.candidate_identity_sites) {
            candidate.identity_occurrence = reserved.get(&site).copied();
        }
        if self.defaults.resource_sources().complete_single_source(self.file.path.as_ref())
            && let Some(proofs) = &self.resource_callers
        {
            resource::callers::retain(self.file, &mut self.candidates, proofs);
        }
        self.candidates
    }

    /// Records an expression-shaped candidate if its mutator is selected.
    fn emit(&mut self, mutator: &'static str, span: Span, replacement: impl Into<CompactString>, replacement_index: u32) {
        self.emit_confident(mutator, span, replacement, replacement_index, Confidence::Proven);
    }

    fn emit_confident(
        &mut self,
        mutator: &'static str,
        span: Span,
        replacement: impl Into<CompactString>,
        replacement_index: u32,
        confidence: Confidence,
    ) {
        self.emit_shaped_with_confidence(mutator, span, replacement, replacement_index, Shape::Expr, confidence);
    }

    /// Records a candidate of a given shape if its mutator is selected.
    fn emit_shaped(
        &mut self,
        mutator: &'static str,
        span: Span,
        replacement: impl Into<CompactString>,
        replacement_index: u32,
        shape: Shape,
    ) {
        self.emit_shaped_with_confidence(mutator, span, replacement, replacement_index, shape, Confidence::Proven);
    }

    fn emit_shaped_with_confidence(
        &mut self,
        mutator: &'static str,
        span: Span,
        replacement: impl Into<CompactString>,
        replacement_index: u32,
        shape: Shape,
        confidence: Confidence,
    ) {
        if
        // #[gamma::skip(cond.always_false, reason = "emit_shaped_with_confidence immediately delegates to emit_at_conditionally, which repeats the identical wants(mutator) gate. parameter_shadows repeats its wants gate internally. The err_with body also emits through that same gate. Relaxing these prefilters cannot record an unselected or inert candidate or reserve its identity.", tag = "equivalent")]
        !self.wants(mutator) {
            return;
        }
        let included = self.confidence_is_selected(mutator, confidence);

        self.emit_at_conditionally(
            mutator,
            span.byte_range(),
            replacement,
            replacement_index,
            shape,
            confidence,
            included,
        );
    }

    fn confidence_is_selected(&self, mutator: &str, confidence: Confidence) -> bool {
        confidence != Confidence::Optimistic
            || !crate::ops::registry::optimistic_requires_explicit(mutator)
            || self.selection.includes_optimistic(mutator)
    }

    /// Records a candidate over an explicit byte range.
    ///
    /// Most sites come from a single syntax node and can use its span, but a site can also span
    /// several nodes — the elements of a `vec!` from the first to the last — with no one node
    /// covering exactly the text being replaced.
    fn emit_at(
        &mut self,
        mutator: &'static str,
        range: Range<usize>,
        replacement: impl Into<CompactString>,
        replacement_index: u32,
        shape: Shape,
        confidence: Confidence,
    ) {
        self.emit_at_conditionally(mutator, range, replacement, replacement_index, shape, confidence, true);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "candidate shape and confidence stay explicit while the admission flag preserves identity for filtered sites"
    )]
    fn emit_at_conditionally(
        &mut self,
        mutator: &'static str,
        range: Range<usize>,
        replacement: impl Into<CompactString>,
        replacement_index: u32,
        shape: Shape,
        confidence: Confidence,
        included: bool,
    ) {
        if !self.wants(mutator) {
            return;
        }

        // A range outside the file text means the node came from a macro expansion, where byte
        // offsets do not correspond to anything we can splice.
        if range.start >= range.end || range.end > self.file.text.len() {
            return;
        }

        let mut replacement = replacement.into();
        let ownership = self.ownership_lifts.get(&range).cloned();
        let consuming = self.consuming_sites.get(&range).cloned();
        // Leave attributes on the outer construct, outside the replacement's guard branches.
        let range = if let Some(content) = self.expression_contents.get(&range) {
            let prefix = self.file.slice(&(range.start..content.start));
            if replacement.starts_with(prefix) {
                replacement = CompactString::from(&replacement[prefix.len()..]);
            }
            content.clone()
        } else {
            range
        };
        let identity_span = range.clone();
        // Ownership alternatives must share their enclosing control-flow region, so that lift
        // takes precedence. Otherwise lift borrowed temporaries into their consumer to prevent
        // a branch-local temporary from supplying a borrow that escapes the guard.
        let (range, shape) = if let Some(region) = ownership {
            let region = self.expression_contents.get(&region).unwrap_or(&region).clone();
            replacement = format_compact!(
                "{}{}{}",
                self.file.slice(&(region.start..range.start)),
                replacement,
                self.file.slice(&(range.end..region.end))
            );
            (region, Shape::Block)
        } else if let Some(consuming) = consuming.filter(|_| matches!(shape, Shape::Expr | Shape::IterExpr)) {
            let consuming = self.expression_contents.get(&consuming).unwrap_or(&consuming).clone();
            let before = self.file.slice(&(consuming.start..range.start));
            let after = self.file.slice(&(range.end..consuming.end));
            replacement = format_compact!("{before}{replacement}{after}");
            (consuming, Shape::Expr)
        } else {
            (range, shape)
        };
        let shape = if self.statement_blocks.contains(&range) {
            match shape {
                Shape::Expr => Shape::Block,
                Shape::IterExpr => Shape::IterBlock,
                shape => shape,
            }
        } else {
            shape
        };

        // A mutant that reproduces the code it replaces cannot be caught by any test, because
        // there is nothing to catch. Reporting it would accuse the suite of a gap that does not
        // exist, and testing it would spend a whole build and test cycle to learn nothing.
        if is_noop(
            &replacement,
            self.file.text.get(range.clone()).unwrap_or_default(),
            shape,
            &self.declarations.paths,
            &self.defaulted,
        ) {
            return;
        }

        let identity_key = self.reserve_identity_occurrence(mutator, &range, identity_span.clone());
        if !included
            || self.const_guard_depth != 0
            ||
            // #[gamma::skip(iter.remove_rev, reason = "Each LoopProof::omits takes &self and evaluates an independent proof against immutable source/range/replacement inputs. The containing any asks only whether at least one proof omits the edit. Reversing this side-effect-free membership scan preserves its boolean.", tag = "equivalent")]
            self
                .loops
                .iter()
                .rev()
                .filter_map(|context| context.proof.as_ref())
                .any(|proof| proof.omits(&self.file.text, &range, &replacement))
        {
            return;
        }

        // Ordinary collection keeps the first mutator for an edit. Identity discovery retains
        // every name a narrower selection can emit while still deduplicating within each mutator.
        let span_key = (range.start, range.end);

        if self.seen.get(&span_key).is_some_and(|emitted| {
            emitted.iter().any(|&at| {
                (!self.retain_mutator_identities || self.candidates[at as usize].mutator == mutator)
                    && self.replacement_at(at) == replacement
            })
        }) {
            return;
        }

        let at = u32::try_from(self.candidates.len())
            .expect("a candidate vector cannot exceed u32::MAX entries before exhausting address space");

        self.candidates.push(Candidate {
            mutator,
            span: range,
            replacement,
            replacement_index,
            identity_occurrence: None,
            item_path: self.scope.last().map_or_else(|| Arc::clone(&self.outermost), Arc::clone),
            trait_impl: self.trait_impl.as_ref().map(Arc::clone),
            shape,
            confidence,
        });
        self.candidate_identity_sites.push((identity_key, identity_span));

        self.seen.entry(span_key).or_default().push(at);
    }

    fn reserve_identity_occurrence(&mut self, mutator: &'static str, range: &Range<usize>, identity_span: Range<usize>) -> u128 {
        let item_path = self.scope.last().map_or_else(|| self.outermost.as_ref(), AsRef::as_ref);
        let normalized = normalize_site_text(self.file.slice(range));
        let key = site_key(item_path, mutator, &normalized);
        // Distinct borrowed sites can lift into one consumer without becoming one logical mutation site.
        let site = (key, identity_span);

        // #[gamma::skip(literal.int_increment, reason = "finish consumes only identity_sites keys; the stored placeholder value is never read")]
        let _reserved = self.identity_sites.entry(site).or_insert(0);
        key
    }

    /// The replacement text of an already-emitted candidate, for the dedup scan.
    fn replacement_at(&self, at: u32) -> &str {
        self.candidates
            .get(at as usize)
            // #[gamma::skip(literal.str_to_xyzzy, reason = "an absent candidate has no replacement; callers compare this sentinel only with non-empty proposed replacements")]
            .map_or("", |candidate| candidate.replacement.as_str())
    }

    /// Returns whether a mutator would produce anything here.
    ///
    /// Checked before building any replacement text, so a tree scanned with a mutator switched off
    /// pays nothing for the text it would have spliced.
    fn wants(&self, mutator: &str) -> bool {
        self.inert_depth == 0 && self.selection.contains(mutator)
    }

    /// The source cutoff is a conservative per-loop cloning/work default shared with `LoopProof`.
    /// It is neither a Rust limit nor a measured cost threshold; larger loops retain candidates.
    fn resource_proof(&self, expression: &Expr) -> Option<resource::LoopProof> {
        let inline = self
            .current_imports()
            .get(types::LOCAL_MODULE)
            .and_then(Option::as_ref)
            .map_or(&[][..], Vec::as_slice);
        resource::LoopProof::new_cursor(
            expression,
            &self.file.ast,
            self.defaults.resource_sources(),
            self.file.path.as_ref(),
            inline,
        )
        .or_else(|| resource::LoopProof::new_retry(expression, &self.file.ast))
        .or_else(|| self.resource_legacy_proof(expression))
    }

    fn resource_legacy_proof(&self, expression: &Expr) -> Option<resource::LoopProof> {
        struct MethodCalls(bool);
        impl<'ast> Visit<'ast> for MethodCalls {
            fn visit_expr(&mut self, i: &'ast Expr) {
                self.0 |= matches!(i, Expr::MethodCall(_));
                // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "The visitor only ORs method presence into a boolean. Traversing descendants after finding one cannot change the final true result.")]
                if !self.0 {
                    visit::visit_expr(self, i);
                }
            }
        }
        let imports = self.scope_imports.get(&self.scope_path).unwrap_or(&self.root_imports);
        let inline = imports
            .get(types::LOCAL_MODULE)
            .and_then(Option::as_ref)
            .map_or(&[][..], Vec::as_slice);
        let modules_verified = self.defaults.resource_namespace_transparent(self.file.path.as_ref(), inline);
        if !self.resource_transparent || !self.local_calls.resource_scope_is_transparent(&self.scope_path, modules_verified) {
            return None;
        }
        let mut bindings = self
            .resource_iterators
            .iter()
            .map(|(name, kind)| (name.clone(), *kind))
            .collect::<HashMap<_, _>>();
        for (name, binding) in &self.binding_types {
            if !binding.resource_trusted {
                continue;
            }
            let Some(mut kind) = self.resource_binding(&binding.ty, &binding.scope) else {
                continue;
            };
            if kind == resource::Binding::Integer {
                kind = self
                    .types_with(&binding.imports)
                    .standard_type_name(&binding.ty)
                    .as_deref()
                    .and_then(resource::Primitive::named)
                    .map_or(kind, resource::Binding::Primitive);
            }
            let _prior = bindings.insert(name.clone(), kind);
        }
        for (name, field) in resource::projection_sites(expression) {
            let root =
            // #[gamma::skip(try.propagate_to_unwrap, reason = "str::split yields at least one component even for the empty string. A source-parsed Type::Path has at least one path segment. Neither Option can be None at these sites.", tag = "equivalent")]
            name.split('.').next()?;
            let Some(binding) = self.binding_types.get(root).filter(|binding| binding.resource_trusted) else {
                continue;
            };
            if !matches!(&*field.base, Expr::Path(path) if path.path.is_ident(root)) {
                continue;
            }
            let Some(ty) = self.calls.field(&binding.ty, &field.member, &binding.scope, &binding.imports) else {
                continue;
            };
            let Some(kind) = self.resource_binding(&ty, &self.scope_path) else {
                continue;
            };
            if matches!(
                kind,
                resource::Binding::Bool | resource::Binding::Integer | resource::Binding::String
            ) || matches!(
                kind,
                resource::Binding::Vec | resource::Binding::VecChar | resource::Binding::VecString
            ) && matches!(&binding.ty, Type::Reference(reference) if reference.mutability.is_none())
            {
                let _prior = bindings.insert(name, kind);
            }
        }
        self.resource_source_bindings(expression, &mut bindings);
        for name in resource::enclosing_pattern_shadows(&self.file.ast, &expression.extent().byte_range())? {
            let _shadowed = bindings.remove(&name);
        }
        let mut methods = MethodCalls(false);
        methods.visit_expr(expression);
        if (methods.0
            || bindings.values().any(|binding| {
                matches!(
                    binding,
                    resource::Binding::Vec
                        | resource::Binding::VecChar
                        | resource::Binding::VecString
                        | resource::Binding::String
                        | resource::Binding::StrReference
                        | resource::Binding::PeekableChars
                        | resource::Binding::PeekableCharIndices
                        | resource::Binding::Bytes
                )
            }))
            && !self.defaults.resource_sources().closed_methods_for(self.file.path.as_ref(), inline)
        {
            return None;
        }
        resource::LoopProof::new(expression, bindings, self.types().supports_char_api()).map(|proof| {
            proof
                .initializers(&self.file.ast)
                .resolved_helpers(self.resource_resolved_helpers(expression))
                .stable_calls(self.resource_stable_calls(expression))
                .grouping(&self.file.ast, self.defaults.resource_sources(), self.file.path.as_ref(), inline)
        })
    }

    fn resource_binding(&self, ty: &Type, scope: &ScopePath) -> Option<resource::Binding> {
        // Test headroom covers every block/root scope per available alias plus terminal lookups.
        // This progress assertion does not impose a production inference limit.
        #[cfg(test)]
        let mut remaining =
            (self.block_scopes.len() + 1) * (self.scope_aliases.values().map(HashMap::len).sum::<usize>() + self.aliases.len() + 2);
        self.resource_binding_with(ty, scope, &mut |_| {
            #[cfg(test)]
            {
                assert!(
                    remaining > 0,
                    "resource alias lookup must stop after exhausting its lexical scopes and aliases"
                );
                remaining -= 1;
            }
        })
    }

    /// Observes each eligible bare-name alias lookup, including recursive alias targets, so tests
    /// can check scope progress without replacing resource inference.
    fn resource_binding_with(&self, ty: &Type, scope: &ScopePath, on_scope: &mut impl FnMut(&ScopePath)) -> Option<resource::Binding> {
        let imports = self.scope_imports.get(scope).unwrap_or(&self.root_imports);
        let mut types = self.types_with(imports);
        types.aliases = None;
        if types.supports_str_reference(ty) {
            return Some(resource::Binding::StrReference);
        }
        if let Type::Reference(reference) = ty
            && reference.mutability.is_none()
            && let Type::Slice(slice) = &*reference.elem
            && types.supports_primitive_type(&slice.elem, "u8")
        {
            return Some(resource::Binding::Bytes);
        }
        if let Type::Reference(reference) = ty {
            let kind = self.resource_binding_with(&reference.elem, scope, on_scope)?;
            return match kind {
                resource::Binding::Vec | resource::Binding::VecChar | resource::Binding::VecString => Some(kind),
                resource::Binding::PeekableChars | resource::Binding::PeekableCharIndices if reference.mutability.is_some() => Some(kind),
                _ => None,
            };
        }
        let Type::Path(path) = ty else {
            return None;
        };
        let first =
        // #[gamma::skip(try.propagate_to_unwrap, reason = "A source-parsed Type::Path always has at least one segment, so this first() cannot fail.", tag = "equivalent")]
        path.path.segments.first()?.ident.to_string();
        if path.path.leading_colon.is_none() && (self.generics.contains(&first) || self.defaulted.contains(&first)) {
            return None;
        }
        if path.qself.is_none() && path.path.segments.len() == 1 && !imports.contains_key(&first) {
            on_scope(scope);
            // Published scope maps already inherit block aliases and expand or poison cycles.
            if let Some(alias) = self.scope_aliases.get(scope).and_then(|aliases| aliases.get(&first)) {
                let alias = alias.as_ref()?;
                if !alias.parameters.is_empty() || !lifetime_only_arguments(&path.path.segments[0].arguments) {
                    return None;
                }
                return self.resource_binding_with(&alias.target, scope, on_scope);
            }
        }
        if
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Every accepting branch below independently proves the genuine primitive, collection, string, or Peekable API, including its unshadowed root.")]
        !types.standard_constructor_root(ty) {
            return None;
        }
        if types.supports_peekable_chars(ty) {
            Some(resource::Binding::PeekableChars)
        } else if types.supports_peekable_char_indices(ty) {
            Some(resource::Binding::PeekableCharIndices)
        } else if types.supports_primitive_kind(ty, Kind::Bool) {
            Some(resource::Binding::Bool)
        } else if types.supports_primitive_kind(ty, Kind::Signed) || types.supports_primitive_kind(ty, Kind::Unsigned) {
            Some(resource::Binding::Integer)
        } else if types.supports_primitive_kind(ty, Kind::Float) {
            Some(
                types
                    .standard_type_name(ty)
                    .as_deref()
                    .and_then(resource::Primitive::named)
                    .map_or(resource::Binding::Integer, resource::Binding::Primitive),
            )
        } else if types.supports_collection_api(ty) && types.standard_type_name(ty).as_deref() == Some("Vec") {
            let characters = matches!(ty, Type::Path(path)
                if path.path.segments.last().is_some_and(|segment| matches!(&segment.arguments,
                    PathArguments::AngleBracketed(arguments) if matches!(arguments.args.first(),
                        Some(syn::GenericArgument::Type(element)) if types.supports_primitive_type(element, "char")))));
            let strings = matches!(ty, Type::Path(path)
                if path.path.segments.last().is_some_and(|segment| matches!(&segment.arguments,
                    PathArguments::AngleBracketed(arguments) if matches!(arguments.args.first(),
                        Some(syn::GenericArgument::Type(element)) if types.supports_string_api(element)))));
            Some(if characters {
                resource::Binding::VecChar
            } else if strings {
                resource::Binding::VecString
            } else {
                resource::Binding::Vec
            })
        } else if types.supports_collection_api(ty) && resource::bool_cache_type(ty) {
            Some(resource::Binding::BoolCache)
        } else if types.supports_empty_default_constructor(ty) && types.supports_string_api(ty) {
            Some(resource::Binding::String)
        } else {
            None
        }
    }

    fn resource_iterator_initializer(&self, expression: &Expr) -> bool {
        self.resource_iterator_initializer_named(expression, "chars")
    }

    fn resource_initializer_kind(&self, expression: &Expr) -> Option<resource::Binding> {
        if let Expr::MethodCall(bytes) = expression
            && bytes.attrs.is_empty()
            && bytes.method == "as_bytes"
            && bytes.args.is_empty()
            && bytes.turbofish.is_none()
            && let Some(ty) = self.inferred_expression_type(&bytes.receiver)
            && (self.types().supports_str_reference(&ty)
                || matches!(&ty, Type::Reference(reference) if self.types().supports_string_api(&reference.elem))
                || self.types().supports_string_api(&ty))
        {
            return Some(resource::Binding::Bytes);
        }
        if self.resource_iterator_initializer(expression) {
            Some(resource::Binding::PeekableChars)
        } else if self.resource_iterator_initializer_named(expression, "char_indices") {
            Some(resource::Binding::PeekableCharIndices)
        } else {
            None
        }
    }

    fn resource_iterator_initializer_named(&self, expression: &Expr, iterator: &str) -> bool {
        let Expr::MethodCall(peekable) = expression else {
            return false;
        };
        if !peekable.attrs.is_empty() || peekable.turbofish.is_some() || !peekable.args.is_empty() || peekable.method != "peekable" {
            return false;
        }
        let Expr::MethodCall(chars) = &*peekable.receiver else {
            return false;
        };
        if !chars.attrs.is_empty() || chars.turbofish.is_some() || !chars.args.is_empty() || chars.method != iterator {
            return false;
        }
        let Expr::Path(source) = &*chars.receiver else {
            return false;
        };
        if
        // #[gamma::skip(logical.or_remove_right, reason = "These sites independently require Path::get_ident/is_ident after the qself guard. On parsed syn paths, <Owner>::Name has a leading_colon, so get_ident/is_ident rejects it independently; <Owner as Trait>::Name contains at least two segments and is also rejected independently. The prior simple qualified-name negative assertions therefore never distinguished this guard. The proof is for parsed production inputs, not artificially inconsistent manually constructed paths.", tag = "equivalent")]
        !source.attrs.is_empty() || source.qself.is_some() {
            return false;
        }
        let Some(name) = source.path.get_ident() else {
            return false;
        };
        let Some(binding) = self.binding_types.get(&name.to_string()).filter(|binding| binding.resource_trusted) else {
            return false;
        };
        self.resource_binding(&binding.ty, &binding.scope) == Some(resource::Binding::StrReference)
    }

    fn resource_option_loop(&self, condition: &Expr) -> bool {
        let Expr::Let(condition) = condition else { return false };
        let Expr::MethodCall(call) = &*condition.expr else { return false };
        if !condition.attrs.is_empty() || !call.attrs.is_empty() || call.turbofish.is_some() {
            return false;
        }

        let Expr::Path(receiver) = &*call.receiver else { return false };
        let Some(name) = receiver
            .path
            .get_ident()
            .filter(|_| receiver.qself.is_none())
            .map(ToString::to_string)
        else {
            return false;
        };
        let kind = self.resource_iterators.get(&name).copied().or_else(|| {
            let binding = self.binding_types.get(&name).filter(|binding| binding.resource_trusted)?;
            self.resource_binding(&binding.ty, &binding.scope)
        });
        matches!(
            (kind, call.method.to_string().as_str(), call.args.len()),
            (
                Some(resource::Binding::PeekableChars | resource::Binding::PeekableCharIndices),
                "peek",
                0
            ) | (Some(resource::Binding::StrReference | resource::Binding::String), "find", 1)
        ) && matches!(&*condition.pat, Pat::TupleStruct(pattern) if pattern.attrs.is_empty() && pattern.qself.is_none() && pattern.path.is_ident("Some") && pattern.elems.len()==1)
    }

    fn resource_attributes(&self, attributes: &[syn::Attribute]) -> bool {
        let imports = self.current_imports();
        let inline = imports
            .get(types::LOCAL_MODULE)
            .and_then(Option::as_ref)
            .map_or(&[][..], Vec::as_slice);
        self.defaults
            .resource_sources()
            .declaration_attributes_for(self.file.path.as_ref(), inline, attributes)
    }

    /// Returns the source text a span covers, or an empty string if the span is not in the file.
    ///
    /// Borrowed from the file rather than the collector, so a caller can hold the result across a
    /// mutating call and no copy is made for a span that turns out not to be wanted.
    fn text_of(&self, span: Span) -> &'a str {
        // #[gamma::skip(literal.str_to_xyzzy, reason = "an out-of-file span has no spliceable source text, and invented text would create a candidate with no valid site")]
        self.file.text.get(span.byte_range()).unwrap_or("")
    }

    /// Returns the negation of the expression a span covers.
    ///
    /// The parentheses are not optional. `!` binds tighter than every binary operator, so negating
    /// `a == b` without them yields `!a == b`, which is a different expression and usually does
    /// not even type-check.
    fn negation_of(&self, span: Span) -> CompactString {
        let whole = span.byte_range();
        let range = self.expression_contents.get(&whole).unwrap_or(&whole);
        format_compact!("!({})", self.file.slice(range))
    }

    /// Runs a closure with a name pushed onto the scope stack.
    fn scoped<T>(&mut self, name: impl Display, body: impl FnOnce(&mut Self) -> T) -> T {
        let path = self
            .scope
            .last()
            .map_or_else(|| name.to_string(), |parent| format!("{parent}::{name}"));

        self.scope.push(Arc::from(path));

        let result = body(self);
        let _ = self.scope.pop();

        result
    }

    /// Returns the stable scope name of one inherent or trait implementation.
    ///
    /// The self type is read from its own source span and compacted rather than reduced to a bare
    /// name: a name-only identity conflates `a::S`, `b::S`, `S<u8>`, `S<u16>`, `S`, and `&S`, so
    /// same-named methods on differently qualified, instantiated, or referenced self types would
    /// share an item path and fall back to source-order occurrence to tell their mutants apart —
    /// which reordering the impl blocks would then silently reassign. Reading the exact source span
    /// keeps qualification, generic arguments, and reference syntax intact, the same way the trait
    /// path just below is read.
    fn impl_scope(&self, node: &ItemImpl) -> String {
        let self_type = compact_path(self.text_of(node.self_ty.extent()));
        // #[gamma::skip(cond.always_false, reason = "a parsed self type always contains a non-trivia token; this fallback is only defensive for an unmapped expansion")]
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "The fallback string is unreachable for a parsed self type, which contains a source token; Collector does not traverse unmapped expansions.")]
        let self_type = if self_type.is_empty() { "_".to_owned() } else { self_type };

        let Some((trait_path, _for)) = &node.trait_ else {
            return self_type;
        };

        let trait_path = compact_path(self.text_of(trait_path.extent()));

        // #[gamma::skip(cond.always_false, reason = "a parsed trait path always has a non-trivia token; an empty path can only be an unmapped expansion")]
        if trait_path.is_empty() {
            return
            // #[gamma::skip(return_value.default, reason = "The changed impl_scope return is reached only if the compacted parsed trait path is empty. A source-written trait path necessarily contains an identifier, and Collector does not descend into unmapped macro expansions. This defensive fallback is unreachable.", tag = "equivalent")]
            self_type;
        }

        format!("<{self_type} as {trait_path}>")
    }

    /// Emits the function-value mutants for a function with the given signature and body.
    ///
    /// The bluntest question that can be asked of a test suite: replacing a whole function body
    /// with a plausible constant asks whether the suite looks at the answer at all.
    ///
    /// The attributes are read as well as the signature, because a site may state the expression to
    /// substitute rather than leave it to be guessed from the return type. See [`stated_range`].
    fn function(&mut self, attrs: &[Attribute], sig: &Signature, body: &Block) {
        // The whole body of a `const fn` is a const context, so nothing in it can call the guard
        // predicate. `visit_const_fn` keeps the subtree inert; this only guards the body value.
        if sig.constness.is_some() {
            return;
        }

        // An empty body already produces the unit value, so replacing it with one changes nothing.
        // A mutant that cannot alter behavior can never be caught, and reporting it as a survivor
        // would be an accusation against the test suite for something no test could detect.
        if body.stmts.is_empty() {
            return;
        }

        if
        // #[gamma::skip(cond.always_true, reason = "emit_shaped_with_confidence immediately delegates to emit_at_conditionally, which repeats the identical wants(mutator) gate. parameter_shadows repeats its wants gate internally. The err_with body also emits through that same gate. Relaxing these prefilters cannot record an unselected or inert candidate or reserve its identity.", tag = "equivalent")]
        self.wants("parameter.default_shadow") {
            self.parameter_shadows(attrs, sig, body);
        }

        let span = body.extent();

        // Read before anything is emitted, because it decides whether the guessed values below are
        // offered at all. `None` covers both "nothing was stated" and "what was stated cannot be
        // read", and the second is already on its way to stopping the run — see `stated::check`.
        //
        // A stated value the run will not emit is no reason to withhold the guesses. The attribute
        // may change what a site substitutes; it may never take the site's only `fn_value` mutant
        // away, and a selection naming a sibling mutator but not `fn_value.stated` would otherwise
        // do exactly that — silently, since a site that emits nothing is a site nothing reports.
        let stated = stated_range(attrs).filter(|_range| self.wants("fn_value.stated"));

        // A method's own type parameters join the ones its `impl` block declares; both are in
        // scope in the signature being read here.
        let mut abstracts = self.generics.clone();

        abstracts.extend(undefaulted_parameters(&sig.generics, &self.declarations.paths));

        let types = Types {
            abstracts: &abstracts,
            defaulted: &self.defaulted,
            imports: self.current_imports(),
            defaults: self.defaults,
            aliases: Some(self.current_aliases()),
            self_type: self.impl_self_type.as_ref(),
            self_associated: Some(&self.impl_self_associated),
        };
        let values = return_values(&sig.output, &types);

        // `Default::default()` inside `impl Default` is a call to this very function, so the
        // mutant is unbounded recursion rather than a different answer. It cannot be killed by a
        // test noticing a wrong value, only by the stack running out, which costs a full timeout
        // to reach and reports the slowest verdict there is for the least information.
        let recursive = self.in_default_impl && sig.ident == "default";

        // An `impl Iterator` return needs both arms of the guard wrapped so they share a type,
        // which is a different splice from every other return. See `Shape::IterBlock`.
        let shape = iterator_body_shape(return_type(&sig.output), &types).unwrap_or(Shape::Block);
        let original_ordering = self.constant_ordering_return(sig, body, &types);
        let original_default_control_flow = self.constant_default_control_flow_return(sig, body, &types);

        // The value a function ends on is the one its caller reasons about, so it is one of the
        // positions where being wrong by one is a real fault rather than a compile error — but
        // only when the value is a number, which the signature already says.
        if is_numeric_return(&sig.output)
            && let Some(Stmt::Expr(trailing, None)) = active_statements(body, self.cfg).next_back()
            && !matches!(trailing, Expr::Lit(ExprLit { lit: Lit::Int(_), .. }))
        {
            let floating = matches!(&sig.output, ReturnType::Type(_, ty) if resolve_type(ty) == Kind::Float);
            self.perturb_with_confidence(trailing, floating, Confidence::Proven);
        }

        let value_count = values.len();

        for (index, (mutator, value, confidence)) in values.into_iter().enumerate() {
            // #[gamma::skip(expr.decrement, reason = "the fallback is reachable only after more than u32::MAX vector entries, which cannot fit in addressable memory")]
            let index = u32::try_from(index).unwrap_or(u32::MAX);

            if recursive && mutator == "fn_value.default" {
                // #[gamma::skip(loop.continue_to_break, reason = "values_for produces fn_value.default only in a singleton fallback/default vector. Wrapper/Cow forwarding preserves that singleton; Option/Result/iterator/tuple composition renames nested default entries. Thus skipping a recursive fn_value.default is also skipping the last/only entry, and break leaves the same emitted values.", tag = "equivalent")]
                continue;
            }
            if matches!(
                (mutator, original_ordering.as_deref()),
                ("fn_value.less", Some("Less")) | ("fn_value.equal", Some("Equal")) | ("fn_value.greater", Some("Greater"))
            ) || matches!(
                (mutator, original_default_control_flow.as_deref()),
                ("fn_value.break_default", Some("Break")) | ("fn_value.continue_default", Some("Continue"))
            ) {
                continue;
            }

            // A site that states its own value has answered the question these guesses exist to
            // guess at, so the stated expression is emitted in their place rather than beside them.
            // Offering both would ask the same question twice at one site, and the second answer
            // would be the one the author had already said was wrong.
            if stated.is_some() {
                // #[gamma::skip(loop.continue_to_break, reason = "stated is fixed before the loop. When Some, every ordinary value is skipped; breaking on the first entry skips the same entire vector. The stated replacement is emitted once after the loop in both versions.", tag = "equivalent")]
                continue;
            }

            let value_shape = if
            // #[gamma::skip(logical.and_remove_left, reason = "The possible shapes are Block, IterBlock and IterWrappedBlock. Applying the absent fallback to Block keeps Block. IterBlock comes from an iterator result, whose generated values are core::iter::empty()/once(...) and never absent None/Err forms. Wrapped iterator shapes already take the original absent-value branch.", tag = "equivalent")]
            matches!(shape, Shape::IterWrappedBlock { .. }) && absent_iterator_value(&value) {
                Shape::Block
            } else {
                shape
            };
            self.emit_shaped_with_confidence(mutator, span, value, index, value_shape, confidence);
        }

        // Emitted at its own mutator name rather than under whichever guess it displaced, so that
        // its identity is its own: a verdict cached against a guess that could not compile must not
        // be inherited by the expression written to replace it, which is the whole reason the
        // attribute was reached for.
        if let Some(range) = stated {
            let expression = self.file.text.get(range).unwrap_or_default();
            self.emit_shaped_with_confidence("fn_value.stated", span, expression, 0, shape, Confidence::Explicit);
        }

        // Caller-supplied error values, which reach the error types `Err(Default::default())`
        // cannot. Their indices continue the static list's so that adding one does not renumber
        // the mutants already generated at this site.
        if
        // #[gamma::skip(logical.and_remove_right, reason = "emit_shaped_with_confidence immediately delegates to emit_at_conditionally, which repeats the identical wants(mutator) gate. parameter_shadows repeats its wants gate internally. The err_with body also emits through that same gate. Relaxing these prefilters cannot record an unselected or inert candidate or reserve its identity.", tag = "equivalent")]
        returns_result(&sig.output) && self.wants("fn_value.err_with") {
            for (offset, error) in self.errors.iter().enumerate() {
                let index = saturating_ordinal(value_count.saturating_add(offset));
                let replacement = format_compact!("Err({error})");

                self.emit_shaped_with_confidence("fn_value.err_with", span, replacement, index, Shape::Block, Confidence::Explicit);
            }
        }
    }

    /// Emits the statement-deletion mutants for one statement.
    ///
    /// Only statements whose value is discarded are eligible. Deleting a `let` would leave every
    /// later use of the binding unresolved, which is a compile error rather than a mutant, and
    /// deleting a block's trailing expression would change the block's type.
    fn statement(&mut self, statement: &Stmt) {
        let Stmt::Expr(expression, Some(_)) = statement else {
            return;
        };

        if self.undeletable_statements.contains(&statement.extent().byte_range()) {
            return;
        }
        if !self.admit_ownership_edit(statement.extent().byte_range(), &expression.extent().byte_range(), false) {
            return;
        }

        let mutator = match expression {
            // A call whose result is thrown away is being run for its effect, which is exactly the
            // thing a test that only checks return values will not notice going missing.
            Expr::Call(call) if callee_name(&call.func).as_deref() == Some("drop") => return,
            Expr::Call(_) | Expr::MethodCall(_) => in_place_reorder(expression).unwrap_or("stmt.delete_call"),
            Expr::Assign(assign) if self.initializes_deferred(&assign.left) => return,
            Expr::Assign(_) => "stmt.delete_assign",
            Expr::Binary(binary) if is_assign_op(&binary.op) => "stmt.delete_assign",

            // A `break` carrying a value decides the type of the loop it leaves, so deleting it
            // can change that type rather than the program's behaviour.
            Expr::Break(brk) if brk.expr.is_none() => "loop.delete_break",
            Expr::Continue(_) => "loop.delete_continue",

            _ => return,
        };

        self.emit_shaped(mutator, statement.extent(), "", 0, Shape::Stmt);
    }

    /// Returns whether the target of an assignment is a binding that was declared without a value.
    ///
    /// Only a bare name can be the thing that first gives a deferred `let` its value; assigning
    /// through a field, an index or a dereference presupposes that the binding already holds one.
    fn initializes_deferred(&self, target: &Expr) -> bool {
        let Expr::Path(path) = target else {
            return false;
        };

        path.path
            .get_ident()
            .is_some_and(|ident| self.deferred.contains(&ident.to_string()))
    }

    /// Finds positive move-sensitive evidence for a place; unknown types are not classified.
    ///
    /// Source field types take precedence over expression inference. Mutable references require
    /// separate treatment because a known reborrow need not move the reference itself.
    /// The shallow recursion allowance is a conservative traversal default, not a `Copy` depth rule
    /// or a measured stack limit; deeper fields simply supply no move-sensitive evidence.
    fn noncopy_place(&self, place: &Expr) -> bool {
        if let Some(method) = self.numeric_evidence.receiver_moves.get(&place.extent().byte_range())
            && !self.ownership_receiver_consumes(place, method)
        {
            return false;
        }
        if let Some(noncopy) = self.ownership_known_place(place) {
            return noncopy;
        }
        self.ownership_type(place)
            .cloned()
            .or_else(|| self.inferred_expression_type(place))
            .is_some_and(|ty| {
                if let Type::Reference(reference) = values::strip(self.types().resolve_alias(&ty)) {
                    return reference.mutability.is_some() && !self.numeric_evidence.reborrowable.contains(&place.extent().byte_range());
                }
                self.noncopy_type(&ty, 8)
            })
    }

    /// Recognizes move-sensitive library types and source fields within a bounded traversal.
    ///
    /// This is not a complete `Copy` classifier: false also means unsupported or exhausted evidence.
    fn noncopy_type(&self, ty: &Type, remaining: usize) -> bool {
        self.ownership_noncopy_type(ty, remaining, &self.scope_path, self.current_imports())
    }

    /// Recovers declared place and field types without trusting shadowed nominal field layouts.
    fn ownership_type(&self, expression: &Expr) -> Option<&Type> {
        match expression {
            Expr::Paren(paren) => self.ownership_type(&paren.expr),
            Expr::Group(group) => self.ownership_type(&group.expr),
            Expr::Field(field) => {
                let ty = self.ownership_type(&field.base)?;
                match (values::strip(ty), &field.member) {
                    (Type::Tuple(tuple), Member::Unnamed(index)) => tuple.elems.iter().nth(index.index as usize),
                    (Type::Path(path), member) => {
                        let name = path.path.get_ident()?.to_string();
                        if self.generics.contains(&name)
                            || self.current_imports().contains_key(&name)
                            || self.current_imports().contains_key("*")
                        {
                            return None;
                        }
                        let member = match member {
                            Member::Named(name) => name.to_string(),
                            Member::Unnamed(index) => index.index.to_string(),
                        };
                        self.numeric_evidence.structures.get(&name)?.as_ref()?.get(&member)
                    }
                    _ => None,
                }
            }
            _ => self.type_of_place(expression),
        }
    }

    /// Rejects edits known to invalidate moves, or records a shared region for legal alternatives.
    ///
    /// Restored bindings and exits need region lifting so the selected alternative, rather than
    /// an inner guard branch, owns the surrounding control flow. Unknown types do not reject edits.
    fn admit_ownership_edit(&mut self, edit: Range<usize>, span: &Range<usize>, transition: bool) -> bool {
        let invalid = if transition {
            &self.numeric_evidence.invalid_transitions
        } else {
            &self.numeric_evidence.invalid_ownership
        };
        if invalid.get(span).is_some_and(|places| {
            places.iter().any(|place| {
                self.noncopy_place(place)
                    && (transition
                        || self
                            .numeric_evidence
                            .ownership_continuations
                            .get(span)
                            .and_then(|checks| checks.get(&place.extent().byte_range()))
                            .is_none_or(|continuation| continuation.iter().all(|expression| self.ownership_falls_through(expression, 64))))
            })
        }) {
            return false;
        }
        let owning = self
            .numeric_evidence
            .reinitializations
            .get(span)
            .into_iter()
            .chain(self.numeric_evidence.exits.get(span))
            .flatten()
            .any(|place| self.noncopy_place(place));
        if owning && let Some(region) = self.numeric_evidence.ownership_regions.get(span) {
            let _prior = self.ownership_lifts.insert(edit, region.clone());
        }
        true
    }

    /// Emits the guard mutants for one boolean condition.
    ///
    /// Shared by `if`, `while` and match arms, which ask the same question in three syntaxes and
    /// should not answer it three different ways.
    fn condition(&mut self, negate: &'static str, always_true: &'static str, always_false: &'static str, cond: &Expr) {
        // A condition that binds a pattern cannot be negated or replaced by a boolean. In a let
        // chain the binding may sit anywhere in the `&&` spine, not just at the top.
        if binds_a_pattern(cond) {
            return;
        }

        let span = cond.extent();

        // `emit` repeats the selection check, so forcing this prefilter true cannot emit an
        // unselected mutant.
        // #[gamma::skip(cond.always_true, reason = "emit rechecks the same mutator selection before recording a candidate")]
        if self.wants(negate) {
            let negated = self.negation_of(span);

            self.emit(negate, span, negated, 0);
        }

        // A condition that is already the literal it would be replaced by yields a mutant that
        // compiles to the original program, so it can never be caught and would be scored as a
        // survivor forever.
        let literal = boolean_literal(cond);

        if literal != Some(true) {
            self.emit(always_true, span, "true", 1);
        }

        if literal != Some(false) {
            self.emit(always_false, span, "false", 2);
        }
    }

    /// Emits the mutants for the arms of one `match`.
    ///
    /// Two unrelated families meet here. An arm with a guard is a condition like any other and is
    /// mutated as one. An arm without a guard can instead be made to stop matching, but only when
    /// a later wildcard is there to receive what falls through — the compiler does not count a
    /// guarded arm towards exhaustiveness, so adding a guard to the last arm that can match a
    /// value turns the mutant into a compile error rather than a question about the tests.
    fn match_arms(&mut self, node: &ExprMatch) {
        // The first catch-all, and only an unguarded one that is actually compiled: a guarded `_`
        // catches nothing in particular and leaves the match relying on the arms above it, and one
        // behind a predicate that does not hold is not in the program at all, so relying on it
        // would produce a mutant whose match is no longer exhaustive. Suppression is deliberately
        // not consulted — a suppressed arm is still compiled and still keeps the match exhaustive.
        let wildcards = node
            .arms
            .iter()
            .enumerate()
            .filter(|(_, arm)| {
                // #[gamma::skip(logical.and_remove_left, reason = "is_catch_all accepts only Wild, a binding-case Ident without subpattern, or parentheses around those forms. It returns false for Pat::Guard. Removing the separate negative Pat::Guard conjunct therefore cannot admit any additional catch-all arm.", tag = "equivalent")]
                !matches!(&arm.pat, Pat::Guard(_)) && is_catch_all(&arm.pat)
            })
            .collect::<Vec<_>>();

        for (index, arm) in node.arms.iter().enumerate() {
            if self.skipped(&arm.attrs) {
                continue;
            }

            if let Pat::Guard(guarded) = &arm.pat {
                self.condition(
                    "match_guard.negate",
                    "match_guard.always_true",
                    "match_guard.always_false",
                    &guarded.guard,
                );

                // An arm that already has a guard is disabled by forcing that guard false, which
                // `match_guard.always_false` above already offers. Emitting a second mutant that
                // does the same thing would pay twice for one question.
                continue;
            }

            if wildcards
                .iter()
                .find(|(_, fallback)| self.cfg.guaranteed_when(&fallback.attrs, &arm.attrs))
                .is_some_and(|(at, _)| index < *at)
            {
                self.emit_shaped("match_arm.never_matches", arm.pat.extent(), "", 0, Shape::Arm);
            }
        }
    }

    /// Emits the field-omission mutants for one struct literal.
    ///
    /// Only a literal with a base expression is eligible, because the base is what keeps the
    /// result well formed once a field is taken out. Each mutant asks whether any test can tell
    /// the written value from the one the base would have supplied — which, for a field that is
    /// being set to its default anyway, nothing can.
    fn struct_fields(&mut self, node: &ExprStruct) {
        // Every candidate below goes through `emit_at`, which repeats this selection check.
        // #[gamma::skip(cond.always_false, reason = "emit_at rejects every unselected field candidate independently")]
        if !self.wants("struct_field.omit") {
            return;
        }

        // The `..` token rather than the expression after it, since the field being removed runs
        // up to the token and the whitespace between them belongs to neither.
        let Some(rest) = node.dot2_token.as_ref().map(syn::spanned::Spanned::span) else {
            return;
        };

        let whole = node.extent().byte_range();

        if
        // #[gamma::skip(logical.or_remove_left, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]

        // #[gamma::skip(relational.ge_to_gt, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]
        whole.start >= whole.end ||
        // #[gamma::skip(relational.gt_to_ge, reason = "A parser-produced ExprStruct belongs inside an item and necessarily precedes its semicolon or enclosing delimiter. Its span therefore ends strictly before SourceFile.text.len(). The newly rejected equality boundary cannot occur for the collector's actual file-AST producer.", tag = "equivalent")]
        whole.end > self.file.text.len()
        {
            return;
        }

        let next_starts = node
            .fields
            .iter()
            .skip(1)
            .map(|next| next.extent().byte_range().start)
            .chain(core::iter::once(rest.byte_range().start));

        for ((index, field), to) in node.fields.iter().enumerate().zip(next_starts) {
            // A field behind a predicate that does not hold is not in the compiled literal, so
            // omitting it changes nothing that could be observed.
            if self.skipped(&field.attrs) {
                continue;
            }

            let from = field.extent().byte_range().start;

            // Everything between the two is the field, its comma and the space after it.
            if
            // #[gamma::skip(logical.or_remove_right, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]

            // #[gamma::skip(logical.or_remove_right, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]

            // #[gamma::skip(relational.lt_to_le, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]
            from < whole.start ||
            // #[gamma::skip(relational.gt_to_ge, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]
            to > whole.end ||
            // #[gamma::skip(relational.ge_to_gt, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]
            from >= to
            {
                // #[gamma::skip(loop.continue_to_break, reason = "struct_fields receives parser-produced ExprStruct spans from the same SourceFile. A path plus braces makes the whole span nonempty. Each field starts strictly after the opening path/brace, and its next field or .. token starts strictly later but before the closing brace. Hence the removed/strictness-adjusted invalid-span tests are always false, including inclusive comparisons at whole boundaries; their continue is unreachable.", tag = "equivalent")]
                continue;
            }

            let head = self
                .file
                .text
                .get(whole.start..from)
                .expect("field bounds were checked above and parser spans are UTF-8 boundaries");
            let tail = self
                .file
                .text
                .get(to..whole.end)
                .expect("field bounds were checked above and parser spans are UTF-8 boundaries");

            let replacement = format_compact!("{head}{tail}");
            let ordinal = saturating_ordinal(index);

            self.emit_shaped("struct_field.omit", node.extent(), replacement, ordinal, Shape::Expr);
        }
    }

    /// Offers a mutant for each element of a `vec!` literal, with that element removed.
    ///
    /// The removal sweeps up the separating comma along with the element, so the list that is left
    /// is still well formed wherever the element sat in it.
    fn omit_elements(&mut self, node: &Macro, elements: &Punctuated<Expr, Comma>) {
        let spans: Vec<_> = elements.iter().map(|element| element.extent().byte_range()).collect();

        let (Some(first), Some(last)) = (spans.first(), spans.last()) else {
            return;
        };

        // The site has to be the whole `vec![..]`, not just the elements inside it. A guarded
        // mutant is one arm of an `if`, and `1, 2` is a list rather than an expression, so
        // narrowing the site to the element range would emit code that does not parse at all.
        let whole = node.extent().byte_range();
        let items = first.start..last.end;

        let (Some(text), Some(head), Some(tail)) = (
            self.file.text.get(items.clone()),
            self.file.text.get(whole.start..items.start),
            self.file.text.get(items.end..whole.end),
        ) else {
            return;
        };

        let (text, head, tail) = (text.to_owned(), head.to_owned(), tail.to_owned());

        for (index, span) in spans.iter().enumerate() {
            // Everything up to this element, and everything from the next one on. For the final
            // element there is no next, so the cut runs to the end and takes the preceding comma
            // with it.
            let (from, to) = spans.get(index.saturating_add(1)).map_or_else(
                || {
                    (
                        spans.get(index.wrapping_sub(1)).map_or(span.start, |previous| previous.end),
                        items.end,
                    )
                },
                |next| (span.start, next.start),
            );

            with_source_slices(
                &text,
                [0..from.saturating_sub(items.start), to.saturating_sub(items.start)..text.len()],
                |before, after| {
                    let replacement = format_compact!("{head}{before}{after}{tail}");
                    let ordinal = saturating_ordinal(index);

                    self.emit_at(
                        "collection.omit_element",
                        whole.clone(),
                        replacement,
                        ordinal,
                        Shape::Expr,
                        Confidence::Proven,
                    );
                },
            );
        }
    }

    /// Reverses a literal element list while preserving its delimiters and every element.
    fn reverse_elements(&mut self, mutator: &'static str, whole: Range<usize>, elements: &Punctuated<Expr, Comma>) {
        // Guard instrumentation changes temporary lifetime extension, so reversing an array that
        // contains a borrowed temporary slice could turn compiling source into a build failure.
        if (
            // #[gamma::skip(logical.or_remove_left, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
            !self.wants(mutator)
                || elements.len() <
            // #[gamma::skip(literal.int_decrement, reason = "Admitting a singleton into reverse_elements reconstructs identical text: the same head, sole element and tail. emit_at_conditionally rejects that exact-text no-op before reserving identity, checking loop proofs or recording a candidate.", tag = "equivalent")]
            2
        ) || mutator == "collection.reverse_array"
            && elements
                .iter()
                .any(|element| self.text_of(element.extent()).contains(".as_slice()"))
        {
            return;
        }

        if self.invalid_ownership_reversal(elements) {
            return;
        }
        let spans: Vec<_> = elements.iter().map(|element| element.extent().byte_range()).collect();
        let first = spans.first().expect("the length check guarantees a first element");
        let last = spans.last().expect("the length check guarantees a last element");
        let head = self
            .file
            .text
            .get(whole.start..first.start)
            .expect("parsed elements are inside the enclosing source range");
        let tail = self
            .file
            .text
            .get(last.end..whole.end)
            .expect("parsed elements are inside the enclosing source range");
        let values = spans
            .iter()
            .rev()
            .filter_map(|span| self.file.text.get(span.clone()))
            .collect::<Vec<_>>()
            .join(", ");

        self.emit_at(
            mutator,
            whole,
            format_compact!("{head}{values}{tail}"),
            0,
            Shape::Expr,
            Confidence::Proven,
        );
    }

    /// Offers the curated same-shape renames of a standard-library method.
    ///
    /// The whole call expression is the site, not the method name, because a mutant is spliced in
    /// as `if guard { .. } else { .. }` and an `if` is not a legal method name. Rewriting the name
    /// inside a copy of the call's own text keeps any turbofish and every argument exactly as
    /// written, which reconstructing the call from its parts would not.
    fn rename_method(&mut self, node: &ExprMethodCall, method: &str, receiver: Option<&Type>) {
        let Some(swaps) = method_renames(method, node.args.len()) else {
            return;
        };

        let whole = node.extent().byte_range();
        let name = node.method.span().byte_range();

        // A method call whose receiver spans a macro expansion can put the name outside the call,
        // in which case there is nothing meaningful to splice.
        if
        // #[gamma::skip(cond.always_false, logical.or_remove_left, logical.or_remove_right, logical.or_to_and, reason = "A parsed method identifier lies strictly inside its ExprMethodCall span: receiver and dot precede it, and argument parentheses follow it. Thus neither out-of-whole comparison can hold, even after changing the comparisons to inclusive ones. Removing or combining these defensive bounds tests changes no parser-produced method rewrite.", tag = "equivalent")]

        // #[gamma::skip(relational.lt_to_le, reason = "A parsed method identifier lies strictly inside its ExprMethodCall span: receiver and dot precede it, and argument parentheses follow it. Thus neither out-of-whole comparison can hold, even after changing the comparisons to inclusive ones. Removing or combining these defensive bounds tests changes no parser-produced method rewrite.", tag = "equivalent")]
        name.start < whole.start ||
        // #[gamma::skip(relational.gt_to_ge, reason = "A parsed method identifier lies strictly inside its ExprMethodCall span: receiver and dot precede it, and argument parentheses follow it. Thus neither out-of-whole comparison can hold, even after changing the comparisons to inclusive ones. Removing or combining these defensive bounds tests changes no parser-produced method rewrite.", tag = "equivalent")]
        name.end > whole.end
        {
            return;
        }

        let text = &self.file.text;
        let (Some(before), Some(after)) = (text.get(whole.start..name.start), text.get(name.end..whole.end)) else {
            return;
        };

        let (before, after) = (before.to_owned(), after.to_owned());

        for (index, (mutator, replacement)) in swaps.iter().enumerate() {
            let index = u32::try_from(index).unwrap_or(
                // #[gamma::skip(expr.decrement, reason = "rename_method enumerates the finite hard-coded method_renames slice, with at most a handful of entries. Every index fits u32, so its unwrap_or(u32::MAX) fallback is unreachable and changing only that fallback to MAX-1 changes no candidate.", tag = "equivalent")]
                u32::MAX,
            );

            if *mutator == "iter.last_to_first" && !self.receiver_has_first(&node.receiver) {
                // #[gamma::skip(loop.continue_to_break, reason = "The continue can fire only for iter.last_to_first. method_renames(last,0) returns a singleton slice, so continuing and breaking both end the entire rename loop.", tag = "equivalent")]
                continue;
            }

            let shape = if matches!(method, "to_lowercase" | "to_uppercase")
                && (matches!(&*node.receiver, Expr::Lit(ExprLit { lit: Lit::Char(_), .. })) || self.character_receiver(&node.receiver))
            {
                Shape::IterExpr
            } else {
                Shape::Expr
            };
            self.emit_at_conditionally(
                mutator,
                node.extent().byte_range(),
                format_compact!("{before}{replacement}{after}"),
                index,
                shape,
                Confidence::Proven,
                !self.method_substitution_unsupported_for_receiver(node, replacement, receiver),
            );
        }
    }

    #[cfg(test)]
    fn method_substitution_unsupported(&self, node: &ExprMethodCall, replacement: &str) -> bool {
        let receiver = self.inferred_expression_type(&node.receiver);
        self.method_substitution_unsupported_for_receiver(node, replacement, receiver.as_ref())
    }

    fn method_substitution_unsupported_for_receiver(&self, node: &ExprMethodCall, replacement: &str, receiver: Option<&Type>) -> bool {
        if receiver.is_some_and(|receiver| self.dependency_method_missing(receiver, replacement)) {
            return true;
        }
        let Some(receiver) = receiver else {
            return false;
        };
        let types = self.types();
        let imports = self.current_imports();
        let receiver = types.resolve_alias(receiver);
        let inline = imports
            .get(types::LOCAL_MODULE)
            .and_then(Option::as_ref)
            .map_or(&[][..], Vec::as_slice);
        self.defaults.resource_sources().closed_methods_for(self.file.path.as_ref(), inline)
            && self.defaults.resource_sources().method_imports_closed_for(
                self.file.path.as_ref(),
                inline,
                imports
                    .iter()
                    .filter(|(name, _)| {
                        !matches!(name.as_str(), types::LOCAL_MODULE | types::BLOCK_TYPES | types::SOURCE_FILE)
                            && !name.starts_with(indexes::EXTERN_ROOT_PREFIX)
                    })
                    .map(|(_, path)| path.as_deref().map(indexes::import_target)),
            )
            && (types.source_method_absent(receiver, replacement)
                || self.defaults.has_single_source_evidence()
                    && self
                        .calls
                        .method_signature(receiver, &node.method.to_string(), &self.scope_path, imports)
                        .is_some()
                    && self.calls.method_absent(receiver, replacement, &self.scope_path, imports))
    }

    fn character_receiver(&self, receiver: &Expr) -> bool {
        // Deliberately generous test-only headroom detects stalled walks; it is not a supported
        // type-size limit or a production work budget.
        #[cfg(test)]
        let mut remaining = 16384;
        self.character_receiver_with(receiver, |_| {
            #[cfg(test)]
            {
                assert!(
                    remaining > 0,
                    "character receiver inference must stop at a repeated alias reference"
                );
                remaining -= 1;
            }
        })
    }

    /// Reports each alias-resolved type before pointer deduplication, including a repeated type,
    /// allowing deterministic cycle/progress assertions while preserving ordinary inference.
    fn character_receiver_with(&self, receiver: &Expr, mut on_visit: impl FnMut(*const Type)) -> bool {
        let Some(ty) = self.inferred_expression_type(receiver) else {
            return false;
        };
        let mut ty = &ty;
        let types = self.types();
        let mut visited = HashSet::default();
        while {
            ty = types.resolve_alias(ty);
            on_visit(core::ptr::from_ref(ty));
            visited.insert(core::ptr::from_ref(ty))
        } {
            match values::strip(ty) {
                Type::Reference(reference) => ty = &reference.elem,
                Type::Path(path) => {
                    return types.supports_char_api()
                        && (path.path.is_ident("char")
                            || path_matches(&path.path, &["core", "primitive", "char"])
                            || path_matches(&path.path, &["std", "primitive", "char"]));
                }
                _ => {
                    return false;
                }
            }
        }
        false
    }

    /// Rewrites a source-backed subspan while retaining all surrounding spelling.
    fn rewrite_part(&self, whole: Span, part: Span, replacement: &str) -> Option<CompactString> {
        let whole = whole.byte_range();
        let part = part.byte_range();
        // #[gamma::skip(logical.and_remove_left, logical.and_remove_right, logical.and_to_or, reason = "both following checked slices reject the same noncontained endpoints, so relaxing this prefilter still returns None")]
        let valid = part.start >= whole.start && part.end <= whole.end;
        let (whole, part) = valid.then_some((whole, part))?;
        let before = self.file.text.get(whole.start..part.start)?;
        let after = self.file.text.get(part.end..whole.end)?;

        Some(format_compact!("{before}{replacement}{after}"))
    }

    fn rename_method_as(&mut self, node: &ExprMethodCall, mutator: &'static str, replacement: &str, shape: Shape, receiver: Option<&Type>) {
        if
        // #[gamma::skip(cond.always_false, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
        !self.wants(mutator) {
            return;
        }

        self.with_rewritten_part(node.extent(), node.method.span(), replacement, |this, rewritten| {
            let shape = if
            // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "Every rename_method_as caller passes Expr or IterExpr. For Expr both branches yield Expr; for IterExpr this left conjunct is true. No caller passes another shape.")]
            shape == Shape::IterExpr
                && this
                    .inferred_method_type(node, &this.scope_path)
                    .is_some_and(|ty| this.types().supports_result_api(&ty) || this.types().supports_option_api(&ty))
            {
                Shape::Expr
            } else {
                shape
            };
            let confidence = if matches!(mutator, "iter.take_to_skip" | "iter.skip_to_take") && !this.is_iterator_receiver(&node.receiver) {
                Confidence::Optimistic
            } else {
                Confidence::Proven
            };
            this.emit_at_conditionally(
                mutator,
                node.extent().byte_range(),
                rewritten,
                0,
                shape,
                confidence,
                !this.method_substitution_unsupported_for_receiver(node, replacement, receiver),
            );
        });
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn with_rewritten_part(&mut self, whole: Span, part: Span, replacement: &str, apply: impl FnOnce(&mut Self, CompactString)) {
        if let Some(rewritten) = self.rewrite_part(whole, part, replacement) {
            apply(self, rewritten);
        }
    }

    fn fallback_confidence(&self, receiver: Option<&Type>) -> Confidence {
        if receiver.is_some_and(|ty| self.types().supports_option_api(ty) || self.types().supports_result_api(ty)) {
            Confidence::Proven
        } else {
            Confidence::Optimistic
        }
    }

    /// Emits method-level semantic mutations that need more than a same-type table rename.
    fn method_semantics(&mut self, node: &ExprMethodCall, method: &str, receiver: Option<&Type>) {
        match (method, node.args.len()) {
            ("is_some", 0) => self.rename_method_as(node, "option.is_some_to_is_none", "is_none", Shape::Expr, receiver),
            ("is_none", 0) => self.rename_method_as(node, "option.is_none_to_is_some", "is_some", Shape::Expr, receiver),
            ("is_ok", 0) => self.rename_method_as(node, "result.is_ok_to_is_err", "is_err", Shape::Expr, receiver),
            ("is_err", 0) => self.rename_method_as(node, "result.is_err_to_is_ok", "is_ok", Shape::Expr, receiver),
            ("unwrap_or", 1) => {
                if
                // #[gamma::skip(iter.first_to_last, reason = "These first()/last() calls are reached only from method_semantics' unwrap_or/unwrap_or_else arms with args.len()==1, or regex_semantics after its args.len()!=1 rejection. The single argument is both first and last.", tag = "equivalent")]
                node
                    .args
                    .first()
                    .is_some_and(|fallback| self.expression_can_directly_default(fallback) && !self.expression_is_known_default(fallback))
                {
                    let receiver_text = self.text_of(node.receiver.extent()).to_owned();
                    self.emit_shaped_with_confidence(
                        "fallback.unwrap_or_to_default",
                        node.extent(),
                        format_compact!("({receiver_text}).unwrap_or_default()"),
                        0,
                        Shape::Expr,
                        self.fallback_confidence(receiver),
                    );
                }
            }
            ("unwrap_or_else", 1) => {
                if let Some(Expr::Closure(closure)) =
                    // #[gamma::skip(iter.first_to_last, reason = "These first()/last() calls are reached only from method_semantics' unwrap_or/unwrap_or_else arms with args.len()==1, or regex_semantics after its args.len()!=1 rejection. The single argument is both first and last.", tag = "equivalent")]
                    node.args.first()
                    && self.expression_can_directly_default(&closure.body)
                    && !self.expression_is_known_default(&closure.body)
                    && let Some(rewritten) = self.rewrite_part(node.extent(), closure.body.extent(), "Default::default()")
                {
                    self.emit_shaped_with_confidence(
                        "fallback.unwrap_or_else_to_default",
                        node.extent(),
                        rewritten,
                        0,
                        Shape::Expr,
                        self.fallback_confidence(receiver),
                    );
                }
            }
            ("map_or", 2) => {
                if let Some(fallback) = node.args.first()
                    && self.expression_can_directly_default(fallback)
                    && !self.expression_is_known_default(fallback)
                    && let Some(rewritten) = self.rewrite_part(node.extent(), fallback.extent(), "Default::default()")
                {
                    self.emit_shaped_with_confidence(
                        "fallback.map_or_to_default",
                        node.extent(),
                        rewritten,
                        0,
                        Shape::Expr,
                        self.fallback_confidence(receiver),
                    );
                }
            }
            ("map_or_else", 2) => {
                if let Some(Expr::Closure(closure)) = node.args.first()
                    && self.expression_can_directly_default(&closure.body)
                    && !self.expression_is_known_default(&closure.body)
                    && let Some(rewritten) = self.rewrite_part(node.extent(), closure.body.extent(), "Default::default()")
                {
                    self.emit_shaped_with_confidence(
                        "fallback.map_or_else_to_default",
                        node.extent(),
                        rewritten,
                        0,
                        Shape::Expr,
                        self.fallback_confidence(receiver),
                    );
                }
            }
            ("rev", 0) => {
                let receiver = self.text_of(node.receiver.extent()).to_owned();
                self.emit_shaped("iter.remove_rev", node.extent(), receiver, 0, Shape::IterExpr);
            }
            ("filter", 1) => {
                if !self.is_option_receiver(&node.receiver) {
                    let receiver = self.text_of(node.receiver.extent()).to_owned();
                    let confidence = if self.is_iterator_receiver(&node.receiver) {
                        Confidence::Proven
                    } else {
                        Confidence::Optimistic
                    };
                    self.emit_shaped_with_confidence("iter.remove_filter", node.extent(), receiver, 0, Shape::IterExpr, confidence);
                }
            }
            ("take", 1) if !self.is_read_receiver(&node.receiver) => {
                self.rename_method_as(node, "iter.take_to_skip", "skip", Shape::IterExpr, receiver);
            }
            ("skip", 1) => self.rename_method_as(node, "iter.skip_to_take", "take", Shape::IterExpr, receiver),
            _ => {}
        }
    }

    fn types(&self) -> Types<'_> {
        self.types_with(self.current_imports())
    }

    fn current_aliases(&self) -> &HashMap<String, Option<types::Alias>> {
        self.scope_aliases.get(&self.scope_path).unwrap_or(&self.aliases)
    }

    fn types_with<'b>(&'b self, imports: &'b HashMap<String, Option<Vec<String>>>) -> Types<'b> {
        self.types_with_in_scope(&self.scope_path, imports)
    }

    fn types_with_in_scope<'b>(&'b self, scope: &ScopePath, imports: &'b HashMap<String, Option<Vec<String>>>) -> Types<'b> {
        Types {
            abstracts: &self.generics,
            defaulted: &self.defaulted,
            imports,
            defaults: self.defaults,
            aliases: Some(self.scope_aliases.get(scope).unwrap_or(&self.aliases)),
            self_type: self.impl_self_type.as_ref(),
            self_associated: Some(&self.impl_self_associated),
        }
    }

    fn current_imports(&self) -> &HashMap<String, Option<Vec<String>>> {
        self.imports_in_scope(&self.scope_path)
    }

    fn imports_in_scope(&self, scope: &ScopePath) -> &HashMap<String, Option<Vec<String>>> {
        self.scope_imports.get(scope).unwrap_or(&self.root_imports)
    }

    fn types_in_scope(&self, scope: &ScopePath) -> Types<'_> {
        self.types_with_in_scope(scope, self.imports_in_scope(scope))
    }

    fn frozen_types<'b>(&'b self, imports: &'b HashMap<String, Option<Vec<String>>>) -> Types<'b> {
        Types {
            abstracts: &[],
            defaulted: &[],
            imports,
            aliases: None,
            self_type: None,
            self_associated: None,
            defaults: self.defaults,
        }
    }

    fn can_directly_default(&self, ty: &Type) -> bool {
        let types = self.types();
        types.has_default(ty) && resolve_type(types.resolve_alias(ty)) != Kind::Result
    }

    fn standard_default_replacement(&self) -> bool {
        self.implicit_prelude
            && self.local_calls.default_scope_is_transparent(&self.scope_path)
            && !self.generics.iter().chain(&self.defaulted).any(|name| name == "Default")
            && self
                .declarations
                .paths
                .is_standard_default_segments(&["Default".into(), "default".into()])
            && self.types().supports_bare_default_trait()
    }

    fn expression_is_unbounded_generic(&self, expression: &Expr) -> bool {
        let Some((ty, scope, imports)) = self.type_of_place_in_scope(expression, &self.scope_path) else {
            return false;
        };
        let types = self.types_with_in_scope(scope, imports);
        let Type::Path(path) = values::strip(types.resolve_alias(ty)) else {
            return false;
        };
        let unbounded = path.path.get_ident().is_some_and(|name| {
            let name = name.to_string();
            self.ownership_generics.contains(&name)
                && !imports
                    .get(types::BLOCK_TYPES)
                    .and_then(Option::as_ref)
                    .is_some_and(|names| names.contains(&name))
                && self
                    .generic_declarations
                    .iter()
                    .rev()
                    .find(|(parameter, _)| parameter == &name)
                    .is_some_and(|(_, origin)| !self.calls.has_inner_import(&name, &self.scope_path, origin))
        });
        // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "On parsed paths, <Owner>::Name has a leading colon and <Owner as Trait>::Name has multiple segments. The get_ident query therefore independently rejects qualified-self paths.")]
        path.qself.is_none() && unbounded
    }

    fn expression_can_directly_default(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Lit(ExprLit {
                lit: Lit::Bool(_) | Lit::Byte(_) | Lit::Char(_) | Lit::Float(_) | Lit::Int(_),
                ..
            }) => true,
            Expr::Tuple(tuple) => tuple.elems.iter().all(|element| self.expression_can_directly_default(element)),
            Expr::Paren(paren) => self.expression_can_directly_default(&paren.expr),
            Expr::Group(group) => self.expression_can_directly_default(&group.expr),
            _ => self.type_of_expression(expression).is_some_and(|ty| self.can_directly_default(ty)),
        }
    }

    fn expression_is_known_default(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Lit(ExprLit { lit: Lit::Bool(value), .. }) => !value.value,
            Expr::Lit(ExprLit { lit: Lit::Byte(value), .. }) => value.value() == 0,
            Expr::Lit(ExprLit { lit: Lit::Char(value), .. }) => value.value() == '\0',
            Expr::Lit(ExprLit {
                lit: Lit::Float(value), ..
            }) => value.base10_parse::<f64>().is_ok_and(|number| number == 0.0),
            Expr::Lit(ExprLit { lit: Lit::Int(value), .. }) => value.base10_parse::<u128>().is_ok_and(|number| number == 0),
            Expr::Lit(ExprLit { lit: Lit::Str(value), .. }) => value.value().is_empty(),
            Expr::Paren(paren) => self.expression_is_known_default(&paren.expr),
            Expr::Group(group) => self.expression_is_known_default(&group.expr),
            _ => noop::is_resolved_trait_default(expression, &self.types()),
        }
    }

    fn expression_is_known_default_for_type(&self, expression: &Expr, ty: &Type) -> bool {
        if !self.standard_default_replacement() {
            return false;
        }
        if self.expression_is_known_default(expression) {
            return true;
        }

        let types = self.types();
        let kind = resolve_type(types.resolve_alias(ty));

        if noop::is_standard_default_constructor(expression, ty, &types, &self.declarations.paths) {
            return true;
        }

        if matches!(kind, Kind::Option) && matches!(expression, Expr::Path(path) if path.path.is_ident("None")) {
            return true;
        }

        false
    }

    fn is_option_receiver(&self, expression: &Expr) -> bool {
        self.type_of_expression(expression)
            .is_some_and(|ty| resolve_type(self.types().resolve_alias(ty)) == Kind::Option)
            || matches!(
                expression,
                Expr::MethodCall(call)
                    if matches!(call.method.to_string().as_str(), "and_then" | "or" | "or_else" | "xor")
            )
            || matches!(
                expression,
                Expr::MethodCall(call)
                    if matches!(call.method.to_string().as_str(), "as_ref" | "as_mut")
                        && self.is_option_receiver(&call.receiver)
            )
            || matches!(
                expression,
                Expr::MethodCall(call)
                    if call.method == "ok" && self.is_result_expression(&call.receiver)
            )
            || matches!(
                expression,
                Expr::Call(call)
                    if matches!(&*call.func, Expr::Path(path)
                        if path_matches(&path.path, &["std", "env", "var_os"]))
            )
    }

    fn is_iterator_receiver(&self, expression: &Expr) -> bool {
        if let Expr::Paren(expression) = expression {
            return self.is_iterator_receiver(&expression.expr);
        }
        if let Expr::Group(expression) = expression {
            return self.is_iterator_receiver(&expression.expr);
        }

        self.type_of_expression(expression).is_some_and(|ty| {
            let types = self.types_with(self.imports_of_expression(expression));
            types.supports_iterator_trait(ty, &self.iterator_bounded) || types.supports_range_iterator(ty)
        }) || matches!(expression, Expr::Range(range) if self.is_standard_range(range))
            || matches!(
                expression,
                Expr::MethodCall(call)
                    if matches!(call.method.to_string().as_str(), "iter" | "iter_mut" | "into_iter")
                        && self
                            .type_of_expression(&call.receiver)
                            .is_some_and(|ty| {
                                self.type_has_standard_iterator_methods(ty, self.imports_of_expression(&call.receiver))
                            })
                        || matches!(
                            call.method.to_string().as_str(),
                            "map"
                                | "filter"
                                | "filter_map"
                                | "flat_map"
                                | "flatten"
                                | "scan"
                                | "step_by"
                                | "take_while"
                                | "skip_while"
                                | "map_while"
                                | "cycle"
                                | "enumerate"
                                | "peekable"
                                | "fuse"
                                | "inspect"
                                | "rev"
                                | "take"
                                | "skip"
                                | "chain"
                                | "zip"
                                | "cloned"
                                | "copied"
                                | "by_ref"
                        ) && self.is_iterator_receiver(&call.receiver)
            )
            || matches!(
                expression,
                Expr::Call(call)
                    if called_path(&call.func).is_some_and(|path| {
                        standard_type_path(path, self.current_imports(), "empty", &["std", "iter"])
                            || standard_type_path(path, self.current_imports(), "once", &["std", "iter"])
                            || standard_type_path(path, self.current_imports(), "empty", &["core", "iter"])
                            || standard_type_path(path, self.current_imports(), "once", &["core", "iter"])
                    })
            )
    }

    fn is_standard_range(&self, range: &ExprRange) -> bool {
        // #[gamma::skip(collection.reverse_array, reason = "the endpoint predicates are pure and all checks both endpoints, so reversing their order preserves the result")]
        let endpoints = [range.start.as_deref(), range.end.as_deref()];
        range.start.is_some()
            && endpoints.into_iter().flatten().all(|endpoint| {
                is_int_literal(endpoint)
                    || self
                        .type_of_expression(endpoint)
                        .is_some_and(|ty| matches!(resolve_type(self.types().resolve_alias(ty)), Kind::Signed | Kind::Unsigned))
            })
    }

    fn is_primitive_constant(&self, path: &syn::Path) -> bool {
        let mut segments = path.segments.iter().map(|segment| segment.ident.to_string()).collect::<Vec<_>>();
        if let Some(first) = segments.first()
            && let Some(Some(imported)) = self.current_imports().get(first)
        {
            let _replaced = segments.splice(..1, imported.iter().cloned());
        }
        matches!(
            indexes::import_target(&segments),
            [primitive, constant]
                if supports_unit_arithmetic_type(primitive) && matches!(constant.as_str(), "MAX" | "MIN" | "BITS")
        ) || matches!(
            indexes::import_target(&segments),
            [root, primitive, constant]
                if matches!(root.as_str(), "std" | "core")
                && supports_unit_arithmetic_type(primitive)
                    && matches!(constant.as_str(), "MAX" | "MIN" | "BITS")
        )
    }

    fn type_has_standard_iterator_methods(&self, ty: &Type, imports: &HashMap<String, Option<Vec<String>>>) -> bool {
        let types = self.types_with(imports);
        let ty = types.resolve_alias(ty);

        matches!(resolve_type(ty), Kind::Collection | Kind::Map) && types.supports_collection_api(ty)
            || match values::strip(ty) {
                Type::Array(_) | Type::Slice(_) => true,
                Type::Reference(reference) => self.type_has_standard_iterator_methods(&reference.elem, imports),
                _ => false,
            }
    }

    fn is_result_expression(&self, expression: &Expr) -> bool {
        self.type_of_expression(expression)
            .is_some_and(|ty| resolve_type(self.types().resolve_alias(ty)) == Kind::Result)
            || matches!(
                expression,
                Expr::Call(call)
                    if matches!(&*call.func, Expr::Path(path)
                        if path_matches(&path.path, &["std", "env", "var"]))
            )
    }

    fn boolean_expression(&mut self, expression: &Expr, expected: &Type) {
        if (
            // #[gamma::skip(logical.or_remove_left, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
            !self.wants("bool_expr.negate") || resolve_type(self.types().resolve_alias(expected)) != Kind::Bool
        ) || matches!(
            expression,
            Expr::Lit(ExprLit { lit: Lit::Bool(_), .. }) | Expr::Unary(ExprUnary { op: UnOp::Not(_), .. })
        ) || binds_a_pattern(expression)
        {
            return;
        }
        let imports = HashMap::default();
        let types = self.frozen_types(&imports);
        // #[gamma::skip(match_arm.never_matches, tag = "equivalent", reason = "The reference arm repeats the fallback's inferred operand and primitive boolean check. The only other arm is the required exhaustive wildcard.")]
        let borrowed_boolean = match expression {
            Expr::Reference(reference) => self
                .inferred_expression_type(&reference.expr)
                .is_some_and(|ty| types.supports_primitive_kind(&ty, Kind::Bool)),
            _ => self.inferred_expression_type(expression).is_some_and(|ty| {
                matches!(values::strip(&ty), Type::Reference(reference)
                    if types.supports_primitive_kind(&reference.elem, Kind::Bool))
            }),
        };
        if borrowed_boolean {
            return;
        }

        let whole = expression.extent().byte_range();
        let range = self.expression_contents.get(&whole).unwrap_or(&whole);
        let text = self.file.slice(range).to_owned();
        self.emit("bool_expr.negate", expression.extent(), format_compact!("!({text})"), 0);
    }

    fn parameter_shadows(&mut self, attrs: &[Attribute], sig: &Signature, body: &Block) {
        if
        // #[gamma::skip(logical.or_remove_left, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
        (
            // #[gamma::skip(logical.or_remove_left, logical.or_to_and, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
            // #[gamma::skip(logical.or_remove_right, reason = "parameter_shadows is called only from function(), which already returns immediately for sig.constness.is_some(). Deleting the second const guard cannot change any production call; the selection and opaque-return guards remain intact.", tag = "equivalent")]
            !self.wants("parameter.default_shadow") || sig.constness.is_some()
        ) || matches!(&sig.output, ReturnType::Type(_, ty) if matches!(&**ty, Type::ImplTrait(_)) && resolve_type(ty) != Kind::Iterator)
        {
            return;
        }
        let body_range = body.extent().byte_range();
        let body_text = self
            .file
            .text
            .get(body_range)
            .expect("the parsed function body is inside its source text")
            .to_owned();
        let open = body_text.find('{').expect("a parsed block span includes its opening brace");

        for (index, input) in sig.inputs.iter().enumerate() {
            let FnArg::Typed(typed) = input else {
                continue;
            };
            let Pat::Ident(ident) = &*typed.pat else {
                continue;
            };
            if ident.by_ref.is_some() {
                continue;
            }
            if !self.can_directly_default(&typed.ty) {
                continue;
            }
            if self.standard_default_replacement()
                && !self.impl_parameters_opaque
                && LocalCalls::nontransforming_attributes(attrs)
                && unused_primitive_parameter(ident, &typed.ty, body, &self.types())
            {
                continue;
            }
            let name = ident.ident.to_string();
            let ty = self.text_of(typed.ty.extent()).to_owned();
            let mutable = if ident.mutability.is_some() { "mut " } else { "" };
            let replacement = if contains_impl_trait(&typed.ty) {
                format_compact!(
                    "{} let {mutable}{name} = ::gamma_rt::default_like(&{name});{}",
                    &body_text[..=open],
                    &body_text[open + 1..]
                )
            } else {
                format_compact!(
                    "{} let {mutable}{name}: {ty} = Default::default();{}",
                    &body_text[..=open],
                    &body_text[open + 1..]
                )
            };
            let shape = iterator_body_shape(return_type(&sig.output), &self.types()).unwrap_or(Shape::Block);
            self.emit_shaped(
                "parameter.default_shadow",
                body.extent(),
                replacement,
                saturating_ordinal(index),
                shape,
            );
        }
    }

    fn call_semantics(&mut self, node: &ExprCall) {
        if !node.attrs.is_empty() {
            return;
        }
        let Expr::Path(path) = &*node.func else {
            return;
        };
        if path.path.get_ident().is_none() {
            return;
        }
        let name = path
            .path
            .get_ident()
            .expect("guarded above to be a single-segment path")
            .to_string();
        if
        // #[gamma::skip(cond.always_false, reason = "call_semantics delegates to call_signature, which passes the identical bindings.contains_key predicate into Calls::signature. A bare callee shadowed by a local binding is rejected there even without this preliminary early return.", tag = "equivalent")]
        self.bindings.contains_key(&name) {
            return;
        }
        if matches!(name.as_str(), "Some" | "Ok" | "Err" | "drop" | "default") {
            return;
        }
        let Some(signature) = self.call_signature(&node.func) else {
            return;
        };
        if signature.asyncness.is_some() {
            return;
        }
        let unit = syn::parse_quote!(());
        let ty = return_type(&signature.output).unwrap_or(&unit);
        if !self.can_directly_default(ty) {
            return;
        }
        let confidence = if self.types().has_proven_default(ty) {
            Confidence::Proven
        } else {
            Confidence::Optimistic
        };
        // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "Only the call_result.default emission reads this flag, inside its unchanged wants guard. Other mutator selections cannot observe it.")]
        let result_identity = self.wants("call_result.default")
            && (self.local_calls.returns_unit(&node.func, &self.scope_path, self.current_imports())
                || self.discarded_primitive_result(node, signature));
        if
        // #[gamma::skip(cond.always_true, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
        self.wants("call.replace_with_default") {
            self.emit_confident("call.replace_with_default", node.extent(), "Default::default()", 0, confidence);
        }
        if
        // #[gamma::skip(cond.always_true, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
        self.wants("call_result.default") {
            let call = self.text_of(node.extent());
            self.emit_at_conditionally(
                "call_result.default",
                node.extent().byte_range(),
                format_compact!("::gamma_rt::default_after({call})"),
                0,
                Shape::Expr,
                confidence,
                !result_identity,
            );
        }
    }

    fn discarded_primitive_result(&self, node: &ExprCall, signature: &Signature) -> bool {
        if self.discarded_result.as_ref() != Some(&node.extent().byte_range()) || !signature.generics.params.is_empty() {
            return false;
        }
        let Some(scope) = self.local_calls.known_scope(&node.func, &self.scope_path, self.current_imports()) else {
            return false;
        };
        let Some(ty) = return_type(&signature.output) else {
            return false;
        };
        let types = self.types_with_in_scope(scope, self.imports_in_scope(scope));
        matches!(types.resolve_alias(ty), Type::Path(_))
            && matches!(
                types.supported_primitive_kind(ty),
                Some(Kind::Bool | Kind::Signed | Kind::Unsigned | Kind::Float)
            )
    }

    fn regex_semantics(&mut self, node: &ExprCall) {
        const MUTATORS: &[&str] = &[
            "regex.remove_start_anchor",
            "regex.remove_end_anchor",
            "regex.negate_character_class",
            "regex.star_to_plus",
            "regex.plus_to_star",
            "regex.optional_to_required",
        ];
        if
        // #[gamma::skip(cond.always_false, reason = "These mutations relax only a mutator-selection prefilter. All eventual emit paths recheck wants(mutator) before allocating an occurrence or recording a candidate. For the parameter-prefilter combinations, its only production caller function() already returns for const functions, making the removed const guard redundant too. The remaining syntax/type guards and selected candidates are unchanged.", tag = "equivalent")]
        !MUTATORS.iter().any(|mutator| self.wants(mutator)) {
            return;
        }
        let Expr::Path(path) = &*node.func else {
            return;
        };
        if !path_ends_with(&path.path, &["Regex", "new"]) || node.args.len() != 1 {
            return;
        }
        let Some(Expr::Lit(ExprLit {
            lit: Lit::Str(literal), ..
        })) =
        // #[gamma::skip(iter.first_to_last, reason = "These first()/last() calls are reached only from method_semantics' unwrap_or/unwrap_or_else arms with args.len()==1, or regex_semantics after its args.len()!=1 rejection. The single argument is both first and last.", tag = "equivalent")]
        node.args.first()
        else {
            return;
        };
        let pattern = literal.value();
        if regex_syntax::Parser::new().parse(&pattern).is_err() {
            return;
        }

        for (index, (mutator, replacement)) in regex_mutations(&pattern).into_iter().enumerate() {
            self.emit(mutator, literal.span(), format!("{replacement:?}"), saturating_ordinal(index));
        }
    }

    /// Offers `+ 1` and `- 1` for one expression, in a position where a boundary is being decided.
    ///
    /// Deliberately not applied to every expression. Doing so would double the population of a
    /// large project, duplicate the literal and arithmetic families wherever they already apply,
    /// and produce type errors anywhere the expression is generic or not numeric at all. The
    /// positions it is applied to are the ones that carry a postcondition somebody could get
    /// wrong by one: what a function is handed, what it gives back, what is indexed, and where a
    /// range stops.
    fn perturb(&mut self, expression: &Expr) {
        // The veto outranks the proof. Both are read off the source, but only one of them can be
        // wrong in a way that costs a rollback round: nothing in the allowlist proves an expression
        // is a number so firmly that a `format!` beside it should be ignored.
        if self.is_known_numeric(expression) && !is_textual(expression) && !self.is_known_textual_or_temporal(expression) {
            let floating = self.is_known_float(expression)
                || matches!(
                    expression,
                    Expr::MethodCall(call) if ident_returns_float(&call.method) && self.is_known_temporal(&call.receiver)
                )
                || matches!(
                    expression,
                    Expr::MethodCall(call)
                        if self
                            .type_of_expression(&call.receiver)
                            .is_some_and(|ty| self.types().primitive_kind(ty) == Kind::Float)
                            && primitive_numeric_method(&call.method.to_string(), Kind::Float)
                );
            self.perturb_with_confidence(expression, floating, self.numeric_confidence(expression));
        }
    }

    fn is_known_float(&self, expression: &Expr) -> bool {
        if self
            .type_of_expression(expression)
            .is_some_and(|ty| self.types().primitive_kind(ty) == Kind::Float)
        {
            return true;
        }
        match expression {
            Expr::Lit(ExprLit { lit: Lit::Float(_), .. }) => true,
            Expr::Path(path) => path
                .path
                .get_ident()
                .is_some_and(|name| self.inferred_floating.contains(&name.to_string())),
            Expr::Call(call) => {
                numeric_associated_call(call) && callee_type(&call.func).is_some_and(|name| matches!(name.as_str(), "f32" | "f64"))
            }
            Expr::Paren(paren) => self.is_known_float(&paren.expr),
            Expr::Group(group) => self.is_known_float(&group.expr),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Neg(_)) => self.is_known_float(&unary.expr),
            Expr::Binary(binary)
                if matches!(
                    binary.op,
                    BinOp::Add(_) | BinOp::Sub(_) | BinOp::Mul(_) | BinOp::Div(_) | BinOp::Rem(_)
                ) =>
            {
                self.is_known_float(&binary.left) || self.is_known_float(&binary.right)
            }
            _ => false,
        }
    }

    fn type_of_place(&self, expression: &Expr) -> Option<&Type> {
        self.type_of_place_in_scope(expression, &self.scope_path).map(|(ty, _, _)| ty)
    }

    fn type_of_place_in_scope(&self, expression: &Expr, scope: &ScopePath) -> Option<ScopedType<'_>> {
        if let Some((ty, origin)) = self.indexed_place_type(expression, scope) {
            return ty.map(|ty| (ty, origin, self.imports_in_scope(origin)));
        }
        match expression {
            Expr::Path(path) => {
                let name = path.path.get_ident()?.to_string();
                let binding = self.binding_types.get(&name);
                binding.map(|binding| (&binding.ty, &binding.scope, &binding.imports)).or_else(|| {
                    self.declared_types
                        .get(&name)?
                        .as_ref()
                        .map(|ty| (ty, &self.scope_path, self.current_imports()))
                })
            }
            Expr::Paren(paren) => self.type_of_place_in_scope(&paren.expr, scope),
            Expr::Group(group) => self.type_of_place_in_scope(&group.expr, scope),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Deref(_)) => {
                let (ty, scope, imports) = self.type_of_place_in_scope(&unary.expr, scope)?;
                let Type::Reference(reference) = ty else {
                    return None;
                };
                Some((&reference.elem, scope, imports))
            }
            _ => None,
        }
    }

    fn indexed_place_type(&self, expression: &Expr, scope: &ScopePath) -> Option<(Option<&Type>, &ScopePath)> {
        match expression {
            Expr::Path(path) => {
                let name = path.path.get_ident()?.to_string();
                let binding = self.binding_types.get(&name);
                self.calls.value_type(&name, scope, binding.map(|binding| &binding.scope))
            }
            Expr::Paren(paren) => self.indexed_place_type(&paren.expr, scope),
            Expr::Group(group) => self.indexed_place_type(&group.expr, scope),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Deref(_)) => {
                let (ty, origin) = self.indexed_place_type(&unary.expr, scope)?;
                let element = ty.and_then(|ty| match ty {
                    Type::Reference(reference) => Some(reference.elem.as_ref()),
                    _ => None,
                });
                Some((element, origin))
            }
            _ => None,
        }
    }

    fn imports_of_expression(&self, expression: &Expr) -> &HashMap<String, Option<Vec<String>>> {
        self.imports_of_expression_in_scope(expression, &self.scope_path)
    }

    fn imports_of_expression_in_scope(&self, expression: &Expr, scope: &ScopePath) -> &HashMap<String, Option<Vec<String>>> {
        match expression {
            Expr::Paren(paren) => return self.imports_of_expression_in_scope(&paren.expr, scope),
            Expr::Group(group) => return self.imports_of_expression_in_scope(&group.expr, scope),
            Expr::Reference(reference) => return self.imports_of_expression_in_scope(&reference.expr, scope),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Deref(_)) => return self.imports_of_expression_in_scope(&unary.expr, scope),
            Expr::Try(tried) => return self.imports_of_expression_in_scope(&tried.expr, scope),
            Expr::Path(_) => {
                if let Some((_, _, imports)) = self.type_of_place_in_scope(expression, scope) {
                    return imports;
                }
            }
            Expr::MethodCall(call) => {
                if let Some(origin) = self.indexed_method_scope(call, scope) {
                    return self.imports_in_scope(origin);
                }
                if matches!(
                    call.method.to_string().as_str(),
                    "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else"
                ) {
                    return self.imports_of_expression_in_scope(&call.receiver, scope);
                }
            }
            _ => {}
        }
        self.imports_in_scope(&self.expression_type_scope(expression, scope))
    }

    fn reusable_payload(&self, span: &Range<usize>) -> Option<&str> {
        self.reusable_payloads.iter().rev().find_map(|(site, value)| {
            if site != span {
                return None;
            }
            let binding = self.binding_types.get(value.as_str())?;
            let parameter =
            // #[gamma::skip(try.propagate_to_unwrap, reason = "reusable_payload_spans records only names selected from parameter_types, and traverses expression tails without entering nested functions. Parameter maps are unchanged during that expression; in_function restores the enclosing map, and disjoint source spans prevent an enclosing marker from matching a nested function's site. Every matching marker therefore retains its parameter entry.", tag = "equivalent")]
            self.parameter_types.get(value.as_str())?;
            let declared = self.types_in_scope(&self.parameter_scope).frozen_type(parameter);
            let actual = self.types_with_in_scope(&binding.scope, &binding.imports).frozen_type(&binding.ty);
            let same = actual == declared && (!types::contains_unknown_type(&declared) || binding.scope == self.parameter_scope);
            same.then_some(value.as_str())
        })
    }

    fn type_of_expression<'b>(&'b self, expression: &'b Expr) -> Option<&'b Type> {
        self.type_of_expression_in_scope(expression, &self.scope_path).map(|(ty, _, _)| ty)
    }

    fn type_of_expression_in_scope<'b>(&'b self, expression: &'b Expr, scope: &'b ScopePath) -> Option<ScopedType<'b>> {
        match expression {
            Expr::Cast(cast) => Some((&cast.ty, scope, self.imports_in_scope(scope))),
            Expr::Binary(binary)
                if matches!(
                    binary.op,
                    BinOp::Add(_) | BinOp::Sub(_) | BinOp::Mul(_) | BinOp::Div(_) | BinOp::Rem(_)
                ) =>
            {
                let left = self
                    .type_of_expression_in_scope(&binary.left, scope)
                    .filter(|(ty, scope, imports)| is_numeric_binding(self.types_with_in_scope(scope, imports).resolve_alias(ty)));
                let right = self
                    .type_of_expression_in_scope(&binary.right, scope)
                    .filter(|(ty, scope, imports)| is_numeric_binding(self.types_with_in_scope(scope, imports).resolve_alias(ty)));

                match (left, right) {
                    (Some(ty), Some(_)) => Some(ty),
                    (Some(ty), None) if is_numeric_literal_expression(&binary.right) => Some(ty),
                    (None, Some(ty)) if is_numeric_literal_expression(&binary.left) => Some(ty),
                    _ => None,
                }
            }
            Expr::Call(call) => self
                .call_signature_in_scope(&call.func, scope)
                .filter(|(signature, _)| signature.asyncness.is_none())
                .and_then(|(signature, origin)| return_type(&signature.output).map(|ty| (ty, origin, self.imports_in_scope(origin)))),
            Expr::Paren(paren) => self.type_of_expression_in_scope(&paren.expr, scope),
            Expr::Group(group) => self.type_of_expression_in_scope(&group.expr, scope),
            other => self.type_of_place_in_scope(other, scope),
        }
    }

    fn call_signature(&self, callee: &Expr) -> Option<&Signature> {
        self.call_signature_in_scope(callee, &self.scope_path)
            .map(|(signature, _)| signature)
    }

    fn call_signature_in_scope(&self, callee: &Expr, scope: &ScopePath) -> Option<(&Signature, &ScopePath)> {
        self.calls
            .scoped_signature(callee, scope, self.imports_in_scope(scope), self.impl_self_type.as_ref(), |name| {
                self.bindings.contains_key(name)
            })
    }

    fn inferred_expression_type(&self, expression: &Expr) -> Option<Type> {
        self.inferred_expression_type_in_scope(expression, &self.scope_path)
    }

    fn inferred_expression_type_in_scope(&self, expression: &Expr, scope: &ScopePath) -> Option<Type> {
        match expression {
            Expr::Paren(paren) => return self.inferred_expression_type_in_scope(&paren.expr, scope),
            Expr::Group(group) => return self.inferred_expression_type_in_scope(&group.expr, scope),
            Expr::Call(call) => {
                if let Some((signature, origin)) = self.call_signature_in_scope(&call.func, scope) {
                    return self.inferred_signature_type(signature, origin);
                }
            }
            _ => {}
        }
        if let Some((Some(ty), _)) = self.indexed_place_type(expression, scope) {
            return Some(ty.clone());
        }
        if let Some((ty, scope, imports)) = self.type_of_expression_in_scope(expression, scope) {
            let types = self.types_with_in_scope(scope, imports);
            return Some(types.frozen_type(ty));
        }
        if let Some(ty) = self.inferred_constructor_type(expression, scope) {
            return Some(ty);
        }
        match expression {
            Expr::MethodCall(call) => return self.inferred_method_type(call, scope),
            Expr::Binary(binary) => return self.binary_expression_type_in_scope(binary, scope),
            Expr::Block(block) => return self.inferred_block_type_in_scope(block, scope),
            Expr::Match(matched) => {
                return self.inferred_branch_type(matched.arms.iter().filter(|arm| !self.skipped(&arm.attrs)), scope);
            }
            Expr::Path(path)
                if !path
                    .path
                    .segments
                    .first()
                    .is_some_and(|head| self.bindings.contains_key(&head.ident.to_string()))
                    && self
                        .types_in_scope(scope)
                        .unshadowed_type_path(&Type::Path(syn::TypePath {
                            attrs: Vec::new(),
                            qself: path.qself.clone(),
                            path: path.path.clone(),
                        }))
                        .is_some_and(|path| {
                            matches!(path.as_slice(), [root, module, name]
                            if root == "std" && module == "time" && name == "UNIX_EPOCH")
                        }) =>
            {
                return Some(syn::parse_quote!(std::time::SystemTime));
            }
            Expr::Path(path)
                if path.qself.is_none()
                    && self.calls.structure(&path.path, scope, self.imports_in_scope(scope))
                    && !path
                        .path
                        .segments
                        .first()
                        .is_some_and(|first| self.bindings.contains_key(&first.ident.to_string())) =>
            {
                let path = &path.path;
                return Some(self.types_in_scope(scope).frozen_type(&syn::parse_quote!(#path)));
            }
            Expr::Field(field) => return self.inferred_field_type(field, scope),
            Expr::Try(expression) => {
                let ty = self.inferred_expression_type_in_scope(&expression.expr, scope)?;
                let types = self.types_in_scope(scope);
                return (types.supports_result_api(&ty) || types.supports_option_api(&ty))
                    .then(|| types.payload(&ty, 0).map(std::borrow::Cow::into_owned))
                    .flatten();
            }
            Expr::Lit(literal) => return self.inferred_literal_type(&literal.lit, scope),
            Expr::Reference(reference) => {
                let ty = self.inferred_expression_type_in_scope(&reference.expr, scope)?;
                return syn::parse2(if reference.mutability.is_some() {
                    quote::quote!(&mut (#ty))
                } else {
                    quote::quote!(&(#ty))
                })
                .ok();
            }
            Expr::Tuple(tuple) => {
                let types = tuple
                    .elems
                    .iter()
                    .map(|element| {
                        self.inferred_expression_type_in_scope(element, scope)
                            .unwrap_or_else(|| syn::parse_quote!(_))
                    })
                    .collect::<Vec<_>>();
                return Some(syn::parse_quote!((#(#types,)*)));
            }
            Expr::Closure(closure) if closure.inputs.is_empty() && closure.asyncness.is_none() => {
                let output = match &closure.output {
                    ReturnType::Type(_, ty) => self.types_in_scope(scope).frozen_type(ty),
                    ReturnType::Default => self.inferred_expression_type_in_scope(&closure.body, scope)?,
                };
                let callable = self.types_in_scope(scope).standard_type("ops", "FnOnce", &["core", "std"])?;
                return Some(syn::parse_quote!(impl #callable() -> #output));
            }
            _ => {}
        }

        self.inferred_call_type_in_scope(expression, scope)
    }

    fn inferred_constructor_type(&self, expression: &Expr, scope: &ScopePath) -> Option<Type> {
        let path = match expression {
            Expr::Path(path) if path.qself.is_none() => &path.path,
            Expr::Call(call) => called_path(&call.func)?,
            Expr::Struct(structure) if structure.qself.is_none() => &structure.path,
            _ => return None,
        };
        let types = self.types_in_scope(scope);
        let constructor = Type::Path(syn::TypePath {
            attrs: Vec::new(),
            qself: None,
            path: path.clone(),
        });
        if !self.calls.enum_constructor(path, scope, self.imports_in_scope(scope)) && !types.source_enum_constructor(&constructor) {
            return matches!(expression, Expr::Struct(_)).then(|| types.frozen_type(&constructor));
        }
        let mut owner = path.clone();
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Every source-parsed constructor path has at least one segment, and owner is an unchanged clone of that path.")]
        let _variant = owner.segments.pop()?;
        let _separator = owner.segments.pop_punct();
        if owner.segments.is_empty() {
            return None;
        }
        Some(types.frozen_type(&Type::Path(syn::TypePath {
            attrs: Vec::new(),
            qself: None,
            path: owner,
        })))
    }

    fn inferred_field_type(&self, field: &ExprField, scope: &ScopePath) -> Option<Type> {
        if let Some((ty, _)) = self.indexed_field_type(field, scope) {
            return Some(ty.clone());
        }
        if let Member::Unnamed(index) = &field.member {
            let base = self.inferred_expression_type_in_scope(&field.base, scope)?;
            let mut base = values::strip(&base);
            while let Type::Reference(reference) = base {
                // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Each iteration must advance to the reference element; deleting this assignment repeatedly inspects the same reference forever.")]
                base = values::strip(&reference.elem);
            }
            if let Type::Tuple(tuple) = base {
                return tuple.elems.iter().nth(index.index as usize).cloned();
            }
        }
        self.dependency_field_type(field, scope)
    }

    fn inferred_block_type_in_scope(&self, block: &syn::ExprBlock, scope: &ScopePath) -> Option<Type> {
        let mut scope = scope.clone();
        scope.push(block_id(&block.block));
        let Stmt::Expr(tail, None) = active_statements(&block.block, self.cfg).next_back()? else {
            return None;
        };
        (!tail_uses_block_locals(&block.block, self.cfg, tail, &scope, &self.calls, &|call, scope| {
            self.constructor_uses_payload(call, scope)
        }))
        .then(|| self.inferred_expression_type_in_scope(tail, &scope))
        .flatten()
    }

    fn inferred_literal_type(&self, literal: &Lit, scope: &ScopePath) -> Option<Type> {
        let types = self.types_in_scope(scope);
        let intrinsic = match literal {
            Lit::Bool(_) => types
                .standard_type("primitive", "bool", &["core", "std"])
                .unwrap_or_else(|| syn::parse_quote!(_)),
            Lit::Char(_) => types
                .standard_type("primitive", "char", &["core", "std"])
                .unwrap_or_else(|| syn::parse_quote!(_)),
            Lit::Str(_) => {
                let primitive = types
                    .standard_type("primitive", "str", &["core", "std"])
                    .unwrap_or_else(|| syn::parse_quote!(_));
                syn::parse_quote!(&'static #primitive)
            }
            _ => {
                return None;
            }
        };
        Some(types.frozen_type(&intrinsic))
    }

    fn inferred_branch_type<'b>(&self, branches: impl Iterator<Item = &'b Arm>, scope: &ScopePath) -> Option<Type> {
        let branches = branches
            .map(|arm| {
                if uses_pattern_bindings(
                    self.cfg,
                    &arm.body,
                    core::iter::once(&arm.pat),
                    scope,
                    &self.calls,
                    &|call, scope| self.constructor_uses_payload(call, scope),
                ) {
                    None
                } else {
                    self.inferred_expression_type_in_scope(&arm.body, scope)
                }
            })
            .collect::<Vec<_>>();
        let first = branches.iter().flatten().next()?;
        // Frozen paths have already been resolved in their declaration scopes. Compare their
        // standard identities without applying any branch's root aliases a second time.
        let identity = types::frozen_type_identity(first);
        if branches
            .iter()
            .all(|branch| branch.as_ref().is_some_and(|ty| types::frozen_type_identity(ty) == identity))
        {
            return Some(first.clone());
        }
        branches
            .iter()
            .flatten()
            .any(|branch| self.types_in_scope(scope).supports_result_api(branch))
            .then(|| syn::parse_quote!(std::result::Result<_, _>))
    }

    fn known_nonunit_match_arm(&mut self, expression: &Expr) -> bool {
        if explicitly_nonunit(self.cfg, expression) {
            return true;
        }
        match expression {
            Expr::Block(block) => {
                let mut statements = active_statements(&block.block, self.cfg);
                let Some(Stmt::Expr(tail, None)) = statements.next_back() else {
                    return false;
                };
                self.scope_path.push(block_id(&block.block));
                let nonunit = self.in_scope(|collector| {
                    for statement in statements {
                        if let Stmt::Local(local) = statement {
                            let expected = local.init.as_ref().and_then(|init| collector.inferred_expression_type(&init.expr));
                            collector.bind_pattern(&local.pat, expected.as_ref());
                        }
                    }
                    collector.known_nonunit_match_arm(tail)
                });
                let _scope = self.scope_path.pop();
                nonunit
            }
            Expr::Paren(paren) => self.known_nonunit_match_arm(&paren.expr),
            Expr::Group(group) => self.known_nonunit_match_arm(&group.expr),
            _ => self.inferred_expression_type(expression).is_some_and(|ty| {
                let types = self.types();
                types.supports_primitive_type(&ty, "char") || !matches!(resolve_type(types.resolve_alias(&ty)), Kind::Unit | Kind::Unknown)
            }),
        }
    }

    fn inferred_iterator_item(&self, ty: &Type) -> Option<Type> {
        self.inferred_iterator_item_in_scope(ty, &self.scope_path)
    }

    fn inferred_iterator_item_in_scope(&self, ty: &Type, scope: &ScopePath) -> Option<Type> {
        let types = self.types_in_scope(scope);
        let ty = types.resolve_alias(ty);
        let path = types.unshadowed_type_path(ty)?;
        match path.as_slice() {
            [root, module, name]
                if matches!(root.as_str(), "std" | "core")
                    && (module == "str" && name == "Chars"
                        || module == "char" && matches!(name.as_str(), "ToUppercase" | "ToLowercase")) =>
            {
                types.standard_type("primitive", "char", &["core", "std"])
            }
            [root, module, name]
                if matches!(root.as_str(), "std" | "core") && module == "slice" && matches!(name.as_str(), "Iter" | "IterMut") =>
            {
                let item = types.payload(ty, 0)?.into_owned();
                Some(if name == "IterMut" {
                    syn::parse_quote!(&mut #item)
                } else {
                    syn::parse_quote!(&#item)
                })
            }
            [root, module, name] if matches!(root.as_str(), "std" | "core") && module == "iter" && name == "Enumerate" => {
                let inner = types.payload(ty, 0)?;
                let item = self.inferred_iterator_item_in_scope(&inner, scope)?;
                let index =
                // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "unshadowed_type_path accepts this Enumerate path only after standard_path_unshadowed validates its std/core external root. standard_type checks those same roots against unchanged imports, so at least that validated root succeeds and this Option cannot be None.")]
                types.standard_type("primitive", "usize", &["core", "std"])?;
                Some(syn::parse_quote!((#index, #item)))
            }
            [root, module, name]
                if matches!(root.as_str(), "std" | "core")
                    && module == "iter"
                    && matches!(name.as_str(), "Skip" | "Take" | "Filter" | "Rev") =>
            {
                let inner = types.payload(ty, 0)?;
                self.inferred_iterator_item_in_scope(&inner, scope)
            }
            _ => None,
        }
    }

    fn inferred_method_type(&self, call: &ExprMethodCall, scope: &ScopePath) -> Option<Type> {
        self.inferred_method_type_with(call, scope, || {})
    }

    fn inferred_signature_type(&self, signature: &Signature, origin: &ScopePath) -> Option<Type> {
        if signature.asyncness.is_some() {
            return None;
        }
        let mut types = self.types_in_scope(origin);
        // The call index already substitutes declaration generics; caller generics cannot bind here.
        types.abstracts = &[];
        types.defaulted = &[];
        return_type(&signature.output).map(|ty| {
            #[cfg(test)]
            self.signature_freezes.set(self.signature_freezes.get() + 1);
            types.frozen_canonical_type(ty)
        })
    }

    fn receiver_facts(&self, expression: &Expr, scope: &ScopePath) -> Option<ReceiverFacts<'_>> {
        #[cfg(test)]
        {
            self.receiver_queries.set(self.receiver_queries.get() + 1);
            if !self.reuse_receivers {
                let ty = self.inferred_expression_type_in_scope(expression, scope)?;
                let imports = self.imports_of_expression_in_scope(expression, scope);
                let origin = self.expression_type_scope(expression, scope);
                return Some(ReceiverFacts { ty, origin, imports });
            }
        }
        // #[gamma::skip(match_arm.never_matches, reason = "All three fallback receiver-fact queries independently peel these wrappers, preserving the same facts.", tag = "equivalent")]
        match expression {
            Expr::Paren(paren) => return self.receiver_facts(&paren.expr, scope),
            Expr::Group(group) => return self.receiver_facts(&group.expr, scope),
            _ => {}
        }
        if let Expr::MethodCall(call) = expression {
            let receiver = self.receiver_facts(&call.receiver, scope)?;
            return self.inferred_method_facts(call, scope, receiver, || {});
        }
        let ty = self.inferred_expression_type_in_scope(expression, scope)?;
        let imports = self.imports_of_expression_in_scope(expression, scope);
        let origin = self.expression_type_scope(expression, scope);
        Some(ReceiverFacts { ty, origin, imports })
    }

    fn expression_type_scope(&self, expression: &Expr, scope: &ScopePath) -> ScopePath {
        if let Some((_, origin, _)) = self.type_of_expression_in_scope(expression, scope) {
            return origin.clone();
        }
        match expression {
            Expr::Field(field) => self
                .indexed_field_type(field, scope)
                .map_or_else(|| scope.clone(), |(_, origin)| origin.clone()),
            Expr::Paren(paren) => self.expression_type_scope(&paren.expr, scope),
            Expr::Group(group) => self.expression_type_scope(&group.expr, scope),
            Expr::Reference(reference) => self.expression_type_scope(&reference.expr, scope),
            Expr::Try(tried) => self.expression_type_scope(&tried.expr, scope),
            Expr::MethodCall(call) => {
                if let Some(origin) = self.indexed_method_scope(call, scope) {
                    return origin.clone();
                }
                if matches!(
                    call.method.to_string().as_str(),
                    "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else"
                ) {
                    self.expression_type_scope(&call.receiver, scope)
                } else {
                    scope.clone()
                }
            }
            Expr::Block(block) => {
                if let Some(Stmt::Expr(tail, None)) = active_statements(&block.block, self.cfg).next_back() {
                    let mut scope = scope.clone();
                    scope.push(block_id(&block.block));
                    return self.expression_type_scope(tail, &scope);
                }
                scope.clone()
            }
            _ => scope.clone(),
        }
    }

    fn indexed_field_type(&self, field: &syn::ExprField, scope: &ScopePath) -> Option<&(Type, ScopePath)> {
        let base = self.inferred_expression_type_in_scope(&field.base, scope)?;
        let base = self.types_in_scope(scope).resolve_alias(&base).clone();
        let owner = match values::strip(&base) {
            Type::Reference(reference) => values::strip(&reference.elem),
            other => other,
        };
        if matches!(owner, Type::Path(path) if path.path.leading_colon.is_some()) {
            return None;
        }
        self.calls
            .scoped_field(&base, &field.member, scope, self.imports_of_expression_in_scope(&field.base, scope))
    }

    fn indexed_method_scope(&self, call: &ExprMethodCall, scope: &ScopePath) -> Option<&ScopePath> {
        let receiver = self.receiver_facts(&call.receiver, scope)?;
        self.calls
            .scoped_method_signature(&receiver.ty, &call.method.to_string(), &receiver.origin, receiver.imports)
            .map(|(_, origin)| origin)
    }

    /// Exposes each peeled receiver reference to deterministic progress checks; direct method
    /// signature resolution returns before this fallback traversal.
    fn inferred_method_type_with(&self, call: &ExprMethodCall, scope: &ScopePath, on_reference: impl FnMut()) -> Option<Type> {
        let receiver = self.receiver_facts(&call.receiver, scope)?;
        self.inferred_method_facts(call, scope, receiver, on_reference)
            .map(|facts| facts.ty)
    }

    fn inferred_method_facts<'s>(
        &'s self,
        call: &ExprMethodCall,
        scope: &ScopePath,
        receiver: ReceiverFacts<'s>,
        on_reference: impl FnMut(),
    ) -> Option<ReceiverFacts<'s>> {
        if let Some((signature, origin)) =
            self.calls
                .scoped_method_signature(&receiver.ty, &call.method.to_string(), &receiver.origin, receiver.imports)
        {
            return Some(ReceiverFacts {
                ty: self.inferred_signature_type(signature, origin)?,
                origin: origin.clone(),
                imports: self.imports_in_scope(origin),
            });
        }
        let ty = self.inferred_method_fallback(call, scope, &receiver.ty, &receiver.origin, on_reference)?;
        let (origin, imports) = if matches!(
            call.method.to_string().as_str(),
            "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else"
        ) {
            (receiver.origin, receiver.imports)
        } else {
            (scope.clone(), self.imports_in_scope(scope))
        };
        Some(ReceiverFacts { ty, origin, imports })
    }

    fn inferred_method_fallback(
        &self,
        call: &ExprMethodCall,
        result_scope: &ScopePath,
        receiver: &Type,
        scope: &ScopePath,
        mut on_reference: impl FnMut(),
    ) -> Option<Type> {
        let result_types = self.types_in_scope(result_scope);
        let frozen_imports = HashMap::default();
        let types = self.frozen_types(&frozen_imports);
        let mut receiver_type = types.resolve_alias(receiver);
        // Test-only headroom catches a stalled walk, including nested receiver queries;
        // production inference has no corresponding counter or supported-depth cutoff.
        #[cfg(test)]
        let mut remaining = 16384;
        while let Type::Reference(reference) = values::strip(receiver_type) {
            #[cfg(test)]
            {
                assert!(remaining > 0, "method inference must advance through its finite reference layers");
                remaining -= 1;
            }
            on_reference();
            receiver_type = types.resolve_alias(&reference.elem);
        }
        if let Some(ty) = self.inferred_iterator_method_type(call, receiver, receiver_type, scope, &types, &result_types) {
            return Some(ty);
        }
        if let Some(ty) = Self::standard_file_method_type(call, receiver_type, &types, &result_types) {
            return Some(ty);
        }
        if matches!(call.method.to_string().as_str(), "last" | "last_mut")
            && call.args.is_empty()
            && types
                .unshadowed_type_path(receiver_type)
                .is_some_and(|path| path.iter().map(String::as_str).eq(["syn", "punctuated", "Punctuated"]))
        {
            let item = types.payload(receiver_type, 0)?;
            let option = result_types.standard_type("option", "Option", &["std", "core"])?;
            return Some(if call.method == "last_mut" {
                syn::parse_quote!(#option<&mut #item>)
            } else {
                syn::parse_quote!(#option<&#item>)
            });
        }
        if call.args.is_empty()
            && call.method == "as_str"
            && (types.supports_string_api(receiver_type)
                || types.unshadowed_type_path(receiver_type).is_some_and(|path| {
                    matches!(path.as_slice(), [root, module, name]
                        if matches!(root.as_str(), "std" | "core") && module == "str" && name == "Chars")
                }))
        {
            return result_types
                .standard_type("primitive", "str", &["core", "std"])
                .map(|ty| syn::parse_quote!(&#ty));
        }
        if types.unshadowed_type_path(receiver).is_some_and(|path| {
            matches!(path.as_slice(),
                [root, module, name] if matches!(root.as_str(), "std" | "core") && module == "time" && name == "Instant")
        }) && matches!(
            call.method.to_string().as_str(),
            "elapsed" | "duration_since" | "saturating_duration_since"
        ) {
            return result_types.standard_type("time", "Duration", &["std", "core"]);
        }
        if types.unshadowed_type_path(receiver_type).is_some_and(|path| {
            matches!(path.as_slice(),
                [root, module, name] if matches!(root.as_str(), "std" | "core") && module == "time" && name == "Duration")
        }) && matches!(
            call.method.to_string().as_str(),
            "mul_f32" | "mul_f64" | "div_f32" | "div_f64" | "saturating_add" | "saturating_sub" | "saturating_mul"
        ) {
            return result_types.standard_type("time", "Duration", &["std", "core"]);
        }
        if types.supports_result_api(receiver)
            && matches!(call.method.to_string().as_str(), "map" | "map_err" | "and_then" | "or_else")
            && call.args.len() == 1
        {
            return result_types
                .standard_type("result", "Result", &["std", "core"])
                .map(|ty| syn::parse_quote!(#ty<_, _>));
        }
        if matches!(
            call.method.to_string().as_str(),
            "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else"
        ) && (types.supports_option_api(receiver) || types.supports_result_api(receiver))
        {
            return types.payload(receiver, 0).map(std::borrow::Cow::into_owned);
        }
        if matches!(call.method.to_string().as_str(), "to_owned" | "to_string")
            && call.args.is_empty()
            && (types.supports_str_reference(receiver) || types.supports_string_api(receiver_type))
        {
            return result_types.standard_type("string", "String", &["std", "alloc"]);
        }
        None
    }

    fn inferred_iterator_method_type(
        &self,
        call: &ExprMethodCall,
        receiver: &Type,
        receiver_type: &Type,
        scope: &ScopePath,
        types: &Types<'_>,
        result_types: &Types<'_>,
    ) -> Option<Type> {
        if matches!(call.method.to_string().as_str(), "iter" | "iter_mut") && call.args.is_empty() {
            let element = match values::strip(receiver_type) {
                Type::Slice(slice) => Some((*slice.elem).clone()),
                Type::Array(array) => Some((*array.elem).clone()),
                _ if types.supports_collection_api(receiver_type) && types.standard_type_name(receiver_type).as_deref() == Some("Vec") => {
                    types.payload(receiver_type, 0).map(std::borrow::Cow::into_owned)
                }
                _ => None,
            };
            if let Some(element) = element {
                let iterator = if call.method == "iter_mut" { "IterMut" } else { "Iter" };
                return result_types
                    .standard_type("slice", iterator, &["std", "core"])
                    .map(|ty| syn::parse_quote!(#ty<'_, #element>));
            }
        }
        if call.method == "chars" && call.args.is_empty() && (types.supports_str_reference(receiver) || types.supports_string_api(receiver))
        {
            return result_types
                .standard_type("str", "Chars", &["std", "core"])
                .map(|ty| syn::parse_quote!(#ty<'_>));
        }
        if call.args.is_empty() && types.supports_primitive_type(receiver_type, "char") {
            let iterator = match call.method.to_string().as_str() {
                "to_uppercase" => Some("ToUppercase"),
                "to_lowercase" => Some("ToLowercase"),
                _ => None,
            };
            if let Some(iterator) = iterator {
                return result_types.standard_type("char", iterator, &["core", "std"]);
            }
        }
        if call.method == "collect"
            && call.args.is_empty()
            && self.implicit_prelude
            && self.inferred_iterator_item_in_scope(receiver, scope).is_some()
            && let Some(arguments) = &call.turbofish
            && let Some(GenericArgument::Type(ty)) = arguments.args.first()
        {
            return Some(result_types.frozen_type(ty));
        }
        if call.method == "next"
            && call.args.is_empty()
            && let Some(item) = self.inferred_iterator_item_in_scope(receiver, scope)
        {
            return result_types
                .standard_type("option", "Option", &["std", "core"])
                .map(|ty| syn::parse_quote!(#ty<#item>));
        }
        if call.method == "enumerate" && call.args.is_empty() && self.inferred_iterator_item_in_scope(receiver, scope).is_some() {
            return result_types
                .standard_type("iter", "Enumerate", &["std", "core"])
                .map(|ty| syn::parse_quote!(#ty<#receiver>));
        }
        if self.inferred_iterator_item_in_scope(receiver, scope).is_some() {
            let adapter = match call.method.to_string().as_str() {
                "skip" if call.args.len() == 1 => Some("Skip"),
                "take" if call.args.len() == 1 => Some("Take"),
                "rev" if call.args.is_empty() => Some("Rev"),
                _ => None,
            };
            if let Some(adapter) = adapter {
                return result_types
                    .standard_type("iter", adapter, &["std", "core"])
                    .map(|ty| syn::parse_quote!(#ty<#receiver>));
            }
        }
        None
    }

    fn standard_file_method_type(
        call: &ExprMethodCall,
        receiver: &Type,
        types: &types::Types<'_>,
        result_types: &types::Types<'_>,
    ) -> Option<Type> {
        if call.args.len() != 1
            || !types
                .unshadowed_type_path(receiver)
                .is_some_and(|path| path.iter().map(String::as_str).eq(["std", "fs", "OpenOptions"]))
        {
            return None;
        }
        match call.method.to_string().as_str() {
            "open" => {
                let file = result_types.standard_type("fs", "File", &["std"])?;
                Some(syn::parse_quote!(::std::result::Result<#file, ::std::io::Error>))
            }
            "read" | "write" | "append" | "truncate" | "create" | "create_new" => result_types
                .standard_type("fs", "OpenOptions", &["std"])
                .map(|ty| syn::parse_quote!(&mut #ty)),
            _ => None,
        }
    }

    #[cfg(test)]
    fn inferred_call_type(&self, expression: &Expr) -> Option<Type> {
        self.inferred_call_type_in_scope(expression, &self.scope_path)
    }

    fn inferred_call_type_in_scope(&self, expression: &Expr, scope: &ScopePath) -> Option<Type> {
        let Expr::Call(call) = expression else {
            return None;
        };
        if let Some(ty) = self.type_of_expression(&call.func)
            && let Some(output) = self.callable_output(ty, scope)
        {
            return Some(output);
        }
        if let Some(ty) = self.standard_constructor_type_in_scope(call, scope) {
            return Some(if self.constructor_uses_payload(call, scope) {
                ty
            } else {
                self.types_in_scope(scope).frozen_type(&ty)
            });
        }
        if let Expr::Path(path) = &*call.func
            && self.calls.structure(&path.path, scope, self.imports_in_scope(scope))
        {
            let path = &path.path;
            return Some(self.types_in_scope(scope).frozen_type(&syn::parse_quote!(#path)));
        }
        let path = called_path(&call.func)?;
        let mut segments = path.segments.iter().rev();
        let method = &
        // #[gamma::skip(try.propagate_to_unwrap, reason = "This is the FIRST reversed segments.next(), assigning method, not the later qualifier access. called_path supplies a nonempty parsed Path, so that first access cannot fail. The previous unqualified factory() oracle tests the untouched second access.", tag = "equivalent")]
        segments.next()?.ident;
        let qualifier = &segments.next()?.ident;
        if qualifier == "String"
            && method == "new"
            && !self.imports_in_scope(scope).contains_key("String")
            && !self.defaults.defines("String")
        {
            return Some(syn::parse_quote!(String));
        }
        let imported_from = imported_path(self.imports_in_scope(scope), qualifier);
        let chrono = imported_from.is_some_and(|path| path.first().is_some_and(|root| root == "chrono"));
        if qualifier == "Utc" && chrono && method == "now" {
            return syn::parse_str("chrono::DateTime").ok();
        }
        if qualifier == "DateTime" && chrono {
            return syn::parse_str("chrono::DateTime").ok();
        }
        if qualifier == "NaiveDateTime" && chrono {
            return syn::parse_str("chrono::NaiveDateTime").ok();
        }
        let mut owner = path.clone();
        let _method = owner.segments.pop();
        let owner = Type::Path(syn::TypePath {
            attrs: Vec::new(),
            qself: None,
            path: owner,
        });
        if let Some(owner) = self.types_in_scope(scope).unshadowed_type_path(&owner) {
            match owner.as_slice() {
                [root, module, name] if root == "std" && module == "time" && name == "Instant" && method == "now" => {
                    return Some(syn::parse_quote!(std::time::Instant));
                }
                [root, module, name] if root == "std" && module == "time" && name == "SystemTime" && method == "now" => {
                    return Some(syn::parse_quote!(std::time::SystemTime));
                }
                [root, module, name]
                    if matches!(root.as_str(), "std" | "core")
                        && module == "time"
                        && name == "Duration"
                        && matches!(
                            method.to_string().as_str(),
                            "new"
                                | "default"
                                | "from_secs"
                                | "from_millis"
                                | "from_micros"
                                | "from_nanos"
                                | "from_secs_f32"
                                | "from_secs_f64"
                        ) =>
                {
                    return Some(syn::parse_quote!(std::time::Duration));
                }
                _ => {}
            }
        }

        None
    }

    fn is_known_textual_or_temporal(&self, expression: &Expr) -> bool {
        self.inferred_expression_type(expression)
            .is_some_and(|ty| self.is_known_textual_or_temporal_type(&ty))
    }

    fn is_known_textual_or_temporal_type(&self, ty: &Type) -> bool {
        let types = Types {
            abstracts: &self.generics,
            defaulted: &self.defaulted,
            imports: self.current_imports(),
            defaults: self.defaults,
            aliases: Some(self.current_aliases()),
            self_type: self.impl_self_type.as_ref(),
            self_associated:
            // #[gamma::skip(option.some_to_none, reason = "The local Types values in these helpers are used only through resolve_alias. That method reads aliases, imports, abstracts and defaulted, never self_associated. Clearing this otherwise-unused field cannot affect textual/temporal or first() evidence.", tag = "equivalent")]
            Some(&self.impl_self_associated),
        };
        let ty = types.resolve_alias(ty);

        match values::strip(ty) {
            Type::Reference(reference) => values::is_str(&reference.elem),
            Type::Path(path) => {
                let standard_option =
                    (path.path.is_ident("Option") && !self.current_imports().contains_key("Option") && !self.defaults.defines("Option"))
                        || standard_type_path(&path.path, self.current_imports(), "Option", &["std", "option"])
                        || standard_type_path(&path.path, self.current_imports(), "Option", &["core", "option"]);

                (path.path.is_ident("String") && !self.current_imports().contains_key("String") && !self.defaults.defines("String"))
                    || standard_type_path(&path.path, self.current_imports(), "String", &["std", "string"])
                    || standard_type_path(&path.path, self.current_imports(), "String", &["alloc", "string"])
                    || standard_type_path(&path.path, self.current_imports(), "OsString", &["std", "ffi"])
                    || standard_type_path(&path.path, self.current_imports(), "PathBuf", &["std", "path"])
                    ||
                    // #[gamma::skip(collection.reverse_array, reason = "These arrays are consumed only by any over pure standard_type_path membership checks. Reversing their names changes evaluation order, not the boolean answer.", tag = "equivalent")]
                    ["Instant", "SystemTime", "Duration"]
                        .iter()
                        .any(|name| standard_type_path(&path.path, self.current_imports(), name, &["std", "time"]))
                    || standard_type_path(&path.path, self.current_imports(), "Duration", &["core", "time"])
                    ||
                    // #[gamma::skip(collection.reverse_array, reason = "These arrays are consumed only by any over pure standard_type_path membership checks. Reversing their names changes evaluation order, not the boolean answer.", tag = "equivalent")]
                    ["DateTime", "NaiveDateTime"]
                        .iter()
                        .any(|name| standard_type_path(&path.path, self.current_imports(), name, &["chrono"]))
                    || standard_option
            }
            _ => false,
        }
    }

    fn is_known_temporal(&self, expression: &Expr) -> bool {
        let inferred;
        let ty = if let Some(ty) = self.type_of_expression(expression) {
            ty
        } else if let Some(ty) = self.inferred_expression_type(expression) {
            inferred = ty;
            &inferred
        } else {
            return false;
        };
        let types = Types {
            abstracts: &self.generics,
            defaulted: &self.defaulted,
            imports: self.current_imports(),
            defaults: self.defaults,
            aliases: Some(self.current_aliases()),
            self_type: self.impl_self_type.as_ref(),
            self_associated:
            // #[gamma::skip(option.some_to_none, reason = "The local Types values in these helpers are used only through resolve_alias. That method reads aliases, imports, abstracts and defaulted, never self_associated. Clearing this otherwise-unused field cannot affect textual/temporal or first() evidence.", tag = "equivalent")]
            Some(&self.impl_self_associated),
        };
        let Type::Path(path) = values::strip(types.resolve_alias(ty)) else {
            return false;
        };

        // #[gamma::skip(collection.reverse_array, reason = "These arrays are consumed only by any over pure standard_type_path membership checks. Reversing their names changes evaluation order, not the boolean answer.", tag = "equivalent")]
        ["Instant", "SystemTime", "Duration"]
            .iter()
            .any(|name| standard_type_path(&path.path, self.current_imports(), name, &["std", "time"]))
            || standard_type_path(&path.path, self.current_imports(), "Duration", &["core", "time"])
            ||
            // #[gamma::skip(collection.reverse_array, reason = "These arrays are consumed only by any over pure standard_type_path membership checks. Reversing their names changes evaluation order, not the boolean answer.", tag = "equivalent")]
            ["DateTime", "NaiveDateTime"]
                .iter()
                .any(|name| standard_type_path(&path.path, self.current_imports(), name, &["chrono"]))
    }

    fn is_known_unsigned(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Path(path) => path.path.get_ident().is_some_and(|ident| {
                let name = ident.to_string();
                self.binding_types
                    .get(&name)
                    .is_some_and(|binding| is_unsigned_binding(&binding.ty))
                    || self.inferred_unsigned.contains(&name)
            }),
            Expr::Field(field) => match &field.member {
                Member::Named(name) => self
                    .declared_types
                    .get(&name.to_string())
                    .and_then(Option::as_ref)
                    .is_some_and(is_unsigned_binding),
                Member::Unnamed(_) => false,
            },
            Expr::Cast(cast) => is_unsigned_binding(&cast.ty),
            Expr::Call(call) => {
                callee_type(&call.func).is_some_and(|name| is_unsigned_type_name(&name))
                    || self.type_of_expression(expression).is_some_and(is_unsigned_binding)
            }
            Expr::Paren(paren) => self.is_known_unsigned(&paren.expr),
            Expr::Group(group) => self.is_known_unsigned(&group.expr),
            _ => false,
        }
    }

    fn is_known_signed(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Path(_) | Expr::Field(_) | Expr::Cast(_) | Expr::Call(_) | Expr::Binary(_) => self
                .type_of_expression(expression)
                .is_some_and(|ty| self.types().supports_primitive_kind(ty, Kind::Signed)),
            Expr::Paren(paren) => self.is_known_signed(&paren.expr),
            Expr::Group(group) => self.is_known_signed(&group.expr),
            _ => false,
        }
    }

    fn receiver_has_first(&self, expression: &Expr) -> bool {
        let Some(ty) = self.type_of_expression(expression) else {
            return false;
        };
        let types = Types {
            abstracts: &self.generics,
            defaulted: &self.defaulted,
            imports: self.current_imports(),
            defaults: self.defaults,
            aliases: Some(self.current_aliases()),
            self_type: self.impl_self_type.as_ref(),
            self_associated:
            // #[gamma::skip(option.some_to_none, reason = "The local Types values in these helpers are used only through resolve_alias. That method reads aliases, imports, abstracts and defaulted, never self_associated. Clearing this otherwise-unused field cannot affect textual/temporal or first() evidence.", tag = "equivalent")]
            Some(&self.impl_self_associated),
        };

        type_has_first(types.resolve_alias(ty))
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn protect_let_else_tail(&mut self, diverge: &Expr) {
        if let Expr::Block(block) = diverge
            && let Some(statement) = active_statements(&block.block, self.cfg).next_back()
        {
            self.undeletable_statements.push(statement.extent().byte_range());
        }
    }

    fn visit_let_else_diverge(&mut self, diverge: &Expr) {
        let statements_outer = self.undeletable_statements.len();
        self.protect_let_else_tail(diverge);
        let loops_outer = self.value_required_loops.len();
        value_position_loop_spans(self.cfg, diverge, &mut self.value_required_loops);
        self.visit_expr(diverge);
        self.value_required_loops.truncate(loops_outer);
        self.undeletable_statements.truncate(statements_outer);
    }

    /// Offers the perturbations for an expression the surrounding code has already typed.
    ///
    /// A `return` inside a function whose signature says it yields a number needs no inference:
    /// the signature settles the question, and settles it better than this file could.
    fn perturb_with_confidence(&mut self, expression: &Expr, floating: bool, confidence: Confidence) {
        // Both emissions below repeat their own selection checks.
        // #[gamma::skip(cond.always_false, reason = "emit rejects both perturbations when neither mutator is selected")]
        if !self.wants("expr.increment") && !self.wants("expr.decrement") {
            return;
        }
        if self.inferred_expression_type(expression).is_some_and(|ty| {
            let imports = HashMap::default();
            let types = self.frozen_types(&imports);
            matches!(values::strip(types.resolve_alias(&ty)), Type::Reference(reference)
                if matches!(types.primitive_kind(&reference.elem), Kind::Signed | Kind::Unsigned | Kind::Float)
                    && types.supports_primitive_kind(&reference.elem, types.primitive_kind(&reference.elem)))
        }) {
            return;
        }

        // A divergent expression -- `return`, a never-returning macro, a breakless `loop`, an
        // all-diverging `if` or `match` -- has type `!` and so passes the signature-only numeric
        // proof, but its value is never reached: `(return 5) + 1` returns before the `+ 1` runs, so
        // both perturbations behave exactly like the original and survive every test. See `diverges`.
        if diverges(self.cfg, expression) {
            return;
        }

        if is_capacity_result(expression) {
            return;
        }

        let span = expression.extent();
        let text = self.text_of(span);

        // #[gamma::skip(cond.always_false, reason = "empty text means the span is unmapped or the file was artificially truncated, so there is no site to perturb")]
        if text.is_empty() {
            return;
        }

        // Parenthesized because the expression may bind more loosely than the addition, and
        // because the result is spliced into whatever position the original held.
        let unit = if floating { "1.0" } else { "1" };
        let inferred_reduction = needs_expected_numeric_type(self.cfg, expression);
        let incremented = if inferred_reduction {
            format_compact!("::gamma_rt::increment({text})")
        } else {
            format_compact!("({text}) + {unit}")
        };
        let decremented = if inferred_reduction {
            format_compact!("::gamma_rt::decrement({text})")
        } else {
            format_compact!("({text}) - {unit}")
        };

        self.emit_at_conditionally(
            "expr.increment",
            span.byte_range(),
            incremented,
            0,
            Shape::Expr,
            confidence,
            self.confidence_is_selected("expr.increment", confidence) && !self.unsupported_range_unit(expression, "+"),
        );
        self.emit_at_conditionally(
            "expr.decrement",
            span.byte_range(),
            decremented,
            1,
            Shape::Expr,
            confidence,
            self.confidence_is_selected("expr.decrement", confidence) && !self.unsupported_range_unit(expression, "-"),
        );
    }

    /// Classifies the evidence that made [`Self::is_known_numeric`] accept an expression.
    fn numeric_confidence(&self, expression: &Expr) -> Confidence {
        if self
            .type_of_expression(expression)
            .is_some_and(|ty| is_numeric_binding(self.types().resolve_alias(ty)))
        {
            return
            // #[gamma::skip(return_value.default, reason = "Confidence declares Proven as its #[default] variant in confidence.rs. Replacing this exact Confidence::Proven value with Default::default() preserves the value.", tag = "equivalent")]
            Confidence::Proven;
        }

        match expression {
            Expr::Unary(unary) if matches!(unary.op, UnOp::Neg(_)) => {
                if self
                    .type_of_expression(&unary.expr)
                    .is_some_and(|ty| is_numeric_binding(self.types().resolve_alias(ty)))
                    || is_numeric_literal_expression(&unary.expr)
                {
                    Confidence::Proven
                } else {
                    Confidence::Optimistic
                }
            }
            Expr::MethodCall(call) if
            // #[gamma::skip(match_guard.always_true, reason = "Every primitive_numeric_method, collection/iterator/textual numeric result method, and temporal numeric method checked inside this numeric_confidence arm is already in returns_numeric. A method newly admitted by an always-true arm guard therefore reaches Optimistic, the same answer as the original fallback.", tag = "equivalent")]
            returns_numeric(&call.method.to_string()) => {
                let receiver_type = self.type_of_expression(&call.receiver);
                let method = call.method.to_string();
                let collection_result = matches!(method.as_str(), "len" | "capacity")
                    && receiver_type
                        .is_some_and(|ty| self.type_has_standard_iterator_methods(ty, self.imports_of_expression(&call.receiver)));
                let iterator_result = method == "count" && self.is_iterator_receiver(&call.receiver);
                let temporal_receiver = self.is_known_temporal(&call.receiver);
                let textual_result = matches!(method.as_str(), "len" | "capacity")
                    && !temporal_receiver
                    && self.is_known_textual_or_temporal(&call.receiver);
                let temporal_result = temporal_receiver
                    && matches!(
                        method.as_str(),
                        "as_millis"
                            | "as_micros"
                            | "as_nanos"
                            | "as_secs"
                            | "as_secs_f32"
                            | "as_secs_f64"
                            | "subsec_millis"
                            | "subsec_nanos"
                            | "elapsed_secs"
                    );
                if receiver_type
                    .map(|ty| self.types().primitive_kind(ty))
                    .is_some_and(|kind| primitive_numeric_method(&method, kind))
                    || collection_result
                    || iterator_result
                    || textual_result
                    || temporal_result
                {
                    Confidence::Proven
                } else {
                    Confidence::Optimistic
                }
            }
            Expr::Call(call) if numeric_associated_call(call) => {
                if self.is_primitive_numeric_associated_call(call) {
                    Confidence::Proven
                } else {
                    Confidence::Optimistic
                }
            }
            Expr::Path(path) if path.qself.is_none() => {
                let exact = path.path.segments.last().is_some_and(|segment| {
                    let name = segment.ident.to_string();
                    self.is_primitive_constant(&path.path)
                        || path
                            .path
                            .get_ident()
                            .is_some_and(|_| self.constants.get(&name).copied().unwrap_or(false))
                        || path
                            .path
                            .get_ident()
                            .and_then(|ident| self.binding_types.get(&ident.to_string()))
                            .is_some_and(|binding| is_numeric_binding(&binding.ty))
                });
                if exact { Confidence::Proven } else { Confidence::Optimistic }
            }

            Expr::Paren(paren) => self.numeric_confidence(&paren.expr),
            _ => Confidence::Optimistic,
        }
    }

    fn is_primitive_numeric_associated_call(&self, call: &ExprCall) -> bool {
        let Expr::Path(path) = &*call.func else {
            return false;
        };
        if path.qself.is_some() {
            return false;
        }
        let mut qualifier = path.path.clone();
        let _function = qualifier.segments.pop();
        if
        // #[gamma::skip(cond.always_false, reason = "An unqualified call leaves an empty qualifier after removing its function name. Without the early return, supports_primitive_kind receives that empty Type::Path and returns false for every primitive kind, preserving the original false answer.", tag = "equivalent")]
        qualifier.segments.is_empty() {
            return false;
        }
        let ty = Type::Path(syn::TypePath {
            attrs: Vec::new(),
            qself: None,
            path: qualifier,
        });
        let types = self.types();

        // #[gamma::skip(collection.reverse_array, reason = "any performs pure primitive-kind membership checks; the order of the three kinds cannot change the answer")]
        [Kind::Signed, Kind::Unsigned, Kind::Float]
            .into_iter()
            .any(|kind| types.supports_primitive_kind(&ty, kind))
    }

    /// Returns whether the source positively says an expression is a number.
    ///
    /// Without type resolution this can only read what the source wrote down, so it is an
    /// allowlist rather than an attempt to rule out everything that is not a number. The default
    /// answer is no. That default is measured rather than assumed: guessing yes wherever nothing
    /// contradicts it makes three of every four perturbed mutants fail to compile, and those two
    /// operators alone then account for more than three quarters of the unviable population. Every
    /// withdrawal costs a share of a rollback round, which is a full rebuild of the instrumented
    /// tree.
    ///
    /// The trade is real in both directions, which is why the inference beneath this is worth its
    /// weight: a perturbation withheld on a value that was a number is a question never asked. The
    /// answer is to widen what the source is read for -- parameters, annotated and inferred
    /// locals, struct fields, casts, arithmetic, and methods whose names fix their return type --
    /// rather than to keep guessing where it says nothing at all.
    ///
    /// A literal answers no despite plainly being a number, because the literal family already
    /// perturbs it and offering both would pay twice for one question.
    fn is_known_numeric(&self, expression: &Expr) -> bool {
        match expression {
            // `x as usize` writes the type at the use site, which is as good as an annotation.
            Expr::Cast(cast) => is_numeric_binding(&cast.ty),

            // `-x` is a number. `!x` is a bool or a bitwise complement, and `*x` may be anything.
            Expr::Unary(unary) => matches!(unary.op, UnOp::Neg(_)),

            Expr::Binary(binary) if self.is_known_textual_or_temporal(&binary.left) || self.is_known_textual_or_temporal(&binary.right) => {
                false
            }

            Expr::Binary(binary) => match binary.op {
                // Nothing in wide use subtracts, multiplies, divides or takes a remainder of
                // anything but a number.
                BinOp::Sub(_) | BinOp::Mul(_) | BinOp::Div(_) | BinOp::Rem(_) => true,

                // `String + &str` is addition too, so this one operator has to look at what it is
                // adding. Either side being a number settles it, because the two must agree.
                BinOp::Add(_) => self.is_known_numeric(&binary.left) || self.is_known_numeric(&binary.right),

                _ => false,
            },

            Expr::Path(path) if path.qself.is_none() => {
                let last = path.path.segments.last().is_some_and(|segment| {
                    let name = segment.ident.to_string();

                    // A declaration is exact evidence in either direction. For constants declared
                    // elsewhere, only a numeric type qualifier is enough: `usize::MAX` says what
                    // it is, while `FmtSpan::NONE` and `DateTime::UNIX_EPOCH` do not.
                    self.is_primitive_constant(&path.path)
                        || path
                            .path
                            .get_ident()
                            .is_some_and(|_| self.constants.get(&name).copied().unwrap_or(false))
                });

                last || Self::has_numeric_qualifier(&path.path)
                    || path.path.get_ident().is_some_and(|ident| {
                        let name = ident.to_string();

                        self.bindings.get(&name).map_or_else(
                            || {
                                // #[gamma::skip(logical.or_remove_right, reason = "The earlier last-segment expression already includes is_primitive_constant(path). If that predicate is true it short-circuits the whole return before the later binding fallback; if false, the repeated primitive-constant disjunct in that fallback is false.", tag = "equivalent")]
                                self.numeric_evidence.numeric.contains(&path.extent().byte_range())
                                    || path.path.get_ident().is_some_and(|_| self.is_primitive_constant(&path.path))
                            },
                            |binding| binding.numeric,
                        )
                    })
            }

            // A method whose name fixes its return type across the ecosystem says what it yields
            // more reliably than any inference here could.
            Expr::MethodCall(call) => {
                let method = call.method.to_string();
                if ident_returns_float(&call.method) {
                    self.is_known_temporal(&call.receiver)
                } else {
                    returns_numeric(&method)
                }
            }

            // `usize::from(..)`, `u64::try_from(..).unwrap()`: the type is written at the call
            // site, so there is nothing to guess.
            Expr::Call(call) => {
                callee_type(&call.func).is_some_and(|name| supports_unit_arithmetic_type(&name) || name.starts_with("NonZero"))
                    || self.type_of_expression(expression).is_some_and(is_numeric_binding)
            }

            // A field's type is written in the `struct` that declares it, which the pre-pass read.
            Expr::Field(field) => match &field.member {
                Member::Named(name) => {
                    let name = name.to_string();

                    self.fields
                        .get(&name)
                        .copied()
                        .unwrap_or_else(|| self.numeric_uses.fields.contains(&name))
                }
                Member::Unnamed(_) => false,
            },

            Expr::Paren(paren) => self.is_known_numeric(&paren.expr),

            _ => false,
        }
    }

    fn has_numeric_qualifier(path: &syn::Path) -> bool {
        path.segments.iter().rev().nth(1).is_some_and(|segment| {
            let name = segment.ident.to_string();
            supports_unit_arithmetic_type(&name) || name.starts_with("NonZero")
        })
    }

    /// Offers the perturbations for every argument of a call, unless the callee is one whose
    /// arguments are a performance decision rather than a behavioural one.
    fn perturb_arguments(&mut self, callee: Option<&str>, args: &Punctuated<Expr, Comma>) {
        if callee.is_some_and(is_capacity_call) {
            return;
        }

        for argument in args {
            if !self.skipped(expr_attrs(argument)) {
                self.perturb(argument);
            }
        }
    }

    /// Returns whether an item's attributes take it out of the population entirely.
    ///
    /// Two unrelated reasons land here: the item is test code, or it is behind a configuration
    /// predicate that does not hold for this build. Both mean the same thing to the collector —
    /// do not descend — so they are asked together at every place that can be entered.
    fn skipped(&self, attrs: &[Attribute]) -> bool {
        self.cfg.skip_gate(attrs)
    }

    /// Runs `body`, treating everything it visits as inert when `constant` holds.
    ///
    /// A guard is a function call, which const contexts disallow; mutants generated there would
    /// never compile and end up withdrawn as noise instead of measuring anything.
    fn in_const<T>(&mut self, constant: bool, body: impl FnOnce(&mut Self) -> T) -> T {
        if constant { self.inert(body) } else { body(self) }
    }

    /// Runs `body` with generic bounds and declaration scopes recorded.
    fn with_defaulted_parameters<T>(&mut self, generics: &Generics, body: impl FnOnce(&mut Self) -> T) -> T {
        let depth = self.defaulted.len();
        let declaration_depth = self.generic_declarations.len();
        let const_depth = self.const_parameters.len();
        let iterator_depth = self.iterator_bounded.len();
        let reader_depth = self.reader_bounded.len();
        let names = standard_defaulted_parameters(generics, &self.declarations.paths);
        let iterators = Types::standard_iterator_bounded_parameters(generics, self.current_imports());

        self.defaulted.extend(names);
        self.generic_declarations.extend(
            generics
                .type_params()
                .map(|parameter| (parameter.ident.to_string(), self.scope_path.clone())),
        );
        self.const_parameters
            .extend(generics.const_params().map(|parameter| parameter.ident.to_string()));
        self.iterator_bounded.extend(iterators);
        self.reader_bounded
            .extend(Types::standard_reader_bounded_parameters(generics, self.current_imports()));

        let result = body(self);

        self.defaulted.truncate(depth);
        self.generic_declarations.truncate(declaration_depth);
        self.const_parameters.truncate(const_depth);
        self.iterator_bounded.truncate(iterator_depth);
        self.reader_bounded.truncate(reader_depth);
        result
    }

    /// Runs `body` with function-local generic evidence isolated from an enclosing function.
    fn with_function_parameters<T>(&mut self, generics: &Generics, body: impl FnOnce(&mut Self) -> T) -> T {
        let outer_boundary = self.function_bound_depth;
        let (inherited_depth, reader_depth) = outer_boundary.unwrap_or((self.iterator_bounded.len(), self.reader_bounded.len()));
        let hidden = self.iterator_bounded.split_off(inherited_depth);
        let hidden_readers = self.reader_bounded.split_off(reader_depth);
        self.function_bound_depth = Some((inherited_depth, reader_depth));

        let result = self.with_defaulted_parameters(generics, body);

        self.iterator_bounded.extend(hidden);
        self.reader_bounded.extend(hidden_readers);
        self.function_bound_depth = outer_boundary;
        result
    }

    /// Runs `body` with the enclosing function's return type recorded.
    ///
    /// Restored rather than cleared afterwards, because a nested function inside a body must not
    /// leave the outer one's `return` expressions looking like its own.
    fn in_function<T>(&mut self, sig: &Signature, body: impl FnOnce(&mut Self) -> T) -> T {
        let outer_ownership_generics = replace(&mut self.ownership_generics, ownership::unbounded_parameters(&sig.generics));
        let outer = self.numeric_return;
        let outer_unsigned = self.unsigned_return;
        let outer_error = self.foreign_error_return;
        let outer_expected = self.expected_return.take();
        let generic_depth = self.generics.len();

        self.generics
            .extend(undefaulted_parameters(&sig.generics, &self.declarations.paths));

        self.numeric_return = is_numeric_return(&sig.output);
        self.expected_return = return_type(&sig.output).cloned();
        self.unsigned_return = match &sig.output {
            ReturnType::Type(_, ty) if is_unsigned_binding(ty) => UnsignedReturn::BodyPending,
            _other => UnsignedReturn::Other,
        };
        self.foreign_error_return = returns_undefaultable_error(
            &sig.output,
            &Types {
                abstracts: &self.generics,
                defaulted: &self.defaulted,
                imports: self.current_imports(),
                defaults: self.defaults,
                aliases: Some(self.current_aliases()),
                self_type: self.impl_self_type.as_ref(),
                self_associated: Some(&self.impl_self_associated),
            },
        );

        // Saved and restored rather than cleared, because a function defined inside another one
        // cannot see the outer function's locals and must not be allowed to reason from them. The
        // maps are swapped out whole, so the undo entries the parameters and the body record refer
        // to a map that is thrown away — they are discarded on the way out rather than replayed.
        let mark = self.undo.len();
        let outer_bindings = take(&mut self.bindings);
        let outer_binding_types = take(&mut self.binding_types);
        let outer_inferred_unsigned = take(&mut self.inferred_unsigned);
        let outer_inferred_floating = take(&mut self.inferred_floating);
        let outer_parameter_types = take(&mut self.parameter_types);
        let outer_parameter_scope = replace(&mut self.parameter_scope, self.scope_path.clone());
        let outer_deferred = take(&mut self.deferred);
        let outer_resource_iterators = take(&mut self.resource_iterators);

        for input in &sig.inputs {
            let typed = match input {
                FnArg::Receiver(receiver) => {
                    if let Some(ty) = self.impl_self_type.clone().and_then(|ty| impl_receiver_type(receiver, ty)) {
                        self.bind_type_with_trust("self".into(), ty, true);
                    }
                    continue;
                }
                FnArg::Typed(typed) => typed,
            };

            if let Pat::Ident(ident) = &*typed.pat {
                self.bind(ident.ident.to_string(), is_numeric_binding(&typed.ty));
                self.bind_type_with_trust(
                    ident.ident.to_string(),
                    (*typed.ty).clone(),
                    ident.by_ref.is_none() && ident.subpat.is_none(),
                );
                let _previous = self.parameter_types.insert(ident.ident.to_string(), (*typed.ty).clone());
            } else {
                self.bind_pattern(&typed.pat, Some(&typed.ty));
            }
        }

        let result = body(self);

        self.bindings = outer_bindings;
        self.binding_types = outer_binding_types;
        self.inferred_unsigned = outer_inferred_unsigned;
        self.inferred_floating = outer_inferred_floating;
        self.parameter_types = outer_parameter_types;
        self.parameter_scope = outer_parameter_scope;
        self.deferred = outer_deferred;
        self.resource_iterators = outer_resource_iterators;
        self.undo.truncate(mark);
        self.numeric_return = outer;
        self.unsigned_return = outer_unsigned;
        self.foreign_error_return = outer_error;
        self.expected_return = outer_expected;
        self.generics.truncate(generic_depth);
        self.ownership_generics = outer_ownership_generics;
        result
    }

    /// Runs `body` with the return context of a closure or async block.
    ///
    /// A closure's explicit return type is authoritative. An inferred closure or async block has
    /// its own return type, but the syntax does not reveal any return-sensitive properties.
    fn in_nested_return_context<T>(&mut self, output: Option<&ReturnType>, body: impl FnOnce(&mut Self) -> T) -> T {
        let outer_numeric = self.numeric_return;
        let outer_unsigned = self.unsigned_return;
        let outer_error = self.foreign_error_return;
        let outer_expected = self.expected_return.take();

        self.numeric_return = output.is_some_and(is_numeric_return);
        self.expected_return = output.and_then(return_type).cloned();
        self.unsigned_return = match output {
            Some(ReturnType::Type(_, ty)) if is_unsigned_binding(ty) => UnsignedReturn::BodyPending,
            _other => UnsignedReturn::Other,
        };
        self.foreign_error_return = match output {
            Some(output @ ReturnType::Type(_, _)) => returns_undefaultable_error(
                output,
                &Types {
                    abstracts: &[],
                    defaulted: &self.defaulted,
                    imports: self.current_imports(),
                    defaults: self.defaults,
                    aliases: Some(self.current_aliases()),
                    self_type: self.impl_self_type.as_ref(),
                    self_associated: Some(&self.impl_self_associated),
                },
            ),
            Some(ReturnType::Default) | None => true,
        };

        let result = body(self);

        self.numeric_return = outer_numeric;
        self.unsigned_return = outer_unsigned;
        self.foreign_error_return = outer_error;
        self.expected_return = outer_expected;
        result
    }

    /// Visits an expression while marking zeros in its value-producing positions as unsigned-only.
    fn in_unsigned_expression<T>(&mut self, expression: &Expr, body: impl FnOnce(&mut Self) -> T) -> T {
        let outer = self.unsigned_zeros.len();
        unsigned_zero_spans(self.cfg, expression, &mut self.unsigned_zeros);
        let result = body(self);
        self.unsigned_zeros.truncate(outer);
        result
    }

    /// Visits an expression while marking zeros in its value-producing positions as signed.
    fn in_signed_expression<T>(&mut self, expression: &Expr, body: impl FnOnce(&mut Self) -> T) -> T {
        let outer = self.signed_zeros.len();
        unsigned_zero_spans(self.cfg, expression, &mut self.signed_zeros);
        let result = body(self);
        self.signed_zeros.truncate(outer);
        result
    }

    /// Visits an expression with replacement validity read from its explicit expected type.
    fn in_typed_expression<T>(&mut self, expression: &Expr, expected: &Type, body: impl FnOnce(&mut Self) -> T) -> T {
        if self.types().supports_primitive_kind(expected, Kind::Unsigned) {
            return self.in_unsigned_expression(expression, |collector| {
                collector.in_typed_expression_inner(expression, expected, body)
            });
        }
        if self.types().supports_primitive_kind(expected, Kind::Signed) {
            return self.in_signed_expression(expression, |collector| {
                collector.in_typed_expression_inner(expression, expected, body)
            });
        }
        self.in_typed_expression_inner(expression, expected, body)
    }

    fn in_typed_expression_inner<T>(&mut self, expression: &Expr, expected: &Type, body: impl FnOnce(&mut Self) -> T) -> T {
        self.boolean_expression(expression, expected);

        let outer = self.admissible_defaults.len();
        let reusable_outer = self.reusable_payloads.len();
        let statements_outer = self.undeletable_statements.len();
        let loops_outer = self.value_required_loops.len();
        if !matches!(resolve_type(expected), Kind::Unit) {
            value_position_loop_spans(self.cfg, expression, &mut self.value_required_loops);
            mandatory_tail_statements(self.cfg, expression, &mut self.undeletable_statements);
        }
        let imports = if
        // #[gamma::skip(cond.always_false, reason = "Indexes::Walk writes root imports to root_imports, reserving scope_imports entries for scopes after pushing a module or block ID. No empty scope_imports key is inserted by canonicalization or annotation. Looking up the empty scope therefore falls back to the same root_imports reference selected by the original is_empty branch.", tag = "equivalent")]
        self.scope_path.is_empty() {
            &self.root_imports
        } else {
            self.scope_imports.get(&self.scope_path).unwrap_or(&self.root_imports)
        };
        let aliases = self.scope_aliases.get(&self.scope_path).unwrap_or(&self.aliases);
        admissible_default_spans(
            self.cfg,
            expression,
            expected,
            &Types {
                abstracts: &self.generics,
                defaulted: &self.defaulted,
                imports,
                defaults: self.defaults,
                aliases: Some(aliases),
                self_type: self.impl_self_type.as_ref(),
                self_associated: Some(&self.impl_self_associated),
            },
            &mut self.admissible_defaults,
        );
        reusable_payload_spans(
            self.cfg,
            expression,
            expected,
            &Types {
                abstracts: &self.generics,
                defaulted: &self.defaulted,
                imports,
                defaults: self.defaults,
                aliases: Some(aliases),
                self_type: self.impl_self_type.as_ref(),
                self_associated:
                // #[gamma::skip(option.some_to_none, reason = "reusable_payload_spans emits entries only when copy_safe_payload also holds. That predicate admits NonZero or explicit-lifetime shared-reference syntax, neither of which has Default depending on Self associated-type substitution. Canonical type comparison and payload extraction do not consult self_associated. Dropping the associated map in this helper-only Types value cannot alter a reusable marker.", tag = "equivalent")]
                Some(&self.impl_self_associated),
            },
            &self.parameter_types,
            &mut self.reusable_payloads,
        );
        let result = body(self);
        self.admissible_defaults.truncate(outer);
        self.reusable_payloads.truncate(reusable_outer);
        self.undeletable_statements.truncate(statements_outer);
        self.value_required_loops.truncate(loops_outer);
        result
    }

    /// Visits a function body with its trailing expression checked against the declared return type.
    fn in_typed_block<T>(&mut self, block: &Block, expected: &Type, body: impl FnOnce(&mut Self) -> T) -> T {
        let mut statements = active_statements(block, self.cfg);
        let last = statements.next_back();
        let Some(Stmt::Expr(tail, None)) = last else {
            let outer = self.undeletable_statements.len();
            let types = self.types();
            let expected = types.resolve_alias(expected);
            if statements.all(nondiverging_statement)
                && (matches!(expected, Type::Never(_)) || !matches!(resolve_type(expected), Kind::Unit | Kind::Unknown))
                && let Some(statement @ Stmt::Expr(_, Some(_))) = last
            {
                self.undeletable_statements.push(statement.extent().byte_range());
            }
            let result = body(self);
            self.undeletable_statements.truncate(outer);
            return result;
        };

        self.in_typed_expression(tail, expected, body)
    }

    /// Notes whether a `let` leaves its binding empty for a later assignment to settle.
    ///
    /// Declarations are seen in source order, so re-declaring a name with a value lifts an earlier
    /// deferral, which is what shadowing a deferred binding means.
    fn record_declaration(&mut self, local: &Local) {
        let Some(name) = declared_name(&local.pat) else {
            return;
        };

        // `insert`/`remove` report whether the name was already there, which is exactly the prior
        // state the enclosing block has to be able to put back.
        let was_present = if local.init.is_none() {
            !self.deferred.insert(name.clone())
        } else {
            self.deferred.remove(&name)
        };

        self.undo.push(Undo::Deferred(name, was_present));
    }

    /// Records a name's type evidence, remembering the value it displaces so the enclosing block
    /// can put it back on the way out.
    ///
    /// The one place `bindings` is written during traversal, so routing every write through here is
    /// what keeps the block's undo log complete. `true` means the source says the name holds a
    /// number; absent and `false` are treated alike, so an overwrite of one by the other still has
    /// to be recorded to be reversible.
    fn bind(&mut self, name: String, numeric: bool) {
        let prior = self.bindings.insert(
            name.clone(),
            LocalBinding {
                numeric,
                scope: self.scope_path.clone(),
            },
        );
        let floating = self.inferred_floating.remove(&name);
        self.undo.push(Undo::InferredFloating(name.clone(), floating));
        self.undo.push(Undo::Binding(name, prior));
    }

    fn bind_pattern(&mut self, pattern: &Pat, expected: Option<&Type>) {
        match pattern {
            Pat::Ident(ident) => {
                let name = ident.ident.to_string();
                self.bind(
                    name.clone(),
                    expected.map_or_else(
                        || self.numeric_evidence.numeric.contains(&ident.ident.span().byte_range()),
                        is_numeric_binding,
                    ),
                );
                if let Some(ty) = expected {
                    let ty = if ident.by_ref.is_some() {
                        syn::parse_quote!(&#ty)
                    } else {
                        ty.clone()
                    };
                    self.bind_type_with_trust(name, ty, false);
                } else if self.numeric_evidence.unsigned.contains(&ident.ident.span().byte_range()) {
                    self.bind_inferred_unsigned(name);
                } else {
                    self.bind_unknown_type(name);
                }
                if let Some((_, subpattern)) = &ident.subpat {
                    self.bind_pattern(subpattern, expected);
                }
            }
            Pat::Type(typed) => self.bind_pattern(&typed.pat, Some(&typed.ty)),
            Pat::TupleStruct(tuple) => {
                let payload = expected.and_then(|ty| self.standard_pattern_payload(&tuple.path, ty));
                for element in &tuple.elems {
                    self.bind_pattern(element, payload.as_ref().filter(|_| tuple.elems.len() == 1));
                }
            }
            Pat::Tuple(tuple) => {
                let mut expected = expected.map(values::strip);
                let mut reference: Option<&syn::TypeReference> = None;
                while let Some(Type::Reference(layer)) = expected {
                    // Match ergonomics dereferences every layer but sets one binding mode.
                    if reference.is_none_or(|prior| prior.mutability.is_some()) {
                        reference = Some(layer);
                    }
                    // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Each iteration must advance to the reference element; deleting this assignment leaves expected pointing at the same reference and stalls the loop.")]
                    expected = Some(values::strip(&layer.elem));
                }
                let tuple_type = match expected {
                    Some(Type::Tuple(tuple)) => Some(tuple),
                    _ => None,
                };
                let rest = tuple.elems.iter().position(|element| matches!(element, Pat::Rest(_)));
                for (index, element) in tuple.elems.iter().enumerate() {
                    let ty = tuple_type
                        .and_then(|types| {
                            let index = if rest.is_some_and(|rest|
                            // #[gamma::skip(relational.gt_to_ge, reason = "Changing index>rest to index>=rest changes only the type supplied to Pat::Rest itself. bind_pattern's fallback visits no identifiers for Pat::Rest and records nothing, regardless of its expected type. Every actual binding keeps its index.", tag = "equivalent")]
                            index > rest)
                            {
                                types.elems.len().checked_sub(tuple.elems.len() - index)?
                            } else {
                                index
                            };
                            types.elems.get(index)
                        })
                        .map(|ty| {
                            if let Some(reference) = reference {
                                let mut reference = reference.clone();
                                reference.elem = Box::new(ty.clone());
                                Type::Reference(reference)
                            } else {
                                ty.clone()
                            }
                        });
                    self.bind_pattern(element, ty.as_ref());
                }
            }
            Pat::Reference(reference) => {
                let expected = expected.and_then(|ty| match ty {
                    Type::Reference(reference) => Some(&*reference.elem),
                    _ => None,
                });
                self.bind_pattern(&reference.pat, expected);
            }
            _ => {
                struct Names(Vec<syn::Ident>);
                impl<'ast> Visit<'ast> for Names {
                    fn visit_pat_ident(&mut self, i: &'ast syn::PatIdent) {
                        self.0.push(i.ident.clone());
                        visit::visit_pat_ident(self, i);
                    }
                }
                let mut names = Names(Vec::new());
                names.visit_pat(pattern);
                for name in names.0 {
                    self.bind(name.to_string(), false);
                    self.bind_unknown_type(name.to_string());
                }
            }
        }
    }

    #[cfg(test)]
    fn bind_type(&mut self, name: String, ty: Type) {
        self.bind_type_with_trust(name, ty, true);
    }

    fn bind_type_with_trust(&mut self, name: String, ty: Type, resource_trusted: bool) {
        self.bind_type_with_imports(name, ty, resource_trusted, self.current_imports().clone());
    }

    fn bind_type_with_imports(&mut self, name: String, ty: Type, resource_trusted: bool, imports: HashMap<String, Option<Vec<String>>>) {
        let binding = BindingType {
            ty,
            imports,
            scope: self.scope_path.clone(),
            resource_trusted,
        };
        let prior = self.binding_types.insert(name.clone(), binding).map(Box::new);
        self.undo.push(Undo::BindingType(name.clone(), prior));
        let prior_unsigned = self.inferred_unsigned.remove(&name);
        self.undo.push(Undo::InferredUnsigned(name, prior_unsigned));
    }

    fn bind_inferred_unsigned(&mut self, name: String) {
        let prior_type = self.binding_types.remove(&name).map(Box::new);
        self.undo.push(Undo::BindingType(name.clone(), prior_type));
        let prior = self.inferred_unsigned.contains(&name);
        let _inserted = self.inferred_unsigned.insert(name.clone());
        self.undo.push(Undo::InferredUnsigned(name, prior));
    }

    fn bind_unknown_type(&mut self, name: String) {
        let prior_type = self.binding_types.remove(&name).map(Box::new);
        self.undo.push(Undo::BindingType(name.clone(), prior_type));
        let prior_unsigned = self.inferred_unsigned.remove(&name);
        self.undo.push(Undo::InferredUnsigned(name, prior_unsigned));
    }

    /// Runs `body` with the binding evidence scoped to one lexical block.
    ///
    /// A block *can* see its enclosing scope's locals — inheriting them is why the maps are not
    /// cleared on entry — what it must not do is let its own outlive it. Without that a `let`
    /// inside `{ … }` overwrote the evidence for a shadowed outer name and the overwrite survived
    /// the block, so a later use of the outer binding was judged against the inner one's type. That
    /// decides whether the perturbation mutants are viable, so a wrong answer either withholds
    /// valid mutants or emits ones that cannot compile.
    ///
    /// `deferred` is scoped the same way and for the same reason. Note that it must be *inherited*:
    /// the common shape is a `let scanned;` in an outer block settled by an assignment inside an
    /// `if`, and the assignment is only passed over because the nested block can still see the
    /// deferral its parent recorded.
    ///
    /// Rather than copy both maps on entry and move them back on exit, the block marks the undo log
    /// and replays everything it recorded after that mark, in reverse. Reverse order is what makes a
    /// name touched more than once come back to the value it held on entry rather than to an
    /// intermediate one.
    fn in_scope<T>(&mut self, body: impl FnOnce(&mut Self) -> T) -> T {
        let mark = self.undo.len();

        let result = body(self);

        self.unwind(mark);
        result
    }

    /// Reverses every binding change recorded since `mark`, newest first, and forgets it.
    fn unwind(&mut self, mark: usize) {
        while self.undo.len() > mark {
            match self
                .undo
                .pop()
                .expect("the undo log length was checked before removing its final entry")
            {
                Undo::Binding(name, Some(prior)) => {
                    let _shadowed = self.bindings.insert(name, prior);
                }
                Undo::Binding(name, None) => {
                    let _dropped = self.bindings.remove(&name);
                }
                Undo::BindingType(name, Some(prior)) => {
                    let _shadowed = self.binding_types.insert(name, *prior);
                }
                Undo::BindingType(name, None) => {
                    let _dropped = self.binding_types.remove(&name);
                }
                Undo::InferredUnsigned(name, true) => {
                    let _restored = self.inferred_unsigned.insert(name);
                }
                Undo::InferredUnsigned(name, false) => {
                    let _dropped = self.inferred_unsigned.remove(&name);
                }
                Undo::InferredFloating(name, true) => {
                    let _restored = self.inferred_floating.insert(name);
                }
                Undo::InferredFloating(name, false) => {
                    let _dropped = self.inferred_floating.remove(&name);
                }
                Undo::ResourceIterator(name, Some(kind)) => {
                    let _restored = self.resource_iterators.insert(name, kind);
                }
                Undo::ResourceIterator(name, None) => {
                    let _dropped = self.resource_iterators.remove(&name);
                }
                Undo::Deferred(name, true) => {
                    let _restored = self.deferred.insert(name);
                }
                Undo::Deferred(name, false) => {
                    let _dropped = self.deferred.remove(&name);
                }
            }
        }
    }

    fn inert<T>(&mut self, body: impl FnOnce(&mut Self) -> T) -> T {
        self.inert_depth += 1;

        let result = body(self);

        self.inert_depth -= 1;
        result
    }
}

/// Removes trivia from a type or trait path without joining word-like tokens.
///
/// An item path feeds a stable mutant identity, so formatting `impl Trait < T > for S` must not
/// change it. Token boundaries still matter: stripping the space from `&'a T` would turn lifetime
/// `'a` and type `T` into the different lifetime `'aT`. The Rust lexer identifies both trivia and
/// boundaries while preserving literal text byte-for-byte.
fn compact_path(text: &str) -> String {
    let mut at = 0;
    let mut compact = String::with_capacity(text.len());
    let mut previous = None;

    for token in rustc_lexer::tokenize(text) {
        let start = at;
        at += token.len;

        if matches!(
            token.kind,
            TokenKind::Whitespace | TokenKind::LineComment | TokenKind::BlockComment { terminated: true }
        ) {
            continue;
        }

        if previous.is_some_and(|kind| word_like(kind) && word_like(token.kind)) {
            compact.push(' ');
        }

        compact.push_str(
            text.get(start..at)
                .expect("rustc_lexer token lengths preserve source byte boundaries"),
        );
        previous = Some(token.kind);
    }

    compact
}

const fn word_like(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident | TokenKind::RawIdent | TokenKind::Literal { .. } | TokenKind::Lifetime { .. }
    )
}

/// Records zero literals reached only through syntax that preserves the expected value type.
fn unsigned_zero_spans(cfg: &CfgSet, expression: &Expr, spans: &mut Vec<Range<usize>>) {
    match expression {
        Expr::Lit(literal) if matches!(&literal.lit, Lit::Int(value) if value.base10_digits() == "0") => {
            spans.push(literal.extent().byte_range());
        }

        Expr::Paren(paren) => {
            unsigned_zero_spans(cfg, &paren.expr, spans);
        }
        Expr::Group(group) => {
            unsigned_zero_spans(cfg, &group.expr, spans);
        }
        Expr::Block(block) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&block.block, cfg).next_back() {
                unsigned_zero_spans(cfg, tail, spans);
            }
        }

        Expr::If(branch) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&branch.then_branch, cfg).next_back() {
                unsigned_zero_spans(cfg, tail, spans);
            }
            if let Some((_, otherwise)) = &branch.else_branch {
                unsigned_zero_spans(cfg, otherwise, spans);
            }
        }
        Expr::Match(matched) => {
            for arm in &matched.arms {
                unsigned_zero_spans(cfg, &arm.body, spans);
            }
        }
        Expr::Range(range) => {
            if let Some(start) = &range.start {
                unsigned_zero_spans(cfg, start, spans);
            }
            if let Some(end) = &range.end {
                unsigned_zero_spans(cfg, end, spans);
            }
        }
        Expr::MethodCall(call) if call.method == "map_or" && call.args.len() == 2 => {
            unsigned_zero_spans(cfg, &call.args[0], spans);
            if let Expr::Closure(closure) = &call.args[1] {
                unsigned_zero_spans(cfg, &closure.body, spans);
            }
        }
        Expr::MethodCall(call) if call.method == "sum" && call.args.is_empty() => {
            unsigned_iterator_source_spans(cfg, &call.receiver, spans);
        }
        _ => {}
    }
}

fn unsigned_iterator_source_spans(cfg: &CfgSet, expression: &Expr, spans: &mut Vec<Range<usize>>) {
    match expression {
        Expr::MethodCall(call) if call.method == "map" && call.args.len() == 1 => {
            if let Expr::Closure(closure) = &call.args[0] {
                unsigned_zero_spans(cfg, &closure.body, spans);
            }
        }
        Expr::MethodCall(call) => {
            unsigned_iterator_source_spans(cfg, &call.receiver, spans);
        }
        Expr::Paren(paren) => {
            unsigned_iterator_source_spans(cfg, &paren.expr, spans);
        }
        Expr::Group(group) => {
            unsigned_iterator_source_spans(cfg, &group.expr, spans);
        }
        _ => {}
    }
}

fn value_position_loop_spans(cfg: &CfgSet, expression: &Expr, spans: &mut Vec<Range<usize>>) {
    match expression {
        Expr::Loop(loop_expr) => spans.push(loop_expr.extent().byte_range()),
        Expr::Paren(paren) => {
            value_position_loop_spans(cfg, &paren.expr, spans);
        }
        Expr::Group(group) => {
            value_position_loop_spans(cfg, &group.expr, spans);
        }
        Expr::Block(block) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&block.block, cfg).next_back() {
                value_position_loop_spans(cfg, tail, spans);
            }
        }
        Expr::If(branch) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&branch.then_branch, cfg).next_back() {
                value_position_loop_spans(cfg, tail, spans);
            }
            if let Some((_, otherwise)) = &branch.else_branch {
                value_position_loop_spans(cfg, otherwise, spans);
            }
        }
        Expr::Match(matched) => {
            for arm in &matched.arms {
                value_position_loop_spans(cfg, &arm.body, spans);
            }
        }
        _ => {}
    }
}

fn is_unsigned_type_name(name: &str) -> bool {
    matches!(name, "u8" | "u16" | "u32" | "u64" | "u128" | "usize")
}

fn type_has_first(ty: &Type) -> bool {
    match values::strip(ty) {
        Type::Reference(reference) => type_has_first(&reference.elem),
        Type::Slice(_) | Type::Array(_) => true,
        Type::Path(path) => path.path.segments.last().is_some_and(|segment| segment.ident == "Vec"),
        _ => false,
    }
}

fn is_borrowed_bool(ty: &Type) -> bool {
    // Inferred evidence is already frozen; caller imports must not rebind its primitive identity.
    matches!(
        values::strip(ty),
        Type::Reference(reference)
            if types::frozen_type_identity(values::strip(&reference.elem)) == syn::parse_quote!(::core::primitive::bool)
    )
}

fn unsigned_context(ty: &Type) -> bool {
    if is_unsigned_binding(ty) {
        return true;
    }
    let Type::Path(path) = values::strip(ty) else {
        return false;
    };
    path.path.segments.last().is_some_and(|segment| {
        (segment.ident == "Range" || segment.ident == "RangeInclusive") && values::type_argument(ty, 0).is_some_and(is_unsigned_binding)
    })
}

fn path_matches(path: &syn::Path, expected: &[&str]) -> bool {
    path.segments.len() == expected.len()
        && path
            .segments
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.ident == *expected)
}

fn called_path(callee: &Expr) -> Option<&syn::Path> {
    match callee {
        Expr::Path(path) => Some(&path.path),
        Expr::Paren(paren) => called_path(&paren.expr),
        _ => None,
    }
}

fn is_numeric_literal_expression(expression: &Expr) -> bool {
    match expression {
        Expr::Lit(ExprLit {
            lit: Lit::Int(_) | Lit::Float(_),
            ..
        }) => true,
        Expr::Paren(paren) => is_numeric_literal_expression(&paren.expr),
        Expr::Group(group) => is_numeric_literal_expression(&group.expr),
        Expr::Unary(unary) if matches!(unary.op, UnOp::Neg(_)) => is_numeric_literal_expression(&unary.expr),
        _ => false,
    }
}

fn path_ends_with(path: &syn::Path, expected: &[&str]) -> bool {
    path.segments.len() >= expected.len()
        && path
            .segments
            .iter()
            .rev()
            .zip(expected.iter().rev())
            .all(|(actual, expected)| actual.ident == **expected)
}

fn imported_path<'a>(imports: &'a HashMap<String, Option<Vec<String>>>, ident: &syn::Ident) -> Option<&'a [String]> {
    imports.iter().find_map(|(name, path)| {
        (ident == name.as_str())
            .then_some(path.as_deref())
            .flatten()
            .map(indexes::import_target)
    })
}

fn imported_item_matches(imports: &HashMap<String, Option<Vec<String>>>, ident: &syn::Ident, name: &str, prefix: &[&str]) -> bool {
    imported_path(imports, ident).is_some_and(|actual| {
        actual.len() == prefix.len() + 1
            && actual[..prefix.len()].iter().map(String::as_str).eq(prefix.iter().copied())
            && actual.last().is_some_and(|actual_name| actual_name == name)
    })
}

fn ident_is_nonzero_unsigned(ident: &syn::Ident) -> bool {
    // #[gamma::skip(collection.reverse_array, reason = "any compares the identifier against every constant name with no side effects, so reversing the name list preserves membership")]
    ["NonZeroU8", "NonZeroU16", "NonZeroU32", "NonZeroU64", "NonZeroU128", "NonZeroUsize"]
        .iter()
        .any(|name| ident == name)
}

fn ident_is_atomic_unsigned(ident: &syn::Ident) -> bool {
    // #[gamma::skip(collection.reverse_array, reason = "any compares the identifier against every constant name with no side effects, so reversing the name list preserves membership")]
    ["AtomicU8", "AtomicU16", "AtomicU32", "AtomicU64", "AtomicUsize"]
        .iter()
        .any(|name| ident == name)
}

fn standard_type_path(path: &syn::Path, imports: &HashMap<String, Option<Vec<String>>>, name: &str, prefix: &[&str]) -> bool {
    let actual_name = path.segments.last().expect("paths parsed from source contain at least one segment");
    let qualifier_len = path.segments.len() - 1;

    (actual_name.ident == name
        && qualifier_len == prefix.len()
        && path
            .segments
            .iter()
            .take(qualifier_len)
            .zip(prefix)
            .all(|(actual, expected)| actual.ident == *expected))
        || qualifier_len == 0 && imported_item_matches(imports, &actual_name.ident, name, prefix)
}

/// Returns whether a standard-library call's argument is explicitly unsigned.
///
/// This is deliberately an allowlist of constructors whose signatures are fixed and whose type
/// path is visible in the source. A bare type name counts only when an unambiguous `use` traces it
/// to the standard library. Unknown calls retain their zero-decrement mutants rather than guessing
/// that an integer-looking argument must be unsigned.
fn standard_unsigned_argument(callee: &Expr, index: usize, imports: &HashMap<String, Option<Vec<String>>>) -> bool {
    let Expr::Path(path) = callee else {
        return false;
    };
    let mut reversed = path.path.segments.iter().rev();
    let method = &reversed
        .next()
        .expect("paths parsed from source contain at least one segment")
        .ident;
    let Some(ty) = reversed.next().map(|segment| &segment.ident) else {
        return false;
    };
    let qualifier_len = path.path.segments.len() - 2;

    let qualified_by = |expected: &[&str]| {
        qualifier_len == expected.len()
            && path
                .path
                .segments
                .iter()
                .take(qualifier_len)
                .zip(expected)
                .all(|(actual, expected)| actual.ident == *expected)
    };
    let standard_type = |name: &str, expected: &[&str]| {
        ty == name && qualified_by(expected) || qualifier_len == 0 && imported_item_matches(imports, ty, name, expected)
    };

    if standard_type("Duration", &["std", "time"]) || standard_type("Duration", &["core", "time"]) {
        return (method == "new" && matches!(index, 0 | 1))
            || (matches!(index, 0)
                && (method == "from_secs" || method == "from_millis" || method == "from_micros" || method == "from_nanos"));
    }

    if (ident_is_nonzero_unsigned(ty) && (qualified_by(&["std", "num"]) || qualified_by(&["core", "num"])))
        ||
        // #[gamma::skip(logical.and_remove_left, reason = "The standard_type membership disjunction can succeed either for an imported alias with qualifier_len==0, or for a qualified exact standard NonZero/atomic name. The qualified case is already accepted by the preceding direct-name-and-prefix arm, so removing only the qualifier_len==0 conjunct admits no additional constructor.", tag = "equivalent")]
        qualifier_len == 0
            &&
            // #[gamma::skip(collection.reverse_array, reason = "These finite arrays are only scanned with any over pure identifier/path comparisons. Reversing their order preserves membership and introduces no state changes.", tag = "equivalent")]
            ["NonZeroU8", "NonZeroU16", "NonZeroU32", "NonZeroU64", "NonZeroU128", "NonZeroUsize"]
                .iter()
                .any(|name| standard_type(name, &["std", "num"]) || standard_type(name, &["core", "num"]))
    {
        return method == "new" && index == 0;
    }

    if (ident_is_atomic_unsigned(ty) && (qualified_by(&["std", "sync", "atomic"]) || qualified_by(&["core", "sync", "atomic"])))
        ||
        // #[gamma::skip(logical.and_remove_left, reason = "The standard_type membership disjunction can succeed either for an imported alias with qualifier_len==0, or for a qualified exact standard NonZero/atomic name. The qualified case is already accepted by the preceding direct-name-and-prefix arm, so removing only the qualifier_len==0 conjunct admits no additional constructor.", tag = "equivalent")]
        qualifier_len == 0
            &&
            // #[gamma::skip(collection.reverse_array, reason = "These finite arrays are only scanned with any over pure identifier/path comparisons. Reversing their order preserves membership and introduces no state changes.", tag = "equivalent")]
            ["AtomicU8", "AtomicU16", "AtomicU32", "AtomicU64", "AtomicUsize"]
                .iter()
                .any(|name| standard_type(name, &["std", "sync", "atomic"]) || standard_type(name, &["core", "sync", "atomic"]))
    {
        return method == "new" && index == 0;
    }

    ty == "char" && qualifier_len == 0 && method == "from_u32" && index == 0
}

/// Records variant replacements whose required default is proved by an explicit expected type.
fn admissible_default_spans(cfg: &CfgSet, expression: &Expr, expected: &Type, types: &Types<'_>, spans: &mut Vec<Range<usize>>) {
    let resolved = types.resolve_alias(expected);

    match expression {
        Expr::Path(path) if path.path.is_ident("None") && resolve_type(resolved) == Kind::Option => {
            if types.payload(expected, 0).is_some_and(|payload| types.has_default(&payload)) {
                spans.push(expression.extent().byte_range());
            }
        }
        Expr::Call(call) if resolve_type(resolved) == Kind::Result => match callee_name(&call.func).as_deref() {
            Some("Ok") if types.payload(expected, 1).is_some_and(|payload| types.has_default(&payload)) => {
                spans.push(expression.extent().byte_range());
            }
            Some("Err") if types.payload(expected, 0).is_some_and(|payload| types.has_default(&payload)) => {
                spans.push(expression.extent().byte_range());
            }
            _ => {}
        },
        Expr::Call(call) if types.supports_control_flow_api(expected) && call.args.len() == 1 => {
            let destination = match enum_semantics::control_flow_variant(&call.func, types).as_deref() {
                Some("Break") => Some(1),
                Some("Continue") => Some(0),
                _ => None,
            };
            if destination
                .and_then(|index| types.control_flow_payload(expected, index))
                .is_some_and(|payload| types.has_proven_default(&payload))
            {
                spans.push(expression.extent().byte_range());
            }
        }
        Expr::Paren(paren) => {
            admissible_default_spans(cfg, &paren.expr, expected, types, spans);
        }
        Expr::Group(group) => {
            admissible_default_spans(cfg, &group.expr, expected, types, spans);
        }
        Expr::Block(block) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&block.block, cfg).next_back() {
                admissible_default_spans(cfg, tail, expected, types, spans);
            }
        }
        Expr::If(branch) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&branch.then_branch, cfg).next_back() {
                admissible_default_spans(cfg, tail, expected, types, spans);
            }
            if let Some((_, otherwise)) = &branch.else_branch {
                admissible_default_spans(cfg, otherwise, expected, types, spans);
            }
        }
        Expr::Match(matched) => {
            for arm in &matched.arms {
                admissible_default_spans(cfg, &arm.body, expected, types, spans);
            }
        }
        _ => {}
    }
}

fn reusable_payload_spans(
    cfg: &CfgSet,
    expression: &Expr,
    expected: &Type,
    types: &Types<'_>,
    parameters: &HashMap<String, Type>,
    spans: &mut Vec<(Range<usize>, CompactString)>,
) {
    let resolved = types.resolve_alias(expected);
    let payload_index = match expression {
        Expr::Path(path) if path.path.is_ident("None") && resolve_type(resolved) == Kind::Option => Some(0),
        Expr::Call(call) if resolve_type(resolved) == Kind::Result => match callee_name(&call.func).as_deref() {
            Some("Ok") => Some(1),
            Some("Err") => Some(0),
            _ => None,
        },
        _ => None,
    };
    if let Some(index) = payload_index
        && let Some(payload) = types.payload(expected, index)
        && !types.has_default(&payload)
        && let Some(name) = parameters
            .iter()
            .filter_map(|(name, ty)| {
                (types.canonical_type(ty) == types.canonical_type(&payload) && copy_safe_payload(&payload)).then_some(name)
            })
            .min()
    {
        spans.push((expression.extent().byte_range(), CompactString::from(name)));
    }

    match expression {
        Expr::Paren(paren) => {
            reusable_payload_spans(cfg, &paren.expr, expected, types, parameters, spans);
        }
        Expr::Group(group) => {
            reusable_payload_spans(cfg, &group.expr, expected, types, parameters, spans);
        }
        Expr::Block(block) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&block.block, cfg).next_back() {
                reusable_payload_spans(cfg, tail, expected, types, parameters, spans);
            }
        }
        Expr::If(branch) => {
            if let Some(Stmt::Expr(tail, None)) = active_statements(&branch.then_branch, cfg).next_back() {
                reusable_payload_spans(cfg, tail, expected, types, parameters, spans);
            }
            if let Some((_, otherwise)) = &branch.else_branch {
                reusable_payload_spans(cfg, otherwise, expected, types, parameters, spans);
            }
        }
        Expr::Match(matched) => {
            for arm in &matched.arms {
                reusable_payload_spans(cfg, &arm.body, expected, types, parameters, spans);
            }
        }
        _ => {}
    }
}

fn copy_safe_payload(ty: &Type) -> bool {
    matches!(resolve_type(ty), Kind::NonZero)
        || matches!(values::strip(ty), Type::Reference(reference)
            if reference.mutability.is_none() && reference.lifetime.is_some())
}

/// Recognizes stated wrapper values with no iterator payload, which need no iterator adapter.
fn absent_iterator_value(value: &str) -> bool {
    fn absent(expression: &Expr) -> bool {
        match expression {
            Expr::Path(path) => path.path.is_ident("None"),
            Expr::Call(call) => match callee_name(&call.func).as_deref() {
                Some("Err") => true,
                Some("Ok" | "Some") => call.args.first().is_some_and(absent),
                _ => false,
            },
            Expr::Paren(paren) => absent(&paren.expr),
            _ => false,
        }
    }
    syn::parse_str::<Expr>(value).is_ok_and(|expression| absent(&expression))
}

/// Finds reduction results that need the original return type to keep numeric inference intact.
fn needs_expected_numeric_type(cfg: &CfgSet, expression: &Expr) -> bool {
    match expression {
        Expr::MethodCall(call) => matches!(call.method.to_string().as_str(), "sum" | "product"),
        Expr::Paren(paren) => needs_expected_numeric_type(cfg, &paren.expr),
        Expr::Group(group) => needs_expected_numeric_type(cfg, &group.expr),
        Expr::Block(block) => {
            matches!(active_statements(&block.block, cfg).next_back(), Some(Stmt::Expr(tail, None)) if needs_expected_numeric_type(cfg, tail))
        }
        Expr::If(branch) => {
            matches!(active_statements(&branch.then_branch, cfg).next_back(), Some(Stmt::Expr(tail, None)) if needs_expected_numeric_type(cfg, tail))
                || branch
                    .else_branch
                    .as_ref()
                    .is_some_and(|(_, otherwise)| needs_expected_numeric_type(cfg, otherwise))
        }
        Expr::Match(matched) => matched.arms.iter().any(|arm| needs_expected_numeric_type(cfg, &arm.body)),
        _ => false,
    }
}

/// Counts known result/option wrappers so instrumentation can adapt the enclosed iterator.
///
/// Unknown outputs or excessive wrapper depth withhold the specialized shape.
fn iterator_body_shape(output: Option<&Type>, types: &Types<'_>) -> Option<Shape> {
    let mut ty = output?.clone();
    let mut depth = 0_u8;
    loop {
        match resolve_type(types.resolve_alias(&ty)) {
            Kind::Iterator => {
                return Some(NonZeroU8::new(depth).map_or(Shape::IterBlock, |depth| Shape::IterWrappedBlock { depth }));
            }
            Kind::Result | Kind::Option => {
                ty = types.payload(&ty, 0)?.into_owned();
                depth = depth.checked_add(1)?;
            }
            _ => {
                return None;
            }
        }
    }
}

const fn return_type(output: &ReturnType) -> Option<&Type> {
    match output {
        ReturnType::Default => None,
        ReturnType::Type(_, ty) => Some(ty),
    }
}

fn contains_impl_trait(ty: &Type) -> bool {
    struct Opaque(bool);
    impl<'ast> Visit<'ast> for Opaque {
        fn visit_type_impl_trait(&mut self, _: &'ast syn::TypeImplTrait) {
            self.0 = true;
        }
    }
    let mut opaque = Opaque(false);
    opaque.visit_type(ty);
    opaque.0
}

/// Returns a final `continue;` whose deletion changes this block's value from diverging to unit.
fn trailing_continue(cfg: &CfgSet, block: &Block) -> Option<Range<usize>> {
    match active_statements(block, cfg).next_back() {
        Some(statement @ Stmt::Expr(Expr::Continue(_), Some(_))) => Some(statement.extent().byte_range()),
        _ => None,
    }
}

fn mandatory_tail_statements(cfg: &CfgSet, expression: &Expr, spans: &mut Vec<Range<usize>>) {
    match expression {
        Expr::Block(block) => {
            mandatory_block_tail(cfg, &block.block, spans);
        }
        Expr::If(branch) => {
            mandatory_block_tail(cfg, &branch.then_branch, spans);
            if let Some((_, otherwise)) = &branch.else_branch {
                mandatory_tail_statements(cfg, otherwise, spans);
            }
        }
        Expr::Match(matched) => {
            for arm in &matched.arms {
                mandatory_tail_statements(cfg, &arm.body, spans);
            }
        }
        Expr::Paren(paren) => {
            mandatory_tail_statements(cfg, &paren.expr, spans);
        }
        Expr::Group(group) => {
            mandatory_tail_statements(cfg, &group.expr, spans);
        }
        _ => {}
    }
}

fn nondiverging_statement(statement: &Stmt) -> bool {
    match statement {
        Stmt::Local(local) => local
            .init
            .as_ref()
            .is_none_or(|init| init.diverge.is_none() && matches!(&*init.expr, Expr::Lit(_))),
        Stmt::Expr(Expr::Lit(_), Some(_)) => true,
        _ => false,
    }
}

fn mandatory_block_tail(cfg: &CfgSet, block: &Block, spans: &mut Vec<Range<usize>>) {
    let mut statements = active_statements(block, cfg);
    let Some(tail) = statements.next_back() else { return };
    // Unknown calls or earlier exits may already make the tail unreachable.
    if !statements.all(nondiverging_statement) {
        return;
    }
    match tail {
        statement @ Stmt::Expr(_, Some(_)) => spans.push(statement.extent().byte_range()),
        Stmt::Expr(tail, None) => {
            mandatory_tail_statements(cfg, tail, spans);
        }
        _ => {}
    }
}

/// Returns whether an expression's syntax proves that its value is not unit.
fn explicitly_nonunit(cfg: &CfgSet, expression: &Expr) -> bool {
    match expression {
        Expr::Lit(_) | Expr::Array(_) | Expr::Repeat(_) | Expr::Struct(_) | Expr::Reference(_) => true,
        Expr::Tuple(tuple) => !tuple.elems.is_empty(),
        Expr::Paren(paren) => explicitly_nonunit(cfg, &paren.expr),
        Expr::Group(group) => explicitly_nonunit(cfg, &group.expr),
        Expr::Block(block) => active_statements(&block.block, cfg)
            .next_back()
            .is_some_and(|statement| matches!(statement, Stmt::Expr(tail, None) if explicitly_nonunit(cfg, tail))),
        _ => false,
    }
}

/// Produces validated, one-change regular-expression mutations.
fn regex_mutations(pattern: &str) -> Vec<(&'static str, String)> {
    let mut candidates = Vec::new();
    let mut offer = |mutator: &'static str, replacement: String| {
        if
        // #[gamma::skip(logical.and_remove_left, reason = "Every offer changes the input by construction: anchor removal shortens it, class negation inserts/removes '^', and quantifier swaps change their original byte. replacement!=pattern is therefore always true when offer is called.", tag = "equivalent")]
        replacement != pattern && regex_syntax::Parser::new().parse(&replacement).is_ok() {
            candidates.push((mutator, replacement));
        }
    };

    if let Some(unanchored) = pattern.strip_prefix('^') {
        offer("regex.remove_start_anchor", unanchored.to_owned());
    }
    if let Some(unanchored) = pattern.strip_suffix('$') {
        let trailing_backslashes = unanchored.bytes().rev().take_while(|byte| *byte == b'\\').count();
        if
        // #[gamma::skip(cond.always_true, reason = "Relaxing trailing-backslash parity newly admits only an odd final backslash before the dollar. Removing that dollar leaves an incomplete escape; the offer closure parses and rejects the invalid regex independently. Previous escaped-dollar cases were masked by this parser rejection.", tag = "equivalent")]
        trailing_backslashes.is_multiple_of(
            // #[gamma::skip(literal.int_decrement, reason = "Relaxing trailing-backslash parity newly admits only an odd final backslash before the dollar. Removing that dollar leaves an incomplete escape; the offer closure parses and rejects the invalid regex independently. Previous escaped-dollar cases were masked by this parser rejection.", tag = "equivalent")]
            2,
        ) {
            offer("regex.remove_end_anchor", unanchored.to_owned());
        }
    }

    let bytes = pattern.as_bytes();
    let mut escaped = false;
    let mut in_class = false;
    for index in 0..bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped =
            // #[gamma::skip(assign_value.default, reason = "The inferred type is bool, whose Default value is already false.", tag = "equivalent")]
            false;
            continue;
        }
        if byte == b'\\' {
            escaped = true;
            // #[gamma::skip(loop.delete_continue, reason = "After a backslash, falling through reaches no bracket/quantifier action for '\\\\'. After '[', falling through immediately reaches the in_class continue. After ']', falling through reaches no quantifier action for ']'. Deleting these individual continues therefore preserves both scanner state and every offered mutation.", tag = "equivalent")]
            continue;
        }
        if byte == b'[' && !in_class {
            in_class = true;
            let mut replacement = pattern.to_owned();
            if bytes.get(index + 1) == Some(&b'^') {
                replacement.remove(index + 1);
            } else {
                replacement.insert(index + 1, '^');
            }
            offer("regex.negate_character_class", replacement);
            // #[gamma::skip(loop.delete_continue, reason = "After a backslash, falling through reaches no bracket/quantifier action for '\\\\'. After '[', falling through immediately reaches the in_class continue. After ']', falling through reaches no quantifier action for ']'. Deleting these individual continues therefore preserves both scanner state and every offered mutation.", tag = "equivalent")]
            continue;
        }
        if byte == b']' {
            in_class =
            // #[gamma::skip(assign_value.default, reason = "The inferred type is bool, whose Default value is already false.", tag = "equivalent")]
            false;
            // #[gamma::skip(loop.delete_continue, reason = "After a backslash, falling through reaches no bracket/quantifier action for '\\\\'. After '[', falling through immediately reaches the in_class continue. After ']', falling through reaches no quantifier action for ']'. Deleting these individual continues therefore preserves both scanner state and every offered mutation.", tag = "equivalent")]
            continue;
        }
        if in_class {
            continue;
        }

        match byte {
            b'*' => {
                let mut replacement = pattern.to_owned();
                replacement.replace_range(index..=index, "+");
                offer("regex.star_to_plus", replacement);
            }
            b'+' => {
                let mut replacement = pattern.to_owned();
                replacement.replace_range(index..=index, "*");
                offer("regex.plus_to_star", replacement);
            }
            b'?' if index > 0 && !matches!(bytes[index - 1], b'(' | b'*' | b'+' | b'?' | b'}') => {
                let mut replacement = pattern.to_owned();
                replacement.remove(index);
                offer("regex.optional_to_required", replacement);
            }
            _ => {}
        }
    }

    candidates
}

#[expect(
    clippy::renamed_function_params,
    reason = "syn names every visitor parameter `i`, which says nothing about what it is"
)]
impl<'ast> Visit<'ast> for Collector<'_> {
    fn visit_item(&mut self, node: &'ast Item) {
        let transparent = self.resource_transparent;
        self.resource_transparent &= self.resource_attributes(item_attrs(node));
        visit::visit_item(self, node);
        self.resource_transparent = transparent;
    }

    fn visit_impl_item(&mut self, node: &'ast ImplItem) {
        let transparent = self.resource_transparent;
        self.resource_transparent &= self.resource_attributes(impl_item_attrs(node));
        visit::visit_impl_item(self, node);
        self.resource_transparent = transparent;
    }

    fn visit_trait_item(&mut self, node: &'ast syn::TraitItem) {
        let transparent = self.resource_transparent;
        self.resource_transparent &= self.resource_attributes(trait_item_attrs(node));
        visit::visit_trait_item(self, node);
        self.resource_transparent = transparent;
    }

    /// Records the type of an annotated `let`, so that later uses of the name can be judged.
    ///
    /// Statements are visited in source order, so a name resolves to the most recent binding that
    /// precedes the use, which is what shadowing means. A `let` with no annotation is left off the
    /// record rather than guessed at.
    fn visit_local(&mut self, node: &'ast Local) {
        // A binding that is not in the build says nothing about the types later statements see, and
        // recording it would shadow the one that is.
        if self.skipped(&node.attrs) {
            return;
        }

        // #[gamma::skip(stmt.delete_call, reason = "Collector.visit_pat does work only for a top-level Pat::Guard. The parser produces that top-level form for guarded match arms, never local declarations or let-expression conditions; their pattern entry points parse ordinary patterns without a trailing guard. These two calls therefore perform no work on their actual AST producers.", tag = "equivalent")]
        self.visit_pat(&node.pat);
        if let Some(init) = &node.init {
            if let Pat::Type(typed) = &node.pat {
                self.in_typed_expression(&init.expr, &typed.ty, |collector| {
                    if unsigned_context(&typed.ty) {
                        collector.in_unsigned_expression(&init.expr, |collector| collector.visit_expr(&init.expr));
                    } else {
                        collector.visit_expr(&init.expr);
                    }
                });
            } else if
            // #[gamma::skip(logical.or_remove_left, reason = "is_known_unsigned can succeed only for Path, Field, Cast, Call, and transparent Paren/Group wrappers. unsigned_zero_spans records no spans for those base node kinds, so the extra initializer context supplied by this disjunct is always empty. Removing it visits the identical initializer with identical zero-marker state.", tag = "equivalent")]
            self.is_known_unsigned(&init.expr)
                || matches!(&node.pat, Pat::Ident(ident) if self.numeric_evidence.unsigned.contains(&ident.ident.span().byte_range()))
            {
                self.in_unsigned_expression(&init.expr, |collector| collector.visit_expr(&init.expr));
            } else {
                self.visit_expr(&init.expr);
            }
            if let Some((_, diverge)) = &init.diverge {
                self.visit_let_else_diverge(diverge);
            }
        }

        if let Some(name) = declared_name(&node.pat) {
            let iterator = node
                .init
                .as_ref()
                .filter(|init| init.diverge.is_none())
                .and_then(|init| self.resource_initializer_kind(&init.expr))
                .filter(|kind| *kind != resource::Binding::Bytes || node.attrs.is_empty());
            let prior = if let Some(kind) = iterator {
                self.resource_iterators.insert(name.clone(), kind)
            } else {
                self.resource_iterators.remove(&name)
            };
            self.undo.push(Undo::ResourceIterator(name, prior));
        }

        match &node.pat {
            Pat::Type(typed) => {
                if let Pat::Ident(ident) = &*typed.pat {
                    self.bind(ident.ident.to_string(), is_numeric_binding(&typed.ty));
                    self.bind_type_with_trust(
                        ident.ident.to_string(),
                        (*typed.ty).clone(),
                        ident.by_ref.is_none() && ident.subpat.is_none(),
                    );
                } else {
                    self.bind_pattern(&typed.pat, Some(&typed.ty));
                }
            }

            // Most locals carry no annotation, so reading only the annotated ones left the great
            // majority of names unknown. An initialiser this collector can already type answers
            // the same question the annotation would have, and answers it for `let count =
            // items.len();`, which is the shape the perturbation family meets most often.
            Pat::Ident(ident) => {
                let name = ident.ident.to_string();
                if let Some(init) = node.init.as_ref().filter(|init| init.diverge.is_none()) {
                    let inferred_type = self.inferred_expression_type(&init.expr);
                    let inferred_floating = self.is_known_float(&init.expr);
                    let inferred_unsigned = (
                        // #[gamma::skip(logical.or_remove_left, reason = "The inferred_type-is-unsigned disjunct can be true only when inferred_type is Some. That case immediately takes bind_type_with_trust and never consults inferred_unsigned. When the boolean is actually used, inferred_type is None and this disjunct is false.", tag = "equivalent")]
                        inferred_type.as_ref().is_some_and(is_unsigned_binding) || self.is_known_unsigned(&init.expr)
                    ) || self.numeric_evidence.unsigned.contains(&ident.ident.span().byte_range());
                    self.bind(
                        name.clone(),
                        self.is_known_numeric(&init.expr) || self.numeric_evidence.numeric.contains(&ident.ident.span().byte_range()),
                    );
                    if inferred_floating {
                        let prior =
                        // #[gamma::skip(unary.remove_not, reason = "Every inferred-float insertion is preceded in the same visit_local by bind(name,...), which removes that float flag and logs its actual prior state as Undo::InferredFloating. No scope checkpoint occurs between that bind and the later redundant undo record. Unwinding always replays bind's earlier authoritative prior state last; while inside the scope, the float insertion itself is unchanged.", tag = "equivalent")]
                        !self.inferred_floating.insert(name.clone());
                        // #[gamma::skip(stmt.delete_call, reason = "Every inferred-float insertion is preceded in the same visit_local by bind(name,...), which removes that float flag and logs its actual prior state as Undo::InferredFloating. No scope checkpoint occurs between that bind and the later redundant undo record. Unwinding always replays bind's earlier authoritative prior state last; while inside the scope, the float insertion itself is unchanged.", tag = "equivalent")]
                        self.undo.push(Undo::InferredFloating(name.clone(), prior));
                    }

                    if let Some(ty) = inferred_type {
                        let imports = self.imports_of_expression(&init.expr).clone();
                        self.bind_type_with_imports(name, ty, false, imports);
                    } else if inferred_unsigned {
                        self.bind_inferred_unsigned(name);
                    } else {
                        self.bind_unknown_type(name);
                    }
                } else {
                    self.bind_unknown_type(name.clone());
                    self.bind(name, self.numeric_evidence.numeric.contains(&ident.ident.span().byte_range()));
                }
            }

            _ => {
                let expected = node.init.as_ref().and_then(|init| self.inferred_expression_type(&init.expr));
                self.bind_pattern(&node.pat, expected.as_ref());
            }
        }
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if self.skipped(&node.attrs) {
            return;
        }

        self.scoped(&node.sig.ident, |collector| {
            collector.with_function_parameters(&node.sig.generics, |collector| {
                collector.function(&node.attrs, &node.sig, &node.block);
                collector.in_function(&node.sig, |collector| {
                    collector.in_const(node.sig.constness.is_some(), |collector| {
                        if let Some(expected) = return_type(&node.sig.output) {
                            collector.in_typed_block(&node.block, expected, |collector| visit::visit_item_fn(collector, node));
                        } else {
                            visit::visit_item_fn(collector, node);
                        }
                    });
                });
            });
        });
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        if self.skipped(&node.attrs) {
            return;
        }

        self.scoped(&node.sig.ident, |collector| {
            collector.with_function_parameters(&node.sig.generics, |collector| {
                collector.function(&node.attrs, &node.sig, &node.block);
                collector.in_function(&node.sig, |collector| {
                    collector.in_const(node.sig.constness.is_some(), |collector| {
                        if let Some(expected) = return_type(&node.sig.output) {
                            collector.in_typed_block(&node.block, expected, |collector| visit::visit_impl_item_fn(collector, node));
                        } else {
                            visit::visit_impl_item_fn(collector, node);
                        }
                    });
                });
            });
        });
    }

    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if self.skipped(&node.attrs) {
            return;
        }

        self.scope_path.push(module_id(&node.ident));
        let outer_prelude = self.implicit_prelude;
        self.implicit_prelude &= !node.attrs.iter().any(|attribute| attribute.path().is_ident("no_implicit_prelude"));
        self.scoped(&node.ident, |collector| visit::visit_item_mod(collector, node));
        self.implicit_prelude = outer_prelude;
        let _module = self.scope_path.pop();
    }

    fn visit_item_trait(&mut self, node: &'ast ItemTrait) {
        if self.skipped(&node.attrs) {
            return;
        }

        let generic_depth = self.generics.len();
        self.generics
            .extend(undefaulted_parameters(&node.generics, &self.declarations.paths));
        let outer_self_type = self.impl_self_type.take();
        let outer_associated = core::mem::take(&mut self.impl_self_associated);
        self.scoped(&node.ident, |collector| {
            collector.with_defaulted_parameters(&node.generics, |collector| visit::visit_item_trait(collector, node));
        });
        self.generics.truncate(generic_depth);
        self.impl_self_type = outer_self_type;
        self.impl_self_associated = outer_associated;
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if self.skipped(&node.attrs) {
            return;
        }

        let depth = self.generics.len();
        let declaration_depth = self.generic_declarations.len();
        let defaulted_depth = self.defaulted.len();
        let const_depth = self.const_parameters.len();
        let iterator_depth = self.iterator_bounded.len();
        let reader_depth = self.reader_bounded.len();
        let outer = self.in_default_impl;
        let outer_parameters_opaque = self.impl_parameters_opaque;
        self.impl_parameters_opaque |= !LocalCalls::nontransforming_attributes(&node.attrs);
        let outer_trait_impl = replace(
            &mut self.trait_impl,
            node.trait_
                .as_ref()
                .and_then(|(path, _for)| path.segments.last())
                .map(|segment| Arc::from(segment.ident.to_string())),
        );
        let outer_self_type = self.impl_self_type.replace((*node.self_ty).clone());
        let outer_self_scope = replace(&mut self.impl_self_scope, self.scope_path.clone());
        let outer_self_generic = replace(
            &mut self.impl_self_generic,
            match node.self_ty.as_ref() {
                Type::Path(owner) if owner.path.leading_colon.is_none() => owner
                    .path
                    .segments
                    .first()
                    .is_some_and(|root| node.generics.type_params().any(|parameter| parameter.ident == root.ident)),
                _ => false,
            },
        );
        let outer_associated = replace(
            &mut self.impl_self_associated,
            node.items
                .iter()
                .filter_map(|item| match item {
                    ImplItem::Type(associated) => Some((associated.ident.to_string(), associated.ty.clone())),
                    _ => None,
                })
                .collect(),
        );

        self.in_default_impl = node
            .trait_
            .as_ref()
            .is_some_and(|(path, _for)| self.declarations.paths.is_fallback_trait(path));

        self.generics
            .extend(undefaulted_parameters(&node.generics, &self.declarations.paths));
        self.generic_declarations.extend(
            node.generics
                .type_params()
                .map(|parameter| (parameter.ident.to_string(), self.scope_path.clone())),
        );
        self.defaulted
            .extend(standard_defaulted_parameters(&node.generics, &self.declarations.paths));
        self.const_parameters
            .extend(node.generics.const_params().map(|parameter| parameter.ident.to_string()));
        self.iterator_bounded
            .extend(Types::standard_iterator_bounded_parameters(&node.generics, self.current_imports()));
        self.reader_bounded
            .extend(Types::standard_reader_bounded_parameters(&node.generics, self.current_imports()));
        let scope = self.impl_scope(node);

        self.scoped(scope, |collector| visit::visit_item_impl(collector, node));
        self.generics.truncate(depth);
        self.generic_declarations.truncate(declaration_depth);
        self.defaulted.truncate(defaulted_depth);
        self.const_parameters.truncate(const_depth);
        self.iterator_bounded.truncate(iterator_depth);
        self.reader_bounded.truncate(reader_depth);
        self.in_default_impl = outer;
        self.impl_parameters_opaque = outer_parameters_opaque;
        self.trait_impl = outer_trait_impl;
        self.impl_self_type = outer_self_type;
        self.impl_self_generic = outer_self_generic;
        self.impl_self_scope = outer_self_scope;
        self.impl_self_associated = outer_associated;
    }

    // #[gamma::skip(fn_value.unit, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
    fn visit_item_const(&mut self, node: &'ast ItemConst) {
        // #[gamma::skip(stmt.delete_call, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
        self.inert(|collector| visit::visit_item_const(collector, node));
    }

    // #[gamma::skip(fn_value.unit, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
    fn visit_item_static(&mut self, node: &'ast ItemStatic) {
        // #[gamma::skip(stmt.delete_call, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
        self.inert(|collector| visit::visit_item_static(collector, node));
    }

    // #[gamma::skip(fn_value.unit, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
    fn visit_impl_item_const(&mut self, node: &'ast ImplItemConst) {
        // #[gamma::skip(stmt.delete_call, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
        self.inert(|collector| visit::visit_impl_item_const(collector, node));
    }

    // #[gamma::skip(fn_value.unit, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
    fn visit_trait_item_const(&mut self, node: &'ast TraitItemConst) {
        // #[gamma::skip(stmt.delete_call, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
        self.inert(|collector| visit::visit_trait_item_const(collector, node));
    }

    fn visit_macro(&mut self, node: &'ast Macro) {
        // The expansion is not visible here and its spans do not map back onto the source, so
        // nothing inside a macro is traversed. `vec![a, b, c]` is the exception worth making: the
        // elements are written literally at the call site, so their spans are ordinary source
        // spans and removing one is an ordinary splice.
        //
        // `vec![value; count]` is excluded for free, because it does not parse as a comma-
        // separated list. Arrays are excluded deliberately: an array's length is part of its type,
        // so dropping an element changes the type rather than the behavior.
        if !node.path.is_ident("vec") {
            return;
        }

        let Ok(elements) = node.parse_body_with(Punctuated::<Expr, Comma>::parse_terminated) else {
            return;
        };

        // One element and the list would become empty, which is a different question — whether the
        // collection is needed at all — and one that `Vec::new()` already asks of the function.
        if elements.len() < 2 {
            return;
        }

        self.omit_elements(node, &elements);
        self.reverse_elements("collection.reverse_vec", node.extent().byte_range(), &elements);
    }

    fn visit_attribute(&mut self, _node: &'ast Attribute) {
        // Attributes are metadata, not behavior. This matters more than it sounds: a doc comment
        // is desugared into `#[doc = "..."]`, so without this every line of documentation in the
        // tree would present itself as a mutable string literal.
    }

    fn visit_pat(&mut self, node: &'ast Pat) {
        // A pattern is matched against, not evaluated, so its literals cannot be guarded. `syn`
        // keeps a match arm's executable `if` guard inside Pat::Guard, though, and that expression
        // must still be visited for nested mutations such as relational comparisons.
        if let Pat::Guard(guarded) = node {
            self.visit_expr(&guarded.guard);
        }
    }

    fn visit_expr_binary(&mut self, node: &'ast ExprBinary) {
        let span = node.extent();
        let assigns = is_assign_op(&node.op);
        let mut operands = None;

        // A `&&` that is part of a let-chain is not an ordinary boolean operator: turning it into
        // `||` is rejected by the parser, because a binding cannot escape one arm of an `or`. The
        // binding may be on either side, as the chain associates to the left and a `let` commonly
        // comes last.
        let chains_a_binding =
        // #[gamma::skip(logical.and_remove_left, reason = "binds_a_pattern descends only through Let, Paren, and && nodes. In valid Rust a let expression participates only in the && spine of an if/while condition; nesting one under another binary operator is forbidden. Thus either true operand predicate already implies this binary node is &&.", tag = "equivalent")]
        matches!(node.op, BinOp::And(_)) && (binds_a_pattern(&node.left) || binds_a_pattern(&node.right));

        for (index, (mutator, operator)) in binary_replacements(&node.op).iter().enumerate() {
            let index = u32::try_from(index).unwrap_or(
                // #[gamma::skip(expr.decrement, reason = "binary_replacements returns a fixed slice containing at most two entries. Its enumerate index always converts to u32, so the changed MAX fallback can never be selected.", tag = "equivalent")]
                u32::MAX,
            );

            // Most binary expressions in a tree have no selected mutator, and the operand text is
            // only needed to build a replacement, so it is read once and only on demand.
            if
            // #[gamma::skip(logical.or_remove_right, reason = "These are allocation/text-construction prefilters for selected mutators. Their final emit path rechecks wants before recording a candidate or advancing identity state. The newly executed text construction and eligibility queries are read-only; an unselected mutator remains unselected at the authoritative emission gate.", tag = "equivalent")]
            chains_a_binding || !self.wants(mutator) {
                continue;
            }

            // Multiplication by one stalls ordinary unit-step counters. This syntax-based
            // population rule also applies to custom assignments; it does not infer traits.
            if *mutator == "assign.add_to_mul" {
                let mut right = node.right.as_ref();
                while let Expr::Paren(paren) = right {
                    // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "parenthesis traversal must advance to the inner expression; retaining the same expression stalls the loop")]
                    right = &paren.expr;
                }
                if matches!(right, Expr::Lit(ExprLit { lit: Lit::Int(value), .. }) if value.base10_parse::<u128>().is_ok_and(|number| number == 1))
                {
                    // #[gamma::skip(loop.continue_to_break, reason = "assign.add_to_mul is the last entry in the AddAssign replacement table, after assign.add_to_sub; continuing this final iteration and breaking the loop both proceed to the same remaining expression visitor.", tag = "equivalent")]
                    continue;
                }
            }

            // #[gamma::skip(logical.and_remove_left, literal.str_to_empty, tag = "equivalent", reason = "binary_replacements gives every arithmetic operation an arith/assign prefix, so those checks are unchanged. Broadening either prefix or removing this prefilter only calls unsupported_operator for other BinOps; that helper immediately returns false for every non-arithmetic original operation, without changing collector state.")]
            if (mutator.starts_with("arith.") || mutator.starts_with("assign.")) && self.unsupported_operator(node, operator) {
                continue;
            }

            let (left, right) = *operands.get_or_insert_with(|| (self.text_of(node.left.extent()), self.text_of(node.right.extent())));

            // The operands are parenthesized because the replacement is spliced in as a unit and
            // must not renegotiate precedence with whatever encloses it: rewriting the `*` in
            // `a + b * c` to `+` has to keep `b + c` grouped. The left side of a compound
            // assignment is left alone, since it is a place expression and reads better bare.
            let replacement = if assigns {
                format_compact!("{left} {operator} ({right})")
            } else {
                format_compact!("({left}) {operator} ({right})")
            };

            self.emit(mutator, span, replacement, index);
        }

        if !chains_a_binding {
            let mut emit_removals = |left_mutator, right_mutator| {
                if
                // #[gamma::skip(cond.always_true, reason = "These are allocation/text-construction prefilters for selected mutators. Their final emit path rechecks wants before recording a candidate or advancing identity state. The newly executed text construction and eligibility queries are read-only; an unselected mutator remains unselected at the authoritative emission gate.", tag = "equivalent")]
                self.wants(left_mutator) {
                    let replacement = format_compact!("({})", self.text_of(node.right.extent()));
                    self.emit(left_mutator, span, replacement, 0);
                }
                if
                // #[gamma::skip(cond.always_true, reason = "These are allocation/text-construction prefilters for selected mutators. Their final emit path rechecks wants before recording a candidate or advancing identity state. The newly executed text construction and eligibility queries are read-only; an unselected mutator remains unselected at the authoritative emission gate.", tag = "equivalent")]
                self.wants(right_mutator) {
                    let replacement = format_compact!("({})", self.text_of(node.left.extent()));
                    self.emit(right_mutator, span, replacement, 0);
                }
            };
            match node.op {
                BinOp::And(_) => emit_removals("logical.and_remove_left", "logical.and_remove_right"),
                BinOp::Or(_) => emit_removals("logical.or_remove_left", "logical.or_remove_right"),
                _ => {}
            }
        }

        let left_unsigned = self.is_known_unsigned(&node.left);
        let right_unsigned = self.is_known_unsigned(&node.right);
        let left_signed = self.is_known_signed(&node.left);
        let right_signed = self.is_known_signed(&node.right);
        if
        // #[gamma::skip(logical.and_remove_right, reason = "When a comparison has no signed or unsigned operand, entering the expanded branch still takes both ordinary visit_expr else arms and the no-op bin-op continuation. This is exactly default visit_expr_binary's behavior; attribute visitation is also a no-op.", tag = "equivalent")]
        matches!(
            node.op,
            BinOp::Eq(_) | BinOp::Ne(_) | BinOp::Lt(_) | BinOp::Le(_) | BinOp::Gt(_) | BinOp::Ge(_)
        ) && (left_unsigned || right_unsigned || left_signed || right_signed)
        {
            if right_unsigned {
                self.in_unsigned_expression(&node.left, |collector| collector.visit_expr(&node.left));
            } else if
            // #[gamma::skip(cond.always_true, reason = "A newly forced signed context is reached only when the opposite operand is neither signed nor unsigned but this operand itself supplied the enclosing known-sign gate. Known signed/unsigned operands are Path/Field/Cast/Call/Binary plus Paren/Group wrappers; unsigned_zero_spans finds no zeros in any of those base shapes. The newly entered context therefore changes no markers and performs the same normal visit.", tag = "equivalent")]
            right_signed {
                self.in_signed_expression(&node.left, |collector| collector.visit_expr(&node.left));
            } else {
                self.visit_expr(&node.left);
            }
            // #[gamma::skip(stmt.delete_call, reason = "The default binary-operator and continue-expression continuations visit punctuation tokens and an optional label/identifier only. Collector has no behavioral visitor for those token/identifier nodes; they neither emit candidates nor alter binding state.", tag = "equivalent")]
            visit::visit_bin_op(self, &node.op);
            if left_unsigned {
                self.in_unsigned_expression(&node.right, |collector| collector.visit_expr(&node.right));
            } else if
            // #[gamma::skip(cond.always_true, reason = "A newly forced signed context is reached only when the opposite operand is neither signed nor unsigned but this operand itself supplied the enclosing known-sign gate. Known signed/unsigned operands are Path/Field/Cast/Call/Binary plus Paren/Group wrappers; unsigned_zero_spans finds no zeros in any of those base shapes. The newly entered context therefore changes no markers and performs the same normal visit.", tag = "equivalent")]
            left_signed {
                self.in_signed_expression(&node.right, |collector| collector.visit_expr(&node.right));
            } else {
                self.visit_expr(&node.right);
            }
        } else {
            visit::visit_expr_binary(self, node);
        }
    }

    fn visit_expr_repeat(&mut self, node: &'ast ExprRepeat) {
        // The length of `[0u8; 32]` is a const expression, so it cannot hold a guard, but the
        // element expression can.
        self.visit_expr(&node.expr);
        // #[gamma::skip(stmt.delete_call, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
        self.inert(|collector| collector.visit_expr(&node.len));
    }

    fn visit_expr_reference(&mut self, node: &'ast ExprReference) {
        // `fn f() -> &'static [&'static str] { &["a", "b"] }` compiles only because the borrowed
        // array is a constant, which lets it be promoted to static storage. A guard is a function
        // call, so instrumenting anything inside one stops it being constant, the array becomes an
        // ordinary temporary, and the borrow no longer outlives the function. The result is a
        // borrow-check error over the whole enclosing expression rather than at the mutated site.
        let promotable = is_promotable(&node.expr, &|call| {
            let Expr::Path(path) = &*call.func else {
                return false;
            };
            if path.path.leading_colon.is_none()
                && path.path.segments.len() > 1
                && path.path.segments.first().is_some_and(|segment| {
                    let name = segment.ident.to_string();
                    self.generic_declarations
                        .iter()
                        .rev()
                        .find(|(parameter, _)| parameter == &name)
                        .is_some_and(|(_, origin)| !self.calls.has_inner_import(&name, &self.scope_path, origin))
                })
            {
                return false;
            }
            if path.path.get_ident().is_some_and(|name| {
                let name = name.to_string();
                self.calls
                    .value_item_or_binding(&name, &self.scope_path, self.bindings.get(&name).map(|binding| &binding.scope))
            }) {
                return false;
            }
            let mut scope = &self.scope_path;
            let mut callee = path.path.clone();
            if callee.segments.first().is_some_and(|segment| segment.ident == "Self") {
                if self.impl_self_generic {
                    return false;
                }
                let Some(Type::Path(owner)) = self.impl_self_type.as_ref() else {
                    return false;
                };
                let tail = callee.segments.into_iter().skip(1);
                callee = owner.path.clone();
                callee.segments.extend(tail);
                scope = &self.impl_self_scope;
            }
            let imports = self.imports_in_scope(scope);
            if self.calls.enum_constructor(&callee, scope, imports) {
                return true;
            }
            let ty = Type::Path(syn::TypePath {
                attrs: Vec::new(),
                qself: path.qself.clone(),
                path: callee,
            });
            self.types_with_in_scope(scope, imports).source_enum_constructor(&ty)
        });
        self.in_const(promotable, |collector| {
            visit::visit_expr_reference(collector, node);
        });
    }

    // #[gamma::skip(fn_value.unit, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
    fn visit_variant(&mut self, node: &'ast Variant) {
        // An enum discriminant is a const expression.
        // #[gamma::skip(stmt.delete_call, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
        self.inert(|collector| visit::visit_variant(collector, node));
    }

    // #[gamma::skip(fn_value.unit, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
    fn visit_type(&mut self, node: &'ast Type) {
        // Every expression reachable from inside a type is a const expression: the length in
        // `[u8; 200]`, the argument in `Matrix<3, 3>`, and the same two nested arbitrarily deep in
        // a field, a return type or a `where` clause. `visit_expr_repeat` covers `[0u8; 32]`, the
        // *value*, and it is easy to assume that is the same thing — it is not, and the difference
        // is a mutant that cannot compile in a position the rollback rounds then have to discover
        // by building the whole tree.
        // #[gamma::skip(stmt.delete_call, reason = "These continuations run wholly under positive inert_depth, so emission rejects every candidate before identity bookkeeping. Declaration/type/numeric indexes were built before traversal and are not populated here. Nested blocks undo local bindings, nested functions save/restore function maps and contexts, and loop/expected-type stacks are balanced on exit. Any span-keyed ownership/proof work concerns these disjoint const/type sites, not later runtime sites. Omitting this inert-only descent changes no output.", tag = "equivalent")]
        self.inert(|collector| visit::visit_type(collector, node));
    }

    fn visit_const_param(&mut self, node: &'ast syn::ConstParam) {
        self.const_guard_depth += 1;
        visit::visit_const_param(self, node);
        self.const_guard_depth -= 1;
    }

    fn visit_expr_const(&mut self, node: &'ast syn::ExprConst) {
        // Reserve formerly discovered sites before filtering so adjacent runtime IDs stay stable.
        self.const_guard_depth += 1;
        visit::visit_expr_const(self, node);
        self.const_guard_depth -= 1;
    }

    // #[gamma::skip(fn_value.unit, reason = "Runtime expressions inside a generic argument or type path can occur only as const arguments, which visit_generic_argument already makes inert. Every nested type is also inert; remaining lifetime, bound, identifier and punctuation visits are no-ops. Treating every generic argument as inert or omitting these type/path continuations therefore changes neither candidates nor retained runtime binding state.", tag = "equivalent")]
    fn visit_generic_argument(&mut self, node: &'ast GenericArgument) {
        // A const generic argument is a const expression wherever it stands, and `visit_type`
        // only reaches the ones a type encloses. The turbofish on a path in expression position —
        // `Foo::<{ N + 1 }>::BAR`, `g::<{ N + 1 }>()` — is not inside any type, so without this
        // it is mutated, and a guard is a function call that no const context will evaluate.
        if
        // #[gamma::skip(cond.always_true, reason = "Runtime expressions inside a generic argument or type path can occur only as const arguments, which visit_generic_argument already makes inert. Every nested type is also inert; remaining lifetime, bound, identifier and punctuation visits are no-ops. Treating every generic argument as inert or omitting these type/path continuations therefore changes neither candidates nor retained runtime binding state.", tag = "equivalent")]
        matches!(node, GenericArgument::Const(_)) {
            // #[gamma::skip(stmt.delete_call, reason = "Runtime expressions inside a generic argument or type path can occur only as const arguments, which visit_generic_argument already makes inert. Every nested type is also inert; remaining lifetime, bound, identifier and punctuation visits are no-ops. Treating every generic argument as inert or omitting these type/path continuations therefore changes neither candidates nor retained runtime binding state.", tag = "equivalent")]
            self.inert(|collector| visit::visit_generic_argument(collector, node));
            return;
        }

        // #[gamma::skip(stmt.delete_call, reason = "Runtime expressions inside a generic argument or type path can occur only as const arguments, which visit_generic_argument already makes inert. Every nested type is also inert; remaining lifetime, bound, identifier and punctuation visits are no-ops. Treating every generic argument as inert or omitting these type/path continuations therefore changes neither candidates nor retained runtime binding state.", tag = "equivalent")]
        visit::visit_generic_argument(self, node);
    }

    fn visit_trait_item_fn(&mut self, node: &'ast TraitItemFn) {
        if self.skipped(&node.attrs) {
            return;
        }

        self.scoped(&node.sig.ident, |collector| {
            collector.with_function_parameters(&node.sig.generics, |collector| {
                if let Some(body) = node.default.as_ref() {
                    collector.function(&node.attrs, &node.sig, body);
                }

                collector.in_function(&node.sig, |collector| {
                    collector.in_const(node.sig.constness.is_some(), |collector| {
                        if let Some(body) = node.default.as_ref()
                            && let Some(expected) = return_type(&node.sig.output)
                        {
                            collector.in_typed_block(body, expected, |collector| visit::visit_trait_item_fn(collector, node));
                        } else {
                            visit::visit_trait_item_fn(collector, node);
                        }
                    });
                });
            });
        });
    }

    fn visit_block(&mut self, node: &'ast Block) {
        let transparent = self.resource_transparent;
        self.resource_transparent &= node.stmts.iter().all(|statement| {
            let Stmt::Local(local) = statement else {
                return true;
            };
            let pattern = match &local.pat {
                Pat::Type(typed) => &*typed.pat,
                pattern => pattern,
            };
            matches!(pattern, Pat::Ident(ident) if ident.by_ref.is_none() && ident.subpat.is_none())
        });
        let unsigned_tail = matches!(self.unsigned_return, UnsignedReturn::BodyPending);
        if unsigned_tail {
            self.unsigned_return = UnsignedReturn::BodyEntered;
        }

        self.scope_path.push(block_id(node));
        self.in_scope(|collector| {
            let mut previous_statement = None;
            for (index, statement) in node.stmts.iter().enumerate() {
                // A statement behind a predicate that does not hold is discarded after parsing, so
                // it is not in the build being measured. Mutating it emits changes to text the
                // compiler throws away: the crate builds, every test passes, and the mutant is
                // scored as a survivor — telling the reader their tests miss a line that is not in
                // their program, and inflating the denominator with mutants nothing could kill.
                if collector.skipped(stmt_attrs(statement)) {
                    previous_statement = None;
                    continue;
                }

                if collector.wants("try.propagate_to_unwrap")
                    && let Some(previous) = previous_statement
                {
                    collector.record_infallible_try(previous, statement);
                }
                previous_statement = Some(statement);
                collector.statement(statement);

                // Recorded as the block is judged rather than when `visit_local` later fires, because
                // every statement here is examined before the traversal descends into any of them. A
                // deferral noted during the descent would arrive after the assignment that settles it
                // had already been accepted as a candidate.
                if let Stmt::Local(local) = statement {
                    collector.record_declaration(local);
                }

                if
                // #[gamma::skip(logical.and_remove_right, reason = "A nonfinal semicolon-free statement in a valid function body must be a unit/diverging block-like expression. unsigned_zero_spans follows only value tails, not call arguments, assignments, or other unit-producing syntax; a reachable zero along those value tails would make the nonfinal statement nonunit and invalid. Thus only the real final value can acquire a zero marker even without this explicit last-statement filter.", tag = "equivalent")]
                unsigned_tail
                    && index + 1 == node.stmts.len()
                    && let Stmt::Expr(expression, None) = statement
                {
                    collector.in_unsigned_expression(expression, |collector| collector.visit_expr(expression));
                } else {
                    let previous = collector.discarded_result.take();
                    if let Stmt::Expr(expression, Some(_)) = statement {
                        let mut expression = expression;
                        while LocalCalls::nontransforming_attributes(expr_attrs(expression)) {
                            // #[gamma::skip(loop.break_to_continue, loop.delete_break, tag = "timeout", reason = "An exit leaves expression unchanged, so continuing inspects the same call or terminal expression forever.")]
                            match expression {
                                Expr::Paren(paren) => {
                                    // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Without reassignment the same parenthesized expression is inspected forever.")]
                                    expression = &paren.expr;
                                }
                                Expr::Group(group) => {
                                    // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Without reassignment the same grouped expression is inspected forever.")]
                                    expression = &group.expr;
                                }
                                Expr::Call(_) => {
                                    collector.discarded_result = Some(expression.extent().byte_range());
                                    break;
                                }
                                _ => break,
                            }
                        }
                    }
                    visit::visit_stmt(collector, statement);
                    // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "Call semantics reads this exact-span marker before visiting children. Descendants cannot match a saved parent's span, siblings are disjoint, and the next statement takes the marker before setting its own.")]
                    collector.discarded_result = previous;
                }
            }
        });
        let _block = self.scope_path.pop();
        self.resource_transparent = transparent;
    }

    /// Leaves an expression the build does not contain unvisited.
    ///
    /// Statements are handled in `visit_block`, which never reaches this. This covers the expression
    /// positions rustc admits an attribute in, and the ones it does not admit yet, so that enabling
    /// `stmt_expr_attributes` in a crate under measurement does not silently reopen the gap.
    fn visit_expr(&mut self, node: &'ast Expr) {
        if self.skipped(expr_attrs(node)) {
            return;
        }

        let transparent = self.resource_transparent;
        self.resource_transparent &= self.resource_attributes(expr_attrs(node))
            && !matches!(node, Expr::Closure(_) | Expr::Async(_) | Expr::ForLoop(_))
            && !matches!(node, Expr::Match(node) if !resource::supported_match(node))
            && !matches!(node, Expr::If(node) if binds_a_pattern(&node.cond))
            && !matches!(node, Expr::While(node) if binds_a_pattern(&node.cond) && !self.resource_option_loop(&node.cond));
        visit::visit_expr(self, node);
        self.resource_transparent = transparent;
    }

    fn visit_expr_closure(&mut self, node: &'ast ExprClosure) {
        let expected = self.closure_inputs.get(&node.extent().byte_range()).cloned();
        self.in_scope(|collector| {
            for input in &node.inputs {
                collector.bind_pattern(input, expected.as_ref().filter(|_| node.inputs.len() == 1));
            }
            collector.in_nested_return_context(Some(&node.output), |collector| {
                if let Some(expected) = return_type(&node.output) {
                    let whole = node.body.extent().byte_range();
                    let _inserted = collector
                        .statement_blocks
                        .insert(collector.expression_contents.get(&whole).unwrap_or(&whole).clone());
                    collector.in_typed_expression(&node.body, expected, |collector| visit::visit_expr_closure(collector, node));
                } else {
                    visit::visit_expr_closure(collector, node);
                }
            });
        });
    }

    fn visit_expr_async(&mut self, node: &'ast ExprAsync) {
        self.in_nested_return_context(None, |collector| visit::visit_expr_async(collector, node));
    }

    fn visit_expr_unary(&mut self, node: &'ast ExprUnary) {
        // `*` is by far the most common unary operator and has no mutant, so the operand text is
        // never read for one.
        match node.op {
            // Negating zero yields zero, so removing the negation changes nothing.
            UnOp::Neg(_) if is_integer_zero_literal(&node.expr) => {}
            UnOp::Neg(_) => self.emit("unary.remove_neg", node.extent(), self.text_of(node.expr.extent()), 0),
            UnOp::Not(_) => {
                let operand = self.text_of(node.expr.extent());
                let generic_operand = self.type_of_expression(&node.expr).is_some_and(|ty| {
                    matches!(values::strip(ty), Type::Path(path)
                        if path.path.get_ident().is_some_and(|name|
                            self.generics.iter().chain(&self.defaulted).any(|generic| generic == &name.to_string())))
                });
                match self.inferred_expression_type(&node.expr) {
                    Some(ty) if types::contains_unknown_type(&ty) && !generic_operand => {}
                    Some(ty) if types::contains_unknown_type(&ty) => {
                        self.emit_confident("unary.remove_not", node.extent(), operand, 0, Confidence::Optimistic);
                    }
                    Some(ty) if is_borrowed_bool(&ty) => {
                        self.emit("unary.remove_not", node.extent(), format_compact!("*({operand})"), 1);
                    }
                    Some(_) => self.emit("unary.remove_not", node.extent(), operand, 0),
                    None => {
                        self.emit_confident("unary.remove_not", node.extent(), operand, 0, Confidence::Optimistic);
                    }
                }
            }
            _ => {}
        }

        visit::visit_expr_unary(self, node);
    }

    fn visit_expr_if(&mut self, node: &'ast ExprIf) {
        self.condition("cond.negate", "cond.always_true", "cond.always_false", &node.cond);

        let outer = self.undeletable_statements.len();
        if let Some((_, otherwise)) = &node.else_branch {
            if explicitly_nonunit(self.cfg, otherwise)
                && let Some(span) = trailing_continue(self.cfg, &node.then_branch)
            {
                self.undeletable_statements.push(span);
            }

            let then_value = active_statements(&node.then_branch, self.cfg)
                .next_back()
                .and_then(|statement| match statement {
                    Stmt::Expr(tail, None) => Some(tail),
                    _ => None,
                });
            if then_value.is_some_and(|tail| explicitly_nonunit(self.cfg, tail))
                && let Expr::Block(block) = &**otherwise
                && let Some(span) = trailing_continue(self.cfg, &block.block)
            {
                self.undeletable_statements.push(span);
            }
        }

        self.in_scope(|collector| {
            collector.visit_expr(&node.cond);
            collector.visit_block(&node.then_branch);
        });
        if let Some((_, otherwise)) = &node.else_branch {
            self.visit_expr(otherwise);
        }
        self.undeletable_statements.truncate(outer);
    }

    fn visit_expr_let(&mut self, node: &'ast ExprLet) {
        self.visit_expr(&node.expr);
        let expected = self.inferred_expression_type(&node.expr);
        self.bind_pattern(&node.pat, expected.as_ref());
        // #[gamma::skip(stmt.delete_call, reason = "Collector.visit_pat does work only for a top-level Pat::Guard. The parser produces that top-level form for guarded match arms, never local declarations or let-expression conditions; their pattern entry points parse ordinary patterns without a trailing guard. These two calls therefore perform no work on their actual AST producers.", tag = "equivalent")]
        self.visit_pat(&node.pat);
    }

    fn visit_expr_cast(&mut self, node: &'ast ExprCast) {
        if is_unsigned_binding(&node.ty) {
            self.in_unsigned_expression(&node.expr, |collector| collector.visit_expr(&node.expr));
            // #[gamma::skip(stmt.delete_call, reason = "Runtime expressions inside a generic argument or type path can occur only as const arguments, which visit_generic_argument already makes inert. Every nested type is also inert; remaining lifetime, bound, identifier and punctuation visits are no-ops. Treating every generic argument as inert or omitting these type/path continuations therefore changes neither candidates nor retained runtime binding state.", tag = "equivalent")]
            visit::visit_type(self, &node.ty);
        } else {
            visit::visit_expr_cast(self, node);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast ExprWhile) {
        self.loops.push(LoopContext {
            label: node.label.as_ref().map(|label| label.name.ident.to_string()),
            produces_value: false,
            proof: self.resource_proof(&Expr::While(node.clone())),
        });
        // Only the negation, because a `while` forced to `true` never terminates and one forced to
        // `false` is the loop deleted — the first costs a full timeout to reach a verdict already
        // available more cheaply, and the second is what statement deletion asks.
        if
        // #[gamma::skip(logical.and_remove_right, reason = "These are allocation/text-construction prefilters for selected mutators. Their final emit path rechecks wants before recording a candidate or advancing identity state. The newly executed text construction and eligibility queries are read-only; an unselected mutator remains unselected at the authoritative emission gate.", tag = "equivalent")]
        !binds_a_pattern(&node.cond) && self.wants("cond.negate") {
            let span = node.cond.extent();
            let negated = self.negation_of(span);

            self.emit("cond.negate", span, negated, 0);
        }

        self.in_scope(|collector| {
            collector.visit_expr(&node.cond);
            collector.visit_block(&node.body);
        });
        if let Some(context) = self.loops.pop()
            && let Some(proof) = context.proof
            && let Some(proofs) = &mut self.resource_callers
        {
            if proofs.len() == 64 {
                self.resource_callers = None;
            } else {
                proofs.push(proof);
            }
        }
    }

    fn visit_expr_for_loop(&mut self, node: &'ast ExprForLoop) {
        self.loops.push(LoopContext {
            label: node.label.as_ref().map(|label| label.name.ident.to_string()),
            produces_value: false,
            proof: None,
        });
        self.visit_expr(&node.expr);
        let item = self
            .inferred_expression_type(&node.expr)
            .and_then(|ty| self.inferred_iterator_item(&ty));
        self.in_scope(|collector| {
            collector.bind_pattern(&node.pat, item.as_ref());
            collector.visit_block(&node.body);
        });
        let _ = self.loops.pop();
    }

    fn visit_expr_loop(&mut self, node: &'ast ExprLoop) {
        self.loops.push(LoopContext {
            label: node.label.as_ref().map(|label| label.name.ident.to_string()),
            produces_value: loop_produces_value(node) || self.value_required_loops.contains(&node.extent().byte_range()),
            proof: self.resource_proof(&Expr::Loop(node.clone())),
        });
        visit::visit_expr_loop(self, node);
        let _ = self.loops.pop();
    }

    fn visit_arm(&mut self, node: &'ast Arm) {
        if !self.skipped(&node.attrs) {
            self.in_scope(|collector| {
                collector.bind_pattern(&node.pat, None);
                visit::visit_arm(collector, node);
            });
        }
    }

    fn visit_expr_match(&mut self, node: &'ast ExprMatch) {
        self.match_arms(node);
        let outer = self.undeletable_statements.len();
        let expected = self.inferred_expression_type(&node.expr);
        if node.arms.iter().any(|arm| {
            if self.skipped(&arm.attrs) {
                return false;
            }
            self.in_scope(|collector| {
                collector.bind_pattern(&arm.pat, expected.as_ref());
                collector.known_nonunit_match_arm(&arm.body)
            })
        }) {
            for arm in &node.arms {
                mandatory_tail_statements(self.cfg, &arm.body, &mut self.undeletable_statements);
            }
        }
        self.visit_expr(&node.expr);
        let expected = self.inferred_expression_type(&node.expr);
        for arm in &node.arms {
            if !self.skipped(&arm.attrs) {
                self.in_scope(|collector| {
                    collector.bind_pattern(&arm.pat, expected.as_ref());
                    visit::visit_arm(collector, arm);
                });
            }
        }
        self.undeletable_statements.truncate(outer);
    }

    fn visit_expr_struct(&mut self, node: &'ast ExprStruct) {
        self.struct_fields(node);
        // #[gamma::skip(stmt.delete_call, reason = "Runtime expressions inside a generic argument or type path can occur only as const arguments, which visit_generic_argument already makes inert. Every nested type is also inert; remaining lifetime, bound, identifier and punctuation visits are no-ops. Treating every generic argument as inert or omitting these type/path continuations therefore changes neither candidates nor retained runtime binding state.", tag = "equivalent")]
        visit::visit_path(self, &node.path);
        for field in &node.fields {
            if self.skipped(&field.attrs) {
                continue;
            }
            let expected = match &field.member {
                Member::Named(name) => self.declared_types.get(&name.to_string()).and_then(Option::as_ref).cloned(),
                Member::Unnamed(_) => None,
            };
            if let Some(expected) = expected {
                if field.colon_token.is_some() {
                    self.in_typed_expression(&field.expr, &expected, |collector| {
                        if unsigned_context(&expected) {
                            collector.in_unsigned_expression(&field.expr, |collector| collector.visit_expr(&field.expr));
                        } else {
                            collector.visit_expr(&field.expr);
                        }
                    });
                } else {
                    // #[gamma::skip(stmt.delete_call, reason = "The exact deletion is the KNOWN-type shorthand field branch, not the unknown-layout branch covered by the old literal-initializer test. A parsed shorthand value is a plain one-identifier ExprPath. This branch does not establish an expected-type context; admissible_default_spans/reusable_payload_spans do not descend into ExprStruct, so even a field named None has no marker. visit_expr_path otherwise only traverses this childless path and emits nothing; generic/place perturbation is not performed here.", tag = "equivalent")]
                    self.visit_expr(&field.expr);
                }
            } else {
                self.visit_expr(&field.expr);
            }
        }
        if let Some(rest) = &node.rest {
            self.visit_expr(rest);
        }
    }

    fn visit_expr_range(&mut self, node: &'ast ExprRange) {
        // A range with no end has no boundary to move, and one with no start is still a boundary
        // worth moving, so only the end is required.
        if let Some(end) = node.end.as_ref() {
            let operator = if matches!(node.limits, RangeLimits::HalfOpen(_)) {
                "+"
            } else {
                "-"
            };
            if self.unsupported_range_unit(end, operator) {
                visit::visit_expr_range(self, node);
                return;
            }
            let start = node.start.as_ref().map_or_else(CompactString::default, |start| {
                let text = self.text_of(start.extent());

                format_compact!("({text})")
            });

            let end_text = self.text_of(end.extent());
            let floating = self.is_known_float(end) || node.start.as_ref().is_some_and(|start| self.is_known_float(start));
            let unit = if floating { "1.0" } else { "1" };

            // Moving the endpoint keeps Range and RangeInclusive guard branches type-compatible.
            // Integer shifts cover or omit one endpoint; floating shifts are arithmetic unit
            // shifts, not adjacent-float steps or equivalent inclusivity swaps.
            match node.limits {
                RangeLimits::HalfOpen(_) => {
                    self.emit(
                        "range.exclusive_to_inclusive",
                        node.extent(),
                        format_compact!("{start}..(({end_text}) + {unit})"),
                        0,
                    );
                }
                RangeLimits::Closed(_) => {
                    self.emit(
                        "range.inclusive_to_exclusive",
                        node.extent(),
                        format_compact!("{start}..=(({end_text}) - {unit})"),
                        0,
                    );
                }
            }

            self.perturb(end);
        }

        if let Some(start) = node.start.as_ref() {
            self.perturb(start);
        }

        visit::visit_expr_range(self, node);
    }

    fn visit_expr_break(&mut self, node: &'ast ExprBreak) {
        // A labelled `break` may be leaving a labelled block rather than a loop, and `continue`
        // cannot leave a block. A `break` carrying a value decides the type of its loop, which
        // `continue` cannot supply.
        if node.expr.is_none()
            && node.label.is_none()
            && self.admit_ownership_edit(node.extent().byte_range(), &node.extent().byte_range(), true)
        {
            self.emit_shaped("loop.break_to_continue", node.extent(), "continue", 0, Shape::Break);
        }
        if let Some(value) = node.expr.as_ref()
            && !(self.standard_default_replacement()
                && (self.expression_is_unbounded_generic(value)
                    || self
                        .inferred_expression_type(value)
                        .is_some_and(|ty| self.types().lacks_default(&ty))))
        {
            self.emit("loop.break_value_default", value.extent(), "Default::default()", 0);
        }

        visit::visit_expr_break(self, node);
    }

    fn visit_expr_continue(&mut self, node: &'ast ExprContinue) {
        if !self.admit_ownership_edit(node.extent().byte_range(), &node.extent().byte_range(), true) {
            // #[gamma::skip(stmt.delete_call, reason = "The default binary-operator and continue-expression continuations visit punctuation tokens and an optional label/identifier only. Collector has no behavioral visitor for those token/identifier nodes; they neither emit candidates nor alter binding state.", tag = "equivalent")]
            visit::visit_expr_continue(self, node);
            return;
        }
        let target = node.label.as_ref().map(|label| label.ident.to_string());
        let requires_value = target.as_ref().map_or_else(
            || self.loops.last().is_some_and(|context| context.produces_value),
            |target| {
                self.loops
                    .iter()
                    .rev()
                    .find(|context| context.label.as_ref() == Some(target))
                    .is_some_and(|context| context.produces_value)
            },
        );

        if requires_value {
            // #[gamma::skip(stmt.delete_call, reason = "a continue has no expression children and its label contains no mutable expression")]
            visit::visit_expr_continue(self, node);
            return;
        }

        // A label on a `continue` can only name a loop, so the same label is always valid on a
        // `break`.
        let replacement = node
            .label
            .as_ref()
            .map_or_else(|| CompactString::new("break"), |label| format_compact!("break {label}"));

        self.emit_shaped("loop.continue_to_break", node.extent(), replacement, 0, Shape::Continue);

        // #[gamma::skip(stmt.delete_call, reason = "a continue has no expression children and its label contains no mutable expression")]
        visit::visit_expr_continue(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        self.perturb_arguments(callee_name(&node.func).as_deref(), &node.args);
        self.call_semantics(node);
        self.regex_semantics(node);
        self.control_flow_constructor(node);

        // `Some(v)`, `Ok(v)` and `Err(v)` decide, at the point it is decided, whether a value is
        // present and whether an operation succeeded. Replacing a whole function can only ask that
        // question a function at a time; this asks it at the site.
        if node.args.len() == 1 {
            match callee_name(&node.func).as_deref() {
                _ if self.some_constructor(&node.func) => self.emit("option.some_to_none", node.extent(), "None", 0),
                Some("Ok") if !self.foreign_error_return && self.admissible_defaults.contains(&node.extent().byte_range()) => {
                    self.emit("result.ok_to_err", node.extent(), "Err(Default::default())", 0);
                }
                Some("Ok") if self.reusable_payload(&node.extent().byte_range()).is_some() => {
                    let value = self.reusable_payload(&node.extent().byte_range()).unwrap_or_default().to_owned();
                    self.emit("result.ok_to_err", node.extent(), format_compact!("Err({value})"), 0);
                }
                Some("Err") if self.admissible_defaults.contains(&node.extent().byte_range()) => {
                    self.emit("result.err_to_ok", node.extent(), "Ok(Default::default())", 0);
                }
                Some("Err") if self.reusable_payload(&node.extent().byte_range()).is_some() => {
                    let value = self.reusable_payload(&node.extent().byte_range()).unwrap_or_default().to_owned();
                    self.emit("result.err_to_ok", node.extent(), format_compact!("Ok({value})"), 0);
                }
                _ => {}
            }
        }

        self.visit_expr(&node.func);
        let parameter_types = self
            .call_signature(&node.func)
            .map(|signature| calls::Calls::parameters(signature, self.cfg));
        let cfg = self.cfg;
        for (index, argument) in node.args.iter().filter(|argument| !cfg.skip_gate(expr_attrs(argument))).enumerate() {
            if let Some(expected) = parameter_types.as_ref().and_then(|parameters| parameters.get(index)) {
                self.in_typed_expression(argument, expected, |collector| {
                    if unsigned_context(expected) {
                        collector.in_unsigned_expression(argument, |collector| collector.visit_expr(argument));
                    } else {
                        collector.visit_expr(argument);
                    }
                });
            } else if standard_unsigned_argument(&node.func, index, self.current_imports()) {
                self.in_unsigned_expression(argument, |collector| collector.visit_expr(argument));
            } else {
                self.visit_expr(argument);
            }
        }
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        self.ordering_variant(node);
        // A bare `None` in expression position. Patterns never reach here, because `visit_pat`
        // stops the traversal before a pattern's interior is examined at all.
        if
        // #[gamma::skip(logical.and_remove_left, reason = "The marker producers record path-expression spans only for bare None. Their other recorded sites are complete Ok/Err calls, whose spans strictly contain the callee path plus argument parentheses and cannot equal an ExprPath span. Thus membership already implies this visited path is None.", tag = "equivalent")]
        node.path.is_ident("None") && self.admissible_defaults.contains(&node.extent().byte_range()) {
            self.emit("option.none_to_some", node.extent(), "Some(Default::default())", 0);
        } else if
        // #[gamma::skip(logical.and_remove_left, reason = "The marker producers record path-expression spans only for bare None. Their other recorded sites are complete Ok/Err calls, whose spans strictly contain the callee path plus argument parentheses and cannot equal an ExprPath span. Thus membership already implies this visited path is None.", tag = "equivalent")]
        node.path.is_ident("None") && self.reusable_payload(&node.extent().byte_range()).is_some() {
            let value = self.reusable_payload(&node.extent().byte_range()).unwrap_or_default().to_owned();
            self.emit("option.none_to_some", node.extent(), format_compact!("Some({value})"), 0);
        }

        // #[gamma::skip(stmt.delete_call, reason = "an expression path contains no child expressions or declarations handled by Collector")]
        visit::visit_expr_path(self, node);
    }

    fn visit_expr_assign(&mut self, node: &'ast syn::ExprAssign) {
        // What is assigned is what the rest of the function reads, so replacing it with the type's
        // default asks whether anything downstream depends on the value rather than the write.
        if !is_default_call(&node.right, &self.declarations.paths, &self.defaulted)
            && self
                .type_of_place_in_scope(&node.left, &self.scope_path)
                .is_some_and(|(ty, scope, imports)| self.types_with_in_scope(scope, imports).has_default(ty))
        {
            self.emit("assign_value.default", node.right.extent(), "Default::default()", 0);
        }

        self.visit_expr(&node.left);
        if self.is_known_unsigned(&node.left) {
            self.in_unsigned_expression(&node.right, |collector| collector.visit_expr(&node.right));
        } else if self.is_known_signed(&node.left) {
            self.in_signed_expression(&node.right, |collector| collector.visit_expr(&node.right));
        } else {
            self.visit_expr(&node.right);
        }
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        let receiver = self.inferred_expression_type(&node.receiver);

        self.perturb_arguments(Some(method.as_str()), &node.args);
        self.rename_method(node, &method, receiver.as_ref());
        self.method_semantics(node, &method, receiver.as_ref());
        self.enum_predicate(node, &method, receiver.as_ref());

        // The receiver is ordinary code and is traversed; the message is not descended into at all.
        // Renaming the call itself is still offered above, because `expect` and `unwrap_or_default`
        // differ in what the program does rather than in what it says on the way down.
        if is_diagnostic_message(&method, node.args.len()) {
            self.visit_expr(&node.receiver);
            return;
        }

        if method == "as_slice"
            && let Expr::Array(array) = &*node.receiver
        {
            for element in &array.elems {
                self.visit_expr(element);
            }
            for argument in &node.args {
                self.visit_expr(argument);
            }
            return;
        }

        let inferred = receiver.as_ref().and_then(|receiver| {
            if matches!(
                method.as_str(),
                "any" | "all" | "find" | "filter" | "position" | "rposition" | "find_map" | "filter_map" | "for_each"
            ) && node.args.len() == 1
            {
                let Expr::Closure(closure) =
                // #[gamma::skip(try.propagate_to_unwrap, reason = "The any/all branch guards args.len()==1 before inspecting args.first(). The singleton is also last, and its first element cannot be None.", tag = "equivalent")]

                // #[gamma::skip(iter.first_to_last, reason = "The any/all branch guards args.len()==1 before inspecting args.first(). The singleton is also last, and its first element cannot be None.", tag = "equivalent")]
                node.args.first()? else {
                    return None;
                };
                let item = self.inferred_iterator_item(receiver)?;
                let item = if matches!(method.as_str(), "find" | "filter") {
                    syn::parse_quote!(&#item)
                } else {
                    item
                };
                return Some((closure.extent().byte_range(), item));
            }
            let types = self.types();
            let result = types.supports_result_api(receiver);
            if !result && !types.supports_option_api(receiver) {
                return None;
            }
            let (argument, payload) = match method.as_str() {
                "map" | "and_then" | "is_some_and" => (0, 0),
                "map_or" | "map_or_else" => (1, 0),
                "map_err" | "or_else" if result => (0, 1),
                _ => return None,
            };
            let argument = node.args.get(argument)?;
            let Expr::Closure(closure) = argument else { return None };
            let payload = types.payload(receiver, payload)?.into_owned();
            Some((closure.extent().byte_range(), payload))
        });
        let prior = inferred
            .as_ref()
            .and_then(|(span, ty)| self.closure_inputs.insert(span.clone(), ty.clone()));
        visit::visit_expr_method_call(self, node);
        if let Some((span, _)) = inferred {
            if let Some(prior) = prior {
                let _removed = self.closure_inputs.insert(span, prior);
            } else {
                let _removed = self.closure_inputs.remove(&span);
            }
        }
    }

    fn visit_expr_index(&mut self, node: &'ast ExprIndex) {
        self.perturb(&node.index);
        self.visit_expr(&node.expr);
        self.in_unsigned_expression(&node.index, |collector| collector.visit_expr(&node.index));
    }

    fn visit_expr_return(&mut self, node: &'ast ExprReturn) {
        // An integer-literal return value is left to the literal family, which already offers the
        // same `+ 1` / `- 1` neighbours (and more) for it; perturbing it here as well would only
        // duplicate those mutants. A non-literal value -- a variable, a call -- is not covered
        // elsewhere, so it is still perturbed here.
        if self.numeric_return
            && let Some(value) = node.expr.as_ref()
            && !matches!(&**value, Expr::Lit(ExprLit { lit: Lit::Int(_), .. }))
        {
            let floating = self
                .expected_return
                .as_ref()
                .is_some_and(|ty| resolve_type(self.types().resolve_alias(ty)) == Kind::Float);
            self.perturb_with_confidence(value, floating, Confidence::Proven);
        }

        if let Some(value) = node.expr.as_ref()
            && let Some(expected) = self.expected_return.as_ref()
            && self.can_directly_default(expected)
        {
            let included = !self.expression_is_known_default_for_type(value, expected);
            self.emit_at_conditionally(
                "return_value.default",
                value.extent().byte_range(),
                "Default::default()",
                0,
                Shape::Expr,
                Confidence::Proven,
                included,
            );
        }

        let visit = |collector: &mut Self| {
            if matches!(collector.unsigned_return, UnsignedReturn::BodyPending | UnsignedReturn::BodyEntered)
                && let Some(value) = node.expr.as_ref()
            {
                collector.in_unsigned_expression(value, |collector| collector.visit_expr(value));
            } else {
                visit::visit_expr_return(collector, node);
            }
        };

        if let Some(expected) = self.expected_return.clone()
            && let Some(value) = node.expr.as_ref()
        {
            self.in_typed_expression(value, &expected, visit);
        } else {
            visit(self);
        }
    }

    fn visit_expr_lit(&mut self, node: &'ast ExprLit) {
        let span = node.extent();

        match &node.lit {
            Lit::Int(value) => {
                let digits = value.base10_digits();

                // Replacement indices are stable identity assignments: canonical boundary values
                // precede directional perturbations, and existing assignments must not be reused.
                // The perturbations go first so that where they collide with the value family on a
                // small literal — `0` becoming `1` is both an increment and a "to one" — the name
                // that survives is the one a reader checking a boundary is looking for.
                if let Ok(parsed) = digits.parse::<i64>() {
                    // Checked, because the literal may be `i64::MAX`: wrapping would offer
                    // `i64::MIN` as an "increment", and the unchecked form panics in a debug build.
                    if let Some(incremented) = parsed.checked_add(1) {
                        self.emit("literal.int_increment", span, incremented.to_string(), 2);
                    }

                    let unsigned_zero =
                        digits == "0" && (value.suffix().starts_with('u') || self.unsigned_zeros.contains(&span.byte_range()));

                    if !unsigned_zero && let Some(decremented) = parsed.checked_sub(1) {
                        let confidence =
                            if digits != "0" || value.suffix().starts_with('i') || self.signed_zeros.contains(&span.byte_range()) {
                                Confidence::Proven
                            } else {
                                Confidence::Optimistic
                            };
                        self.emit_confident("literal.int_decrement", span, decremented.to_string(), 3, confidence);
                    }
                }

                // Offering zero at an existing zero site is rejected as a no-op by `emit_at`.
                // #[gamma::skip(cond.always_true, reason = "emit_at rejects the additional zero-to-zero candidate as a no-op")]
                if digits != "0" {
                    self.emit("literal.int_to_zero", span, "0", 0);
                }

                if digits != "1" {
                    self.emit("literal.int_to_one", span, "1", 1);
                }
            }

            Lit::Bool(value) => {
                self.emit("literal.bool_flip", span, (!value.value).to_string(), 0);
            }

            Lit::Str(value) => {
                let text = value.value();

                if !text.is_empty() {
                    self.emit("literal.str_to_empty", span, "\"\"", 0);
                }

                // Replacing `"xyzzy"` with `"xyzzy"` is the original program.
                // #[gamma::skip(cond.always_true, reason = "at an `\"xyzzy\"` site this only offers the original text, which `emit_at` rejects as a no-op")]
                if text != XYZZY {
                    self.emit("literal.str_to_xyzzy", span, "\"xyzzy\"", 1);
                }
            }

            Lit::Float(value) => {
                let suffix = value.suffix();
                let digits = value.base10_digits();
                if
                // #[gamma::skip(logical.and_remove_right, reason = "The SourceFile parser tries syn::LitInt before LitFloat. Integer-only 0/1 spellings with f32/f64 suffixes still produce LitInt. Parser-produced LitFloat spellings retain a decimal point or exponent in base10_digits: syn 3.0.4 parse_lit_float removes only underscores and positive exponent signs, never '.' or 'e'. Its digits cannot equal bare 0/1, empty, or xyzzy, making these secondary comparisons redundant.", tag = "equivalent")]
                digits != "0.0"
                    && digits !=
                // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "The SourceFile parser tries syn::LitInt before LitFloat. Integer-only 0/1 spellings with f32/f64 suffixes still produce LitInt. Parser-produced LitFloat spellings retain a decimal point or exponent in base10_digits: syn 3.0.4 parse_lit_float removes only underscores and positive exponent signs, never '.' or 'e'. Its digits cannot equal bare 0/1, empty, or xyzzy, making these secondary comparisons redundant.", tag = "equivalent")]
                "0"
                {
                    self.emit("literal.float_to_zero", span, format_compact!("0.0{suffix}"), 0);
                }
                if
                // #[gamma::skip(logical.and_remove_right, reason = "The SourceFile parser tries syn::LitInt before LitFloat. Integer-only 0/1 spellings with f32/f64 suffixes still produce LitInt. Parser-produced LitFloat spellings retain a decimal point or exponent in base10_digits: syn 3.0.4 parse_lit_float removes only underscores and positive exponent signs, never '.' or 'e'. Its digits cannot equal bare 0/1, empty, or xyzzy, making these secondary comparisons redundant.", tag = "equivalent")]
                digits != "1.0"
                    && digits !=
                // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "The SourceFile parser tries syn::LitInt before LitFloat. Integer-only 0/1 spellings with f32/f64 suffixes still produce LitInt. Parser-produced LitFloat spellings retain a decimal point or exponent in base10_digits: syn 3.0.4 parse_lit_float removes only underscores and positive exponent signs, never '.' or 'e'. Its digits cannot equal bare 0/1, empty, or xyzzy, making these secondary comparisons redundant.", tag = "equivalent")]
                "1"
                {
                    self.emit("literal.float_to_one", span, format_compact!("1.0{suffix}"), 1);
                }
                if value.base10_parse::<f64>().is_ok_and(|number| number != 0.0) {
                    self.emit("literal.float_negate", span, format_compact!("-{}", self.text_of(span)), 2);
                }
            }

            Lit::Char(value) => {
                if value.value() != '\0' {
                    self.emit("literal.char_to_nul", span, "'\\0'", 0);
                }
                // Printable ASCII sentinels keep reports readable while guaranteeing a distinct
                // replacement without needing locale- or Unicode-sensitive classification.
                let distinct = if value.value() == 'x' { "'y'" } else { "'x'" };
                self.emit("literal.char_to_distinct", span, distinct, 1);
            }

            Lit::Byte(value) => {
                if value.value() != b'\0' {
                    self.emit("literal.byte_to_nul", span, "b'\\0'", 0);
                }
                // Use the same readable, always-distinct sentinel policy as character literals.
                let distinct = if value.value() == b'x' { "b'y'" } else { "b'x'" };
                self.emit("literal.byte_to_distinct", span, distinct, 1);
            }

            _ => {}
        }

        // #[gamma::skip(stmt.delete_call, reason = "a literal is a leaf syntax node, so recursive descent cannot alter collector state")]
        visit::visit_expr_lit(self, node);
    }

    fn visit_expr_array(&mut self, node: &'ast ExprArray) {
        self.reverse_elements("collection.reverse_array", node.extent().byte_range(), &node.elems);
        visit::visit_expr_array(self, node);
    }

    fn visit_expr_try(&mut self, node: &'ast ExprTry) {
        if
        // #[gamma::skip(cond.always_true, reason = "These are allocation/text-construction prefilters for selected mutators. Their final emit path rechecks wants before recording a candidate or advancing identity state. The newly executed text construction and eligibility queries are read-only; an unselected mutator remains unselected at the authoritative emission gate.", tag = "equivalent")]
        self.wants("try.propagate_to_unwrap") {
            let value = self.text_of(node.expr.extent());
            self.emit_at_conditionally(
                "try.propagate_to_unwrap",
                node.extent().byte_range(),
                format_compact!("::gamma_rt::panic_on_failure({value})?"),
                0,
                Shape::Expr,
                Confidence::Proven,
                !self.infallible_tries.contains(&node.extent().byte_range()) && !self.try_is_infallible(&node.expr),
            );
        }
        visit::visit_expr_try(self, node);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod mutation_tests {
    use syn::{ExprGroup, token};

    use super::*;
    use crate::ops::collect::collect_in;

    fn candidates(source: &str, names: &str) -> Vec<Candidate> {
        let file = SourceFile::parse("mutation.rs", source.to_owned()).expect("fixture parses");
        let selection = Selection::parse(names).expect("selectors resolve");
        collect_in(&file, &selection, &CfgSet::unconditional())
    }

    #[test]
    fn result_fallback_mutations_keep_proven_confidence_without_explicit_opt_in() {
        for (source, mutator) in [
            (
                "fn f(value: Result<u8, ()>) -> u8 { value.unwrap_or(7) }",
                "fallback.unwrap_or_to_default",
            ),
            (
                "fn f(value: Result<u8, ()>) -> u8 { value.unwrap_or_else(|_| 7) }",
                "fallback.unwrap_or_else_to_default",
            ),
            (
                "fn f(value: Result<u8, ()>) -> u8 { value.map_or(7, |n| n) }",
                "fallback.map_or_to_default",
            ),
            (
                "fn f(value: Result<u8, ()>) -> u8 { value.map_or_else(|_| 7, |n| n) }",
                "fallback.map_or_else_to_default",
            ),
        ] {
            let found = candidates(source, mutator);
            assert_eq!(found.len(), 1, "{source}");
            assert_eq!(found[0].confidence, Confidence::Proven, "{source}");
            assert!(found[0].replacement.contains("default"), "{source}");
        }
    }

    #[test]
    fn parameter_shadows_omit_only_provably_unused_primitive_bindings() {
        let found = candidates(
            "struct Events; impl Events { fn convergence_activity(&mut self, _round: u32, unviable: usize, _proof: usize) { self.convergence_progress(unviable); } }",
            "parameter.default_shadow",
        );
        assert_eq!(found.len(), 1);
        assert!(found[0].replacement.contains("let unviable: usize = Default::default();"));
        assert_eq!(found[0].replacement_index, 2);
        for (source, expected) in [
            ("fn f(unused: u32) { consume(); }", 0),
            ("fn f(_used: u32) { consume(_used); }", 1),
            ("fn f(r#unused: u32) { consume(r#unused); }", 1),
            ("fn f(unused: u32) { consume(r#unused); }", 1),
            ("fn f(r#unused: u32) { consume(unused); }", 1),
            ("fn f(unused: bool) { consume(); }", 0),
            ("fn f(unused: f64) { consume(); }", 0),
            ("fn f(unused: String) { consume(); }", 1),
            ("#[derive(Default)] struct u32; fn f(unused: u32) { consume(); }", 1),
            ("fn f<T: Default>(unused: T) { consume(); }", 1),
            ("fn f(unused: u32) { captures_parameter!(); }", 1),
            ("fn f(unused: u32) { #[transform] consume(); }", 1),
            ("#[transform] fn f(unused: u32) { consume(); }", 1),
            ("struct Subject; #[transform] impl Subject { fn f(unused: u32) { consume(); } }", 1),
            ("struct Subject; impl Subject { fn f(unused: u32) { consume(); } }", 0),
            (
                "struct Subject; #[allow(dead_code)] impl Subject { fn f(unused: u32) { consume(); } }",
                0,
            ),
            (
                "struct Subject; #[transform] impl Subject { fn first(unused: u32) { consume(); } } impl Subject { fn second(unused: u32) { consume(); } }",
                1,
            ),
            ("fn f(unused: u32) { struct Default; consume(); }", 1),
            (
                "struct Default; impl Default { fn default() -> u32 { side_effect(); 0 } } fn f(unused: u32) { consume(); }",
                1,
            ),
        ] {
            assert_eq!(candidates(source, "parameter.default_shadow").len(), expected, "{source}");
        }
    }

    #[test]
    fn exact_candidate_text_indices_shapes_and_paths_are_observable() {
        let found = candidates(
            r#"fn ordinary(flag: bool, value: usize) -> usize {
                if flag { consume(value, 2); }
                let _ = Some(0); let _: Option<u8> = None; let _ = "value"; value
            }
            fn iter() -> impl Iterator<Item = usize> { core::iter::once(1) }"#,
            "cond.negate,cond.always_true,cond.always_false,option.some_to_none,option.none_to_some,literal.int_increment,literal.int_decrement,literal.str_to_empty,literal.str_to_xyzzy,expr.increment,expr.decrement,fn_value",
        );

        assert!(found.iter().any(|c| c.mutator == "cond.negate" && c.replacement == "!(flag)"));
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "cond.always_true" && c.replacement_index == 1 && c.replacement == "true")
        );
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "cond.always_false" && c.replacement_index == 2 && c.replacement == "false")
        );
        assert!(found.iter().any(|c| c.mutator == "option.some_to_none" && c.replacement == "None"));
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "option.none_to_some" && c.replacement == "Some(Default::default())")
        );
        assert!(found.iter().any(|c| c.mutator == "literal.str_to_empty" && c.replacement == "\"\""));
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "literal.str_to_xyzzy" && c.replacement == "\"xyzzy\"")
        );
        assert!(found.iter().any(|c| c.item_path.as_ref() == "ordinary" && c.shape == Shape::Block));
        assert!(found.iter().any(|c| c.item_path.as_ref() == "iter" && c.shape == Shape::IterBlock));
    }

    #[test]
    fn collection_match_struct_range_and_loop_boundaries_are_observable() {
        let found = candidates(
            r"
                #[derive(Default)] struct S { a: usize, b: usize }
                fn f(mut value: usize, stop: usize, base: S) {
                    value += 1;
                    match value { 0 if value > 1 => {}, 1 => {}, _ => {} }
                    let _ = S { a: value, b: 2, ..base };
                    let _ = vec![10, 20, 30];
                    for index in value..stop { consume(index); }
                    loop { continue; } loop { break; }
                }
            ",
            "assign.add_to_sub,stmt.delete_assign,match_guard.negate,match_guard.always_true,match_guard.always_false,match_arm.never_matches,struct_field.omit,collection.omit_element,range.exclusive_to_inclusive,expr.increment,expr.decrement,loop.continue_to_break,loop.break_to_continue",
        );

        assert_eq!(found.iter().filter(|c| c.mutator == "struct_field.omit").count(), 2);
        assert_eq!(found.iter().filter(|c| c.mutator == "collection.omit_element").count(), 3);
        assert_eq!(found.iter().filter(|c| c.mutator == "match_arm.never_matches").count(), 1);
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "assign.add_to_sub" && c.replacement == "value -= (1)")
        );
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "range.exclusive_to_inclusive" && c.replacement == "(value)..((stop) + 1)")
        );
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "loop.continue_to_break" && c.replacement == "break")
        );
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "loop.break_to_continue" && c.replacement == "continue")
        );
    }

    #[test]
    fn configuration_const_and_scope_state_change_candidate_population() {
        assert!(candidates("fn f() { #[cfg(test)] consume(1 + 2); }", "stmt.delete_call,arith.add_to_sub").is_empty());
        assert!(candidates("const N: usize = 1 + 2; static S: usize = 3 + 4;", "arith.add_to_sub").is_empty());

        let found = candidates(
            "fn outer(value: usize) -> usize { { let value: String = String::new(); consume(value); } fn inner(value: String) { consume(value); } value }",
            "expr.increment,expr.decrement,stmt.delete_call",
        );
        assert!(
            found
                .iter()
                .any(|c| c.mutator == "expr.increment" && c.item_path.as_ref() == "outer")
        );
        assert!(
            !found
                .iter()
                .any(|c| c.mutator == "expr.increment" && c.item_path.as_ref() == "outer::inner")
        );
    }

    fn grouped(expression: Expr) -> Expr {
        Expr::Group(ExprGroup {
            attrs: Vec::new(),
            group_token: token::Group::default(),
            expr: Box::new(expression),
        })
    }

    #[test]
    fn numeric_literal_wrappers_preserve_primitive_evidence() {
        assert!(is_numeric_literal_expression(&syn::parse_quote!(1)));
        assert!(is_numeric_literal_expression(&syn::parse_quote!((1.0))));
        assert!(is_numeric_literal_expression(&grouped(syn::parse_quote!(1))));
        assert!(is_numeric_literal_expression(&syn::parse_quote!(-1)));
        assert!(!is_numeric_literal_expression(&syn::parse_quote!(value)));
    }

    #[test]
    fn transparent_groups_preserve_collector_classification() {
        let zero = grouped(syn::parse_quote!(0));
        let mut zero_spans = Vec::new();
        unsigned_zero_spans(&CfgSet::unconditional(), &zero, &mut zero_spans);
        assert_eq!(zero_spans.len(), 1);

        let iterator = grouped(syn::parse_quote!(values.map(|_| 0)));
        let mut iterator_spans = Vec::new();
        unsigned_iterator_source_spans(&CfgSet::unconditional(), &iterator, &mut iterator_spans);
        assert_eq!(iterator_spans.len(), 1);
        unsigned_iterator_source_spans(
            &CfgSet::unconditional(),
            &syn::parse_quote!((values.inspect(log).map(|_| 0))),
            &mut iterator_spans,
        );
        assert_eq!(iterator_spans.len(), 2);
        unsigned_iterator_source_spans(
            &CfgSet::unconditional(),
            &syn::parse_quote!(values.inspect(log)),
            &mut iterator_spans,
        );
        assert_eq!(iterator_spans.len(), 2);
        unsigned_iterator_source_spans(&CfgSet::unconditional(), &syn::parse_quote!(value), &mut iterator_spans);
        assert_eq!(iterator_spans.len(), 2);

        let value_loop = grouped(syn::parse_quote!(loop {
            break 1;
        }));
        let mut loop_spans = Vec::new();
        value_position_loop_spans(&CfgSet::unconditional(), &value_loop, &mut loop_spans);
        assert_eq!(loop_spans.len(), 1);

        assert!(explicitly_nonunit(&CfgSet::unconditional(), &syn::parse_quote!((1,))));
        assert!(explicitly_nonunit(&CfgSet::unconditional(), &syn::parse_quote!((1))));
        assert!(explicitly_nonunit(&CfgSet::unconditional(), &grouped(syn::parse_quote!(1))));
        assert!(!type_has_first(&syn::parse_quote!(String)));
        assert!(!type_has_first(&syn::parse_quote!((String,))));
    }

    #[test]
    fn transparent_expression_forms_preserve_default_and_type_evidence() {
        let file = SourceFile::parse("mutation.rs", "fn f() {}".to_owned()).expect("fixture parses");
        let selection = Selection::parse("fallback,expr.increment").expect("selectors resolve");
        let cfg = CfgSet::unconditional();
        let defaults = Defaults::default();
        let mut collector = Collector::new(&file, &selection, selection.errors(), &cfg, &defaults);
        collector.bind_type("value".to_owned(), syn::parse_quote!(usize));
        assert!(collector.is_primitive_numeric_associated_call(&syn::parse_quote!(u32::from(value))));
        assert!(!collector.is_primitive_numeric_associated_call(&syn::parse_quote!(custom::u32::from(value))));
        assert!(!collector.is_primitive_numeric_associated_call(&syn::parse_quote!((u32::from)(value))));
        assert!(!collector.is_primitive_numeric_associated_call(&syn::parse_quote!(<u32 as custom::Convert>::from(value))));
        assert!(!collector.is_primitive_numeric_associated_call(&syn::parse_quote!(from(value))));
        let value: Expr = syn::parse_quote!(value);
        let declaration_imports = collector.imports_of_expression(&value);
        assert!(!core::ptr::eq(declaration_imports, collector.current_imports()));
        for expression in [
            syn::parse_quote!((value)),
            grouped(syn::parse_quote!(value)),
            syn::parse_quote!(*value),
        ] {
            assert!(core::ptr::eq(collector.imports_of_expression(&expression), declaration_imports));
        }
        assert!(core::ptr::eq(
            collector.imports_of_expression(&syn::parse_quote!(unknown)),
            collector.current_imports()
        ));
        assert!(core::ptr::eq(
            collector.imports_of_expression(&syn::parse_quote!(1)),
            collector.current_imports()
        ));

        assert!(collector.expression_can_directly_default(&syn::parse_quote!((1, true))));
        assert!(collector.expression_can_directly_default(&syn::parse_quote!((1))));
        assert!(collector.expression_can_directly_default(&grouped(syn::parse_quote!(1))));
        for expression in [
            syn::parse_quote!(b'\0'),
            syn::parse_quote!('\0'),
            syn::parse_quote!(0.0),
            syn::parse_quote!(""),
        ] {
            assert!(collector.expression_is_known_default(&expression));
        }
        assert!(collector.expression_is_known_default(&grouped(syn::parse_quote!(0))));
        assert!(collector.expression_is_known_default_for_type(&syn::parse_quote!(Option::default()), &syn::parse_quote!(Option<u8>)));
        assert!(collector.expression_is_known_default_for_type(&syn::parse_quote!(String::default()), &syn::parse_quote!(String)));
        assert!(collector.type_of_place(&syn::parse_quote!((value))).is_some());
        assert!(collector.type_of_place(&grouped(syn::parse_quote!(value))).is_some());
        assert!(collector.type_of_expression(&grouped(syn::parse_quote!(value as usize))).is_some());
        assert!(collector.is_known_unsigned(&grouped(syn::parse_quote!(value))));
        assert!(collector.is_known_unsigned(&syn::parse_quote!(value as usize)));

        let shadowed_file = SourceFile::parse("mutation.rs", "struct Option; struct String;".to_owned()).expect("fixture parses");
        let shadowed_defaults = Defaults::of(&shadowed_file.ast);
        let shadowed = Collector::new(&shadowed_file, &selection, selection.errors(), &cfg, &shadowed_defaults);
        assert!(!shadowed.expression_is_known_default_for_type(&syn::parse_quote!(Option::default()), &syn::parse_quote!(Option<u8>)));
        assert!(!shadowed.expression_is_known_default_for_type(&syn::parse_quote!(String::default()), &syn::parse_quote!(String)));
    }

    #[test]
    fn grouped_result_payloads_preserve_default_evidence() {
        let abstracts = Vec::new();
        let defaulted = Vec::new();
        let imports = HashMap::default();
        let defaults = Defaults::default();
        let aliases = HashMap::default();
        let associated = HashMap::default();
        let types = Types {
            abstracts: &abstracts,
            defaulted: &defaulted,
            imports: &imports,
            defaults: &defaults,
            aliases: Some(&aliases),
            self_type: None,
            self_associated: Some(&associated),
        };

        let mut admissible = Vec::new();
        admissible_default_spans(
            &CfgSet::unconditional(),
            &grouped(syn::parse_quote!(None)),
            &syn::parse_quote!(Option<usize>),
            &types,
            &mut admissible,
        );
        assert_eq!(admissible.len(), 1);

        let mut parameters = HashMap::default();
        let _previous = parameters.insert("value".to_owned(), syn::parse_quote!(&'static str));
        let mut reusable = Vec::new();
        reusable_payload_spans(
            &CfgSet::unconditional(),
            &grouped(syn::parse_quote!(None)),
            &syn::parse_quote!(Option<&'static str>),
            &types,
            &parameters,
            &mut reusable,
        );
        assert_eq!(reusable.len(), 1);
    }

    #[test]
    fn regex_mutations_ignore_escapes_and_unnegate_character_classes() {
        let found = regex_mutations(r"\+\w[^a]");

        assert_eq!(found, vec![("regex.negate_character_class", String::from(r"\+\w[a]"))]);
    }

    #[test]
    fn unsupported_literal_kinds_are_still_visited_without_candidates() {
        assert!(candidates(r#"fn f() { let _ = b"bytes"; }"#, "literal").is_empty());
    }
}
