# cargo-gamma-engine design

## Responsibility

The engine turns Rust source and a mutation selection into stable mutation
metadata and an instrumented source tree. It owns parsing, discovery,
source-level admission and suppression, identities, and schema rendering.

It does not invoke Cargo or rustc, copy workspaces, run tests, choose campaign
verdicts, or calculate scores. Those responsibilities belong to the
[campaign coordinator](../../cargo-gamma-lib/docs/DESIGN.md).
The crate forbids unsafe code.

The engine is published so that cargo-gamma can be installed from crates.io,
not as an independently supported Rust API. Its Rust API can change
incompatibly; persisted mutation identities have a separate, explicit scheme.

## Inputs and outputs

Discovery receives source files, their package/module context, the selected
mutators, and the active build configuration. Package context keeps evidence
from unrelated packages separate and allows source-visible modules and
re-exports to be resolved together. Supplied dependency provenance can support
specific external API contracts; a familiar crate name alone cannot.

The output describes each admitted replacement: its original source region,
replacement, mutator, containing item, stable identity, confidence, and any
schema shape needed to preserve Rust semantics. Source spans identify the
logical edit even when rendering must guard a larger region.

Rendering receives the selected mutations with campaign-assigned ordinals.
It returns instrumented text and guard locations that the coordinator can use
to relate compiler diagnostics to replacements.

Campaign rendering also groups mutations by their enclosing runtime function.
Each supported function with live mutations receives an entry marker before
its mutation guards. Its smallest live ordinal identifies the group within
that compiled schema. Nested functions have separate groups. Constant functions
and declarations with unknown transforming attributes receive no coverage group.
The coordinator retains the exact rendered membership rather than inferring
function absence from an unvisited expression.

Each instrumentation prepares one syntax index borrowing the original source.
Recursive rendering uses its source extents, grouping facts, and return scopes
without reparsing each nested original mutation site. Replacement return-token
offsets are computed only after the replacement qualifies for an owned or
inherited return context, and rendering borrows those offsets without copying.

Rendering replaces `inline(always)` with `inline(never)` on functions or
closures that contain selected guards. This includes hints inside `cfg_attr`.
Forced inlining copies expanded bodies into callers and can exhaust compiler
memory. Unselected functions, macro tokens, and string literals retain their
original text.

For a fixed source, configuration, and selection, discovery and rendering are
deterministic. A change to the build configuration can legitimately change the
population even when the file bytes are unchanged.

## Discovery pipeline

1. Parse the source with bounded syntax-shape checks.
2. Audit stated-value attributes and index active declarations, imports,
   signatures, aliases, and binding evidence.
3. Visit eligible runtime code and propose selected replacements.
4. Apply source-level suppressions and the admission rules below, preserving
   identity positions when a semantic rule withholds a candidate.
5. Emit mutation metadata for the coordinator to select and compile.

Ordinary discovery deduplicates identical edits across mutators.
For persisted hints, `collect_identities` keeps each mutator's identity for the same edit.
It still deduplicates identical edits within each mutator and emits only candidates that the supplied selection permits.
Callers need separate scans to collect stated values and the fallback replacements they suppress.
This mode does not change campaign scoring.

Discovery excludes code disabled by the supplied configuration and test-only
code. Runtime guards are not inserted into const contexts or patterns.
Evaluated match guards remain ordinary mutation sites.
The configuration module exposes a hidden expression-attribute accessor shared
with the coordinator, so both phases apply gates to the same expression shapes.
This includes gates on raw-address expressions.

Parsing removes a leading UTF-8 byte-order mark and retains it separately.
A script's shebang stays in the source text; an equal-byte-length whitespace
mask hides it from the parser so every span still indexes the original text
and instrumentation preserves the interpreter line. The nesting guard counts
expression-operand keywords as well as symbolic prefix operators. An optional
`break` label belongs to its prefix and preserves the accumulated path cost.
Calls and indexes spend an expression link. Their argument delimiters contribute
to depth only while open. Completed arguments retain their expression cost, but
closed argument delimiters do not accumulate along a receiver chain.
Grouped expressions retain their full delimiter cost.
The standalone nesting precheck removes the BOM before shebang masking, just
like parsing. Comment discovery recognizes raw C strings as single literals,
including embedded quotes, so their contents cannot hide following source
directives or create spurious directives.

Source extents follow syntax boundary tokens instead of quoting the expression
subtrees used by the main collector and resource-proof containment checks.
Declaration builders reuse their root import/default paths and nominal identities;
inline modules are indexed through borrowed item iterators. Per-file declaration
outcomes remain available after package merging, keyed by source-content digest
and configuration rather than physical path. Collection shares a matching outcome;
different source or configuration builds fresh evidence. Keys come from original
source spans, not re-serialized syntax, and retain no AST or source-text copy.

Syntax checks record attribute ranges, uses of temporary values, and possible
`format!` macro shadowing even in configuration-disabled code or regions that
lexical analysis skips. Those observations supply no lexical facts and do not
make excluded code eligible for mutation. Finalized evidence contains only
consumer-facing maps and flags, separate from the traversal accumulator.
The syntax checks and flow-sensitive
lexical analysis share a traversal; skipped subtrees receive only the syntax
checks. Immutable configuration sets share their owned tables across
clones; builder updates detach only the changed table.

Non-configuration attributes, including documentation attributes, pass the
configuration gates without cloning metadata or allocating an effective-attribute
list. Expanded `cfg_attr` metadata is owned; unchanged metadata is borrowed.

Configuration gating applies to declarations, fields, parameters, statements,
expressions, and match arms. Return-tail and expected-type analysis use the
last active statement, not simply the last written statement. A disabled
declaration cannot hide an active tail or shift a call's parameter types.
An active item or semicolon still prevents an earlier expression from being
treated as the block's value.

A stated-value attribute that discovery cannot consume is an error rather
than a silently ineffective hint. The error retains its typed cause until
diagnostic rendering. The standalone stated-value audit has no selected build
configuration and deliberately examines the whole file.

Mutator names, presets, and individual replacement rules are documented in the
[mutator reference](../../cargo-gamma/docs/MUTATORS.md). Suppression attributes
are described by [cargo-gamma-attrs](../../cargo-gamma-attrs/docs/DESIGN.md).

## Evidence and uncertainty

The engine uses source analysis, not a second Rust type checker. Its evidence
must preserve the distinction between a known fact, a known incompatibility,
and an unresolved question.

| Confidence | Meaning |
|---|---|
| `Proven` | Positive source-visible evidence supports the replacement. |
| `Optimistic` | Compilation depends on a semantic fact discovery cannot establish. |
| `Explicit` | The replacement value was supplied by the user. |

Fallback-method rewrites are `Proven` only with evidence for the corresponding
standard `Option` or `Result` receiver API. A same-named custom inherent method
remains an optimistic candidate rather than borrowing that standard contract.

Confidence is diagnostic evidence, not a blanket admission filter, and does
not participate in identity. The default selection withholds only designated
noisy optimistic site classes. A non-default selector containing the relevant
mutator admits those sites without changing their identities. Mandatory
construction, safety, and no-op rules still apply under explicit selection,
including `all`.

### Names retain their declaration context

Type and value evidence belongs to lexical declarations, not identifier
spellings. Imports, aliases, generic parameters, local shadows, and the type
and value namespaces affect resolution. A use of a local initializer sees
the preceding binding, not the binding being declared.

Indexed signatures, fields, constants, and statics retain their declaration
environment. Method results use the declaring receiver's `Self`; a callee's
generic parameter does not inherit a same-named caller parameter's bounds.
Alias arguments resolve in the caller's context before substitution into the
alias's declaration context. Cycles, ambiguous imports, incomplete module
graphs, and exhausted expansion budgets produce unknown evidence.

Standard-library recognition requires genuine external provenance. A local
lookalike or a foreign crate renamed to `std`, `core`, or another recognized
crate cannot establish that crate's contracts. Absolute paths bypass local
module shadows but still require valid crate-root provenance. Conversely,
later caller-local shadows cannot reinterpret an already resolved declaration
type. Source-crate aliases remain source-local rather than becoming external
library identities.

These rules apply recursively to composite types, operator operands and
outputs, method receivers, and inferred payloads. Complete resolved types can
establish equality or incompatibility; matching unresolved names cannot.

### Positive and negative evidence have different obligations

Inventing a value requires the relevant construction evidence. In particular,
synthesized whole-function results must justify every required default,
payload, collection element, and custom hasher. A defaultable payload does not
give its outer container a blanket `Default` implementation. A valid empty
collection does not require its element type to be defaultable.

An omission based on the absence of an API or trait needs a sufficiently
complete source inventory. Conditional declarations, transforming attributes,
unknown macros, external extension traits, and ambiguous resolution can defeat
that proof. Ordinary unresolved rewrites remain candidates for compilation;
uncertainty is not evidence that a custom operation is unsupported.

Reference construction is restricted to supported, source-independent values.
The engine does not invent arbitrary borrowed results by leaking allocations.
Reusing an input as an output additionally requires compatible type, binding,
ownership, and lifetime evidence.

## Admission policy

Discovery removes a candidate only under a defined rule. Three important
classes must remain distinct:

| Class | Reason for omission |
|---|---|
| Known compile hazard | The proposed replacement violates an established local type or control-flow requirement. |
| Proven no-op | The replacement has the same recognized behavior as the original. |
| Proven resource hazard | The replacement introduces a supported non-progressing or unbounded-growth loop. |

Omitted candidates are not tested mutants, compiler failures, survivors, or
score contributions. Resource exclusions are not equivalence claims.

### Compile hazards

Local control-flow and ownership evidence protects required initialization,
diverging `let ... else` branches, value-producing loops, and nonunit or
never-returning tails. It does not justify deleting ordinary calls or assuming
unknown calls return normally.

Operator and method rules use resolved receiver, operand, and output evidence.
Known standard APIs can rule out incompatible alternatives without imposing
those contracts on custom overloads or similarly named methods. Return-value
construction preserves the declared container and iterator shape rather than
defaulting an unrelated outer type.

Bound source identities share an inherent-method inventory across module files.
A missing replacement is rejected only when the receiver resolves to a local
declaration and the source graph, expansions, and method-import environment are
closed. Derived traits, trait implementations, block-local implementations, unresolved owners,
and missing modules keep absence unknown; unrelated same-named types do not
supply the receiver's methods.
Test-only declarations remain possible method providers when the build can
compile them. Exclusion from the mutation population does not prove that their
methods are absent. A file-local fallback withholds absence when it skips such
declarations.
Transforming attributes on any active impl member, including constants, types,
and macro invocations, keep method absence unknown. This applies to both the
bound source inventory and the file-local fallback. Inert attributes and
configuration-disabled providers do not introduce methods.

Enum constructor inference preserves the declaring enum for unit, tuple, and
record variants, so default replacements can use that enum's existing trait
evidence. Borrowing a boolean is not a boolean-value negation site. Primitive
references without `Default` and completely unbounded generic bindings cannot
supply standard default replacements. Unknown trait bounds remain unknown,
and custom bindings of `Default` are not treated as the standard trait.
Arithmetic shifts obey known operator evidence even when a numeric method name
suggests otherwise; a range's unconstrained endpoint type does not imply that
adding or subtracting an integer is supported.

A replacement that is viable by itself may require a larger schema guard to
preserve moves or restoration. Guard incompatibility is not proof that the
individual mutation is invalid.

### No-ops

The engine omits recognized token-identical and semantic identities, not every
expression that appears mathematically equivalent. Effectful operands,
overloaded operations, allocation state, and unknown implementations can make
a seemingly redundant change observable.

Identity checks therefore require the same namespace and type evidence as
construction. Replacing a unit-valued call's result does not justify deleting
the call's side effects. An empty collection does not prove equal capacity or
hasher state. Explicit selection does not restore a proven no-op.

Try-to-panic mutations are also omitted when positive type evidence proves
that the operation cannot fail. The current rules cover integer conversions
whose source range fits the destination, constant in-bounds array access,
and first or last access on a nonempty array. Pointer-sized integers require
a known target pointer width, not the host width.
Method-based proofs also require a closed inventory of method names.
Skipped test-only traits and implementations, including block-local declarations,
keep these mutations when they leave possible method providers unresolved.

A directly preceding bounds guard can also prove success. The guard must
return on an invalid index or an unsigned value above the conversion limit.
The return must be active in every represented compilation context; inactive
or uncertain conditional attributes cannot establish an exit.
The next statement must apply `?` directly to the checked operation.
Only unchanged local values and recognized standard length calls supply
these facts. Intervening statements, deferred execution, custom methods,
unknown imports, transforming attributes, and uncertain types retain mutants.
String byte bounds do not prove valid UTF-8 boundaries.

Integer conversion proofs require an explicit, resolved standard `TryFrom`
import. A familiar method name or an assumed prelude edition is not evidence.
These rules retain the original operation and its effects. Omitted candidates
still reserve their identity occurrence, so later sites keep stable identities.

Unit-result identity checks use the runtime helper's standard `Default`
implementation, not the caller's binding of `Default`. A uniquely known local
unit-returning function takes precedence over wildcard imports in its own or
outer scopes. Inner wildcard imports can shadow it and prevent proof; bindings,
explicit imports, transforming attributes, and unresolved expansion still
prevent that proof. Call deletion remains a separate, eligible mutation because
it can remove side effects.

The `skip` attribute from a Cargo-resolved official-registry dependency on
`mutants` 0.0.4 is non-transforming. Recognition requires a source-bound dependency
edge and an unshadowed, qualified attribute path; unknown packages, versions,
replacement sources, imports, and other attributes retain the barrier.

A directly discarded call result also has no result-default mutant when a
unique, synchronous local signature proves a standard boolean or numeric value.
The recognizer accepts a semicolon-terminated call, including parentheses, but
does not infer unused values from bindings or broader control flow. Generic
signatures, custom types, observable defaults or drops, and unresolved calls
remain eligible. Only the discarded call is omitted: nested argument mutations
and call-deletion mutations remain separate questions.

A preceding local `macro_rules!` definition can preserve name-resolution
evidence when every arm expands to one `if` or block expression.
The bounded recognizer accepts only empty matchers or one `expr` capture and
never executes the macro. Unknown arms, repetitions, conditional definitions,
attributes, and expansions that can introduce surrounding declarations retain
the conservative barrier. This permits default-value identities after scoped
early-return helpers without assuming that arbitrary macros are harmless.
Skipped definitions invalidate earlier evidence only when at least one represented
compilation context does not prove them absent. Each context evaluates the complete
attribute list before the answers are combined.

### Resource hazards

Resource analysis compares a proposed loop with the original. It can certify
non-progress or retained growth only within its supported, bounded model:
typed scalar state, supported collection/iterator operations, closed helper
effects, and specific repeated-state or cache-hit patterns.

The proof respects lexical bindings, field provenance, evaluation effects,
match guards, escape paths, and Rust's typed arithmetic. Overflow, wrapping,
and finite scalar domains are not treated as unbounded mathematical integers.
An open-ended range alone does not prove infinite distinct insertions.

Unknown calls, callbacks, aliases, drops, macros, custom operations, changing
state, and possible exits retain the candidate. Exhausting a source-size,
traversal, interpretation, or provenance allowance is also unknown, never a
proof. A problematic original loop cannot justify removing an unrelated edit.
Certificates are derived from source and validated dependency identities,
not application function names or historical campaign outcomes.

The view evaluator rejects unsupported method names before evaluating receivers.
Chained wrapping arithmetic uses only the scalar evaluator and does not repeat receiver evaluation against the ordinary 256-step allowance.

Byte-cursor proofs accept immutable byte slices from genuine strings, byte
indexing, and closed optional-byte predicates. Byte-view provenance records the
receiver type at the view's declaration. Later receiver shadows cannot reinterpret
that type, and rebinding the view discards its earlier evidence.
Shrinking-string proofs accept
nonempty literal searches and immutable slices, including appends to positively
resolved owned string fields. Indexed character proofs recognize genuine
`Peekable<CharIndices>`, including supported aliases and mutable references.
Repeated peeks bind only supported standard `Some` patterns. Unknown predicates,
pattern shadows, extension traits, and changing search or iterator state retain
mutations. The loop condition itself must remain unchanged.

Small resolved scalar helpers can supply a concrete result or a single update
through `&mut usize`. The interpreter accepts bounded scalar arithmetic without
assuming the host's pointer width; unknown arithmetic and effects remain unknown.
Primitive-looking numeric names must be unshadowed in the helper's declaration
module, independently of the caller's scope. Aliases or imports that obscure
those bindings, including a custom `Default`, withhold the helper proof.
Modeled method calls also require closed method resolution in that module.
Conflicting trait methods and unknown extension imports retain the mutation.
Deleting a progress update or replacing its step with zero can therefore be
omitted without removing the existing `+2` and subtraction alternatives. Resource
evidence also accepts verified non-transforming `mutants` 0.0.4 skip attributes;
the spelling alone is insufficient.

Edits inside helpers require stronger caller evidence. This bounded proof applies
only to private helpers in a complete, single-source crate, with every use inside
a certified loop body. Calls in that loop's condition retain the mutation because
the helper can change whether the loop starts.
A finite caller, function-value escape, import, macro, derive, public
helper, incomplete source graph, or exhausted caller inventory retains the edit.
If the loop's helper inventory contains matching definitions under different
callee spellings, the proof retains the edit. Changing only one spelling does
not model an edit to the shared helper. Matching syntax also does not establish
that different spellings name the same declaration.
Multi-source helper-body analysis remains unsupported. Reserved mutation identity
occurrences are assigned before this final filter.

The shared resource namespace inventory accepts up to 64 MiB of source extents.
This is a source-evidence allowance, not a memory ceiling. Per-loop, helper,
declaration-count, and traversal limits remain independent. Exhaustion discards
the affected evidence and retains mutations.

## Stable identities

The current identity scheme is 8. Identities are content-derived from the
source path, containing item, mutator, normalized site, occurrence, and
replacement alternative. They are not line numbers or runtime guard ordinals.
Unrelated source edits should not transfer one mutant's history to another.

Site normalization collapses whitespace runs and removes comments while
preserving whether a separator exists, literal contents, and punctuation.
Adding inter-token whitespace or a trailing comma can therefore change an ID;
arbitrary `cargo fmt` changes are not identity-preserving.

Replacement content is included where alternative ordering alone is
insufficient, including stated values and composed synthesized results.
Stated expressions are token-normalized: changing the expression changes its
identity, while whitespace and comments do not.

Semantic admission reserves occurrences before withholding sites where a
later identical site could otherwise inherit their identities. Improving
inference must not move an ID-based suppression or cached verdict onto a
different mutation. Token-identical replacements remain rejected before
occurrence allocation.

The coordinator must still bind historical outcomes to the relevant source
and compilation context. A stable identity alone is not evidence that an old
verdict is reusable.

## Schema semantics

Each selected mutation is guarded by a campaign ordinal, for example:

```rust,ignore
if ::gamma_rt::a(7u32) { (left) <= (right) } else { left < right }
```

Only one mutant is active in a test process. Nested guards appear in the
original branch; the replacement branch contains uninstrumented source with
only that mutation applied. This avoids recursively duplicating every nested
alternative and prevents activating multiple logical edits together.

With no guard active, the schema must retain the original behavior. Rendering
therefore preserves evaluation order, single evaluation, short-circuiting,
temporary lifetimes, drop order, binding scope, and configuration attributes.
It does not eagerly bind operands merely to share text between guard arms.

When a branch-local temporary would escape, the guard lifts to its consuming
expression. Ownership/restoration conflicts can require a containing loop or
block. Assignment destinations must remain valid places and evaluate their
right-hand side once. Attributes stay outside generated operators, and
block-shaped expressions retain the statement/tail grammar of their context.
Expression guards inside returned immutable aggregate borrows lift outside
the borrow, including named struct fields and enum constructor arguments.
Each branch keeps an unguarded aggregate so Rust can promote it to constant
storage. Shared local macros hold the aggregate source once. Each mutation
supplies a small selector for its changed expression. This avoids copying the
full aggregate into every retained replacement and emitted branch.
Tail casts retain their original meaning. Collision avoidance preserves the
source-sharing savings. Rendering details belong in the
[implementation guide](IMPLEMENTATION.md#schema-positions-and-text-encoding).
Rust still expands separate aggregate values for the alternatives. This
sharing does not bound compiler memory or constant storage.
Source mutation identities remain unchanged. Local borrows retain
their original guard placement and temporary lifetime extension. Closures,
macros, and other unsupported aggregate syntax are not duplicated on a guess.

Different iterator implementations can be joined through the runtime's
`Either` adapter, including supported iterator payloads inside containers.
Unsupported opaque return contracts are not made valid by arbitrary wrapping.

Guard positions distinguish a replacement region from the whole guarded
site. A diagnostic inside a replacement can identify that alternative;
an inference consequence elsewhere does not by itself establish blame.
Compilation and isolation policy belong to the coordinator.

## Compiler boundary and verification

rustc is the final authority on whether the complete schema compiles under the
selected Cargo configuration. Discovery does not launch separate compiler
witnesses for unresolved semantic questions. An optimistic candidate may be
valid and detect a test gap; discarding all uncertainty would lose that value.

The central verification obligations are deterministic identities,
configuration-correct discovery, evidence that survives namespace changes,
and schema behavior with guards inactive and active. Checked-in immutable
fixtures keep source-inspection tests independent of instrumentation applied
to the implementation itself.

Traversal structure, concrete analysis allowances, text encoding, and test
mechanics are recorded in the [implementation guide](IMPLEMENTATION.md).

### Analysis-cost benchmarks

Run `cargo bench --locked -p cargo-gamma-engine --bench analysis` to measure
`collect`, `collect_identities`, and `instrument_with_guards` separately.
Divan reports the median, range, and allocations per operation.
Parsing and candidate preparation stay outside the guard rendering timer.
The mixed case adds stated values, test gates, and `Result` functions to
128 modules and enables all mutators.

Each cell gives the median in milliseconds and the allocation count.
The [Gamma benchmark procedure](../../cargo-gamma-lib/docs/DESIGN.md#local-performance-baselines)
specifies the profile and how to compare revisions.

| Modules | Candidates | Identities | Guards |
| --- | ---: | ---: | ---: |
| 32 | 27.41 / 159305 | 55.09 / 159305 | 10.78 / 34650 |
| 128 | 105.5 / 636487 | 151.9 / 636487 | 42.70 / 138461 |
| 512 | 462.3 / 2545029 | 599.3 / 2545029 | 148.7 / 553688 |
| Mixed | 278.8 / 1246859 | 327.6 / 1246859 | 86.16 / 185190 |

On the fixed selection, a fourfold increase in module count costs about
four times as many allocations in all three operations.
The mixed case uses a different selection, so it is not a fourth scaling point.
