# Mutators

## Contents

* [The catalog](#the-catalog)
* [Choosing what to run](#choosing-what-to-run)
* [The families at a glance](#the-families-at-a-glance)
* [The families in detail](#the-families-in-detail)
  * [`fn_value`](#fn_value)
  * [`relational`](#relational)
  * [`arith`](#arith)
  * [`bitwise`](#bitwise)
  * [`shift`](#shift)
  * [`assign`](#assign)
  * [`assign_value`](#assign_value)
  * [`logical`](#logical)
  * [`cond`](#cond)
  * [`match_guard`](#match_guard)
  * [`match_arm`](#match_arm)
  * [`loop`](#loop)
  * [`range`](#range)
  * [`literal`](#literal)
  * [`expr`](#expr)
  * [`unary`](#unary)
  * [`stmt`](#stmt)
  * [`struct_field`](#struct_field)
  * [`option`](#option)
  * [`result`](#result)
  * [`control_flow`](#control_flow)
  * [`ordering`](#ordering)
  * [`iter`](#iter)
  * [`string`](#string)
  * [`collection`](#collection)
* [Every mutator](#every-mutator)
* [What the catalog deliberately omits](#what-the-catalog-deliberately-omits)
  * [How return values are synthesized](#how-return-values-are-synthesized)
  * [Stating the value yourself](#stating-the-value-yourself)
  * [Mutants that are never offered](#mutants-that-are-never-offered)
  * [Mutants that cannot compile](#mutants-that-cannot-compile)
* [Mutator presets](#mutator-presets)
  * [Which one to reach for](#which-one-to-reach-for)

This reference describes available mutations and how to choose them.
A mutator is one source transformation.
Its stable name has the form `family.transform`.
A family groups mutators with the same first name component.
A mutator preset is a named set selected with `@`.

The tool uses these terms in `--mutators`, suppression directives, reports, and
`explain`.
Mutation-testing literature also calls a mutator a mutation operator.
Here, operator means a Rust operator such as `+` or `<`.
See [`CMDLINE.md`](CMDLINE.md) for flags and [CONFIG.md](CONFIG.md) for the `mutators`
configuration key.

## The catalog

Each mutator's stable name is used throughout the tool.
`--mutators` selects it, suppression directives name it, and `explain` accepts it.
Reports print it in brackets after each mutant.
It also identifies the SARIF rule.
Names do not depend on catalog position or numbering.

[Mutator presets](#mutator-presets) group these into named sets, and [suppressing mutations](../README.md#suppressing-mutations)
covers how to turn one off for a particular site.

## Choosing what to run

The default preset contains the main catalog.
The opt-in `@pedantic` preset contains valid mutations with evidence of low yield.
Ordinary runs do not execute those mutations unless selected.

Ordinary runs also skip a few forms that frequently fail to compile when the source does not reveal
enough type information:

* `literal.int_decrement` does not change a `0` without a suffix to `-1` unless the surrounding source
  shows that the value is signed. It still applies in signed contexts and stays out of unsigned
  contexts. The separate `literal.int_increment` mutation still changes `0` to `1`.
* `expr.increment` and `expr.decrement` do not change an expression solely because it appears in a
  use that can accept several different kinds of value. Function items and numeric wrappers that
  do not support arithmetic with `1` are treated the same way.
* `iter.remove_filter` applies by default only when the source identifies the receiver as an
  iterator. A same-named method on an unresolved type is not assumed to be `Iterator::filter`.

A non-default selector that includes one of these mutators also includes its
skipped forms.
The selector can be its name, family, another preset, or `all`.
Focused investigations can trade more compilation failures for a wider candidate
set without changing ordinary campaigns.

A selector is a mutator name, a family prefix, a [preset](#mutator-presets), or an academic alias. `!`
removes from the set, and selectors apply left to right:

```bash
cargo gamma run --mutators relational              # one family
cargo gamma run --mutators relational.lt_to_le     # one mutator
cargo gamma run --mutators @arithmetic,!bitwise    # a preset, less one family
cargo gamma run --mutators all,!stmt               # everything except one family
cargo gamma run --mutators ROR                     # by academic alias
```

A selector that matches nothing is an error.
Gamma does not silently ignore a misspelled selector.

To see the catalog as your current selection resolves it, with a `*` against each enabled mutator:

```bash
cargo gamma list mutators
cargo gamma explain relational.lt_to_le   # what one does, and how to switch it off
```

## The families at a glance



<!-- begin generated: families -->

| Family | Mutators | What it asks |
| --- | ---: | --- |
| [`fn_value`](#fn_value) | 26 | Does anything check what this function returns? |
| [`relational`](#relational) | 10 | Is this comparison's boundary the right one? |
| [`arith`](#arith) | 11 | Does this calculation's operator matter? |
| [`bitwise`](#bitwise) | 4 | Is this mask or flag combination correct? |
| [`shift`](#shift) | 2 | Is this shift's direction load-bearing? |
| [`assign`](#assign) | 11 | Does this compound assignment's operator matter? |
| [`logical`](#logical) | 6 | Is this `&&` really an `&&`? |
| [`bool_expr`](#bool_expr) | 1 | Does anything observe whether this boolean value is true or false? |
| [`cond`](#cond) | 3 | Does anything depend on this branch being taken? |
| [`match_guard`](#match_guard) | 3 | Does anything depend on this guard being right? |
| [`match_arm`](#match_arm) | 1 | Does anything depend on what this pattern matches? |
| [`struct_field`](#struct_field) | 1 | Does this field's value matter, or is the default good enough? |
| [`range`](#range) | 2 | Is this bound inclusive on purpose? |
| [`loop`](#loop) | 5 | Does this `break` or `continue` carry the loop's meaning? |
| [`return_value`](#return_value) | 1 | Does this early return carry the value its caller needs? |
| [`unary`](#unary) | 2 | Does this negation or complement matter? |
| [`literal`](#literal) | 14 | Does this constant's exact value matter? |
| [`stmt`](#stmt) | 2 | Does this statement's side effect matter? |
| [`expr`](#expr) | 2 | Would an off-by-one here be caught? |
| [`option`](#option) | 4 | Is the present case distinguished from the absent one? |
| [`result`](#result) | 4 | Is success distinguished from failure? |
| [`control_flow`](#control_flow) | 4 | Is early termination distinguished from continuing? |
| [`ordering`](#ordering) | 12 | Does comparison distinguish less, equal, and greater? |
| [`try`](#try) | 1 | Does anything distinguish propagation with `?` from a panic? |
| [`fallback`](#fallback) | 4 | Does the absent or error path produce the right fallback value? |
| [`iter`](#iter) | 12 | Does anything observe that this was ordered, deduplicated, or taken from one end? |
| [`string`](#string) | 6 | Does the prefix, the case, or the trimmed end actually matter? |
| [`collection`](#collection) | 3 | Does every element of this literal earn its place? |
| [`assign_value`](#assign_value) | 1 | Is the value assigned here ever read in a way that would notice? |
| [`call`](#call) | 1 | Does this call's execution matter? |
| [`call_result`](#call_result) | 1 | Does this call's result matter independently of its side effects? |
| [`parameter`](#parameter) | 1 | Does this function parameter contribute to behavior? |
| [`regex`](#regex) | 6 | Does this pattern's matching semantics matter? |
| **Total** | **167** | |

<!-- end generated -->



## The families in detail

Each family describes its targets, possible test gaps, and example transformations.
The examples use real catalog names that `explain` accepts.
Inspect survivors before concluding that tests are missing.
Equivalent mutants can survive without exposing a test gap.

### `fn_value`

This family replaces an entire function body with a fixed value of the same type.
It covers unit, booleans, small numbers, strings, defaults, tuples, iterators,
collections, and attribute-specified values.
It also covers `Option`, `Result`, `ControlFlow`, and comparison `Ordering` variants.
A survivor means that the selected tests accept this fixed replacement.
Tests can still inspect the return value without distinguishing this particular
replacement.

```rust
// original
fn shipping_zone(order: &Order) -> Zone { compute_zone(order) }

// fn_value.default
fn shipping_zone(order: &Order) -> Zone { Default::default() }

// fn_value.zero
fn item_count(order: &Order) -> u32 { 0 }

// fn_value.stated, from #[gamma::value(Zone::Domestic)] on the function
fn shipping_zone(order: &Order) -> Zone { Zone::Domestic }
```

A non-iterator `impl Trait` return gets no inferred body replacement.
Code evaluated in a `const` context also gets no mutant.
See [What the catalog deliberately omits](#what-the-catalog-deliberately-omits).
A site with no suitable inferred replacement can
[state a value explicitly](#stating-the-value-yourself).
`impl Iterator` is an exception.
The schema wraps original and replacement iterators in its shared `Either` type.

A workspace type can hide a standard collection name.
If source proves that this type implements `Default`, Gamma uses that default for
an empty replacement.
It does not assume that the custom type has the standard `new` constructor.

Gamma keeps this evidence separate per package and resolves declarations, imports, and aliases
only when their source identities are unambiguous. Qualified local paths do not borrow evidence
by their final segment, and unrelated same-named types cannot change the decision.
A resolved package Default type has local declarations that establish `Default`.
An unresolved concrete type or alias lacks that positive evidence.

### `relational`

This family changes comparisons: `<`, `<=`, `>`, `>=`, `==`, and `!=`.
A survivor can expose a missing boundary case.
Examples include off-by-one errors in loop bounds, capacity limits, and ranges.

```rust
// original
if index < limit { … }

// relational.lt_to_le
if index <= limit { … }

// relational.eq_to_ne
if remaining == 0 { … }
```

The `ROR` alias selects the whole family.
Include values on both sides of each boundary and at the boundary itself.
Values far from the boundary can miss an off-by-one replacement.

### `arith`

This family substitutes selected alternatives for `+`, `-`, `*`, `/`, and `%`.
A survivor means that the selected tests accept the changed formula.
Choose inputs that distinguish the original operator from its replacement.

```rust
// original
let total = subtotal + tax;

// arith.add_to_sub
let total = subtotal - tax;

// arith.mul_to_div
let area = width / height;
```

Some substitutions produce the same result for the tested inputs.
Inspect a survivor before concluding that the implementation is equivalent or
that the suite needs another assertion.

### `bitwise`

This family swaps `&`, `|`, and `^`.
A survivor means that the tests accept the changed flag or mask combination.
Some bit patterns give the same result under different operators.

```rust
// original
let masked = flags & READ_MASK;

// bitwise.and_to_or
let masked = flags | READ_MASK;

// bitwise.xor_to_and
let toggled = state ^ ENABLED;
```

### `shift`

This family swaps `<<` and `>>`.
A survivor means that tests accept the changed shift direction.
For example, shifting zero gives zero in either direction.

```rust
// original
let packed = high_byte << 8;

// shift.shl_to_shr
let packed = high_byte >> 8;
```

### `assign`

This family changes compound assignments to selected alternatives.
It covers `+=`, `-=`, `*=`, `/=`, `%=`, `&=`, `|=`, `^=`, `<<=`, and `>>=`.
A survivor can mean that tests do not distinguish the value after assignment.
The tested inputs can also produce the same result under both operators.

Compound-assignment candidates are checked by the compiler. Unsupported
replacements, such as `Instant *= Duration` or `String *= &str`, are withdrawn
during convergence and do not run as tests or count as survivors. Type names
and aliases alone do not prove trait support.
Filtering on those names alone risks removing valid custom operations.
Compiler checks
avoid that loss of coverage at the cost of extra build rounds.
Select specific mutators with `--mutators` to
control the candidate population.

`assign.add_to_mul` skips `+= 1`, including integer suffixes, alternate bases,
and parentheses (for example, `+= (0x1u32)`). This reduces stalled counter
mutants. `+=` to `-=` remains available. The rule also applies to custom
assignment operators and explicit selection. Variables, constants, and
expressions are not evaluated to identify a unit step.

```rust
// original
total += discount;

// assign.add_to_sub
total -= discount;

// assign.shl_to_shr
buffer <<= 1;
```

### `assign_value`

This family replaces a plain assignment's right-hand side with `Default::default()`.
The default has the assigned type.
A survivor can indicate an unobserved assignment or a value overwritten before
tests observe it.

```rust
// original
self.retry_count = attempts_so_far + 1;

// assign_value.default
self.retry_count = Default::default();
```

This tests bookkeeping fields and intermediate state where a value is assigned.
Whole-function replacement with `fn_value` tests return values instead.
It cannot directly test each intermediate assignment.

### `logical`

This family swaps `&&` and `||` in boolean expressions.
If both operands have the same truth value, the operators return the same result.
A survivor can expose missing inputs where the operands differ or missing
assertions on the result.

```rust
// original
if is_authenticated && has_permission { … }

// logical.and_to_or
if is_authenticated || has_permission { … }
```

To distinguish the boolean results, use a case where exactly one operand is true.
Make sure that the test observes the resulting behavior.
An input difference alone does not guarantee a failing assertion.

### `cond`

This family negates a branch condition or forces it to `true` or `false`.
It does not depend on the operator inside the condition.
An `always_true` or `always_false` survivor can expose an untested branch.
A `negate` survivor can expose branch results that the tests do not distinguish.

```rust
// original
if order.is_expedited() { apply_rush_fee(order) }

// cond.always_false
if false { apply_rush_fee(order) }

// cond.negate
if !order.is_expedited() { apply_rush_fee(order) }
```

### `match_guard`

This family applies the three condition mutations to a match arm's `if` guard.
It negates the guard or forces it to `true` or `false`.
A survivor can expose missing tests for guard decisions or fallback to later arms.

Expressions inside a match guard also receive their usual mutations, including
`relational` changes to comparisons. Pattern literals remain ineligible.

```rust
// original
match shipment {
    Shipment::Delayed(days) if days > 7 => escalate(),
    …
}

// match_guard.always_false
Shipment::Delayed(days) if false => escalate(),
```

Gamma does not also emit `match_arm.never_matches` for an arm with a forced-false
guard.
Both mutations ask the same question of the same code.

### `match_arm`

This family prevents one match arm from matching.
Execution falls through to a later wildcard arm.
A survivor can expose a missing input or assertion that distinguishes those arms.

```rust
// original
match status {
    Status::Pending => queue(),
    Status::Canceled => refund(),
    _ => noop(),
}

// match_arm.never_matches (on the Pending arm)
match status {
    Status::Pending if false => queue(),
    Status::Canceled => refund(),
    _ => noop(),
}
```

Only arms before an unguarded wildcard are eligible.
Without that fallback, disabling an arm can make the match non-exhaustive.
The resulting mutant cannot compile.

### `loop`

This family swaps `break` and `continue` or deletes either statement.
A survivor means that the tests accept the changed loop control.
They do not distinguish stopping, skipping an iteration, or executing further work
at that site.

```rust
// original
for item in &items {
    if item.is_invalid() { continue; }
    if item.is_terminal() { break; }
    process(item);
}

// loop.continue_to_break
if item.is_invalid() { break; }

// loop.delete_break
if item.is_terminal() { }
```

Gamma omits control-flow replacements when syntax proves that they cannot type-check.
For example, deleting a trailing `continue;` can leave an `if` arm as `()`.
If the sibling arm produces a non-unit value, the branches no longer agree.
Cases that require inferred types remain eligible for compiler withdrawal.

### `range`

This family moves a range endpoint by one.
It does not swap `..` and `..=` because those forms have different types.
The original and replacement must type-check as arms of one guarded `if`.
For integer ranges, a survivor can expose a missing endpoint assertion.

```rust
// original
for i in 0..buffer.len() { … }

// range.exclusive_to_inclusive
for i in 0..(buffer.len() + 1) { … }

// range.inclusive_to_exclusive
for i in 0..=(last_index - 1) { … }
```

For an unsigned zero endpoint, `inclusive_to_exclusive` causes underflow.
With overflow checks enabled, that panic can kill the mutant before a range
assertion runs.

Proven floating-point endpoints use `1.0`. This shifts the boundary by one floating-point
unit of value, not one representable step.
It does not emulate an inclusive/exclusive switch.
Rounding can leave a large endpoint unchanged. Infinity and not-a-number values retain ordinary
floating-point arithmetic behavior. Unresolved or overloaded endpoint types are not
assumed to be primitive floats.

### `literal`

This family replaces a literal with another value of the same kind.
It changes integers, flips booleans, and empties or replaces strings.
A survivor means that tests accept the replacement.
Assertions that only require a nonzero number or nonempty string can miss a
specific value change.

An explicitly unsigned zero is not decremented.
Evidence includes a suffix, cast, return type, enclosing binding annotation, or
known standard constructor signature.
Examples include `Duration::from_secs`, `NonZeroU32::new`, and `AtomicUsize::new`.
A call to a
locally declared function with an explicit numeric return type carries the same evidence. Unknown
API signatures retain the candidate rather than guessing that an integer-looking argument is
unsigned.

```rust
// original
const MAX_RETRIES: u32 = 3;

// literal.int_decrement
const MAX_RETRIES: u32 = 2;

// literal.bool_flip
let verbose = false;
```

### `expr`

This family adds or subtracts one from a numeric expression.
Default selection requires source evidence such as an annotation, typed initializer,
arithmetic, indexing, or comparison against an integer literal.
A survivor can expose an undetected off-by-one argument, return value, index,
or range endpoint.

```rust
// original
fn take_first(n: usize, items: &[Item]) -> &[Item] { &items[..n] }

// expr.increment
fn take_first(n: usize, items: &[Item]) -> &[Item] { &items[..(n + 1)] }
```

Under default selection, this family requires stronger evidence than `literal`.
Gamma avoids speculative replacements on non-numeric expressions.
Explicit selectors admit uncertain candidates for a wider investigation at the
cost of more compiler rejections.
When the written type is floating point, the replacement uses `1.0` rather than an integer `1`.

Arithmetic over recognized text, path, and time types does not establish support
for an integer offset.
Those types include `String`, `&str`, `OsString`, `PathBuf`, `Duration`, `Instant`,
`SystemTime`, Chrono `DateTime`, and `NaiveDateTime`.
The rule also covers their recognized qualified forms.

### `unary`

This family removes unary `-` or `!` and leaves the operand.
A survivor means that tests accept the original value without negation or inversion.
The sign or truth-value difference does not change anything the tests observe.

```rust
// original
let balance = -pending_debit;

// unary.remove_neg
let balance = pending_debit;

// unary.remove_not
if !cache.is_empty() { … }
if cache.is_empty() { … }
```

### `stmt`

This family deletes a call with a discarded result or an assignment.
Assignments can be plain or compound.
A survivor means that the tests do not detect removal of the statement's effects.

```rust
// original
logger.flush();
counter += 1;

// stmt.delete_call
counter += 1;

// stmt.delete_assign
logger.flush();
```

A call with a used return value is not a candidate here.
Removing it also removes a value needed by the containing expression.
That is a different question from deleting a statement with a discarded result.

### `struct_field`

This family omits one explicit field from a struct literal with `..base`.
The base supplies that field's value instead.
A survivor means that tests do not distinguish the explicit value from the base value.

```rust
// original
let updated = Order { status: Status::Shipped, ..existing };

// struct_field.omit
let updated = Order { ..existing };
```

The literal must contain a base expression.
Without one, field removal leaves an incomplete literal that cannot compile.

### `option`

This family changes `Some(v)` to `None` or `None` to `Some(Default::default())`.
A survivor means that the tests accept the changed presence or absence.
They do not distinguish the resulting caller behavior.

```rust
// original
fn find_user(id: UserId) -> Option<User> { users.get(&id).cloned() }

// option.some_to_none
fn find_user(id: UserId) -> Option<User> { None }
```

When an explicit expected type proves that the payload cannot implement `Default`, the
`None`-to-`Some` candidate is omitted. Inferred and otherwise ambiguous payload types remain
eligible.

### `result`

This family changes `Ok(v)` to `Err(Default::default())` and the reverse.
It tests success and failure rather than presence and absence.
A survivor means that the tests accept the changed result.
For example, callers can log or propagate an error without a test observing the
difference.

```rust
// original
fn parse_amount(s: &str) -> Result<Decimal, ParseError> { s.parse().map_err(ParseError::from) }

// result.ok_to_err
fn parse_amount(s: &str) -> Result<Decimal, ParseError> { Err(Default::default()) }
```

The same conservative check omits `Ok`-to-`Err` and `Err`-to-`Ok` candidates when an explicit
expected type proves that the synthesized payload cannot implement `Default`. Ambiguous cases
remain eligible for compiler withdrawal.

### `control_flow`

Exchanges standard `ControlFlow::Break(value)` and `ControlFlow::Continue(value)`
when source-visible type evidence supports `Default` for the destination payload.
The two payload types need not match. The implicit continuation payload in
`ControlFlow<B>` is unit, so replacing `Break(value)` with `Continue(())` remains
possible even when `B` has no default. As with Option/Result constructor mutations,
the original payload expression is not evaluated by the replacement.

The family also exchanges `is_break()` and `is_continue()` on receivers known to
be standard `ControlFlow`. Whole-function replacements use
`fn_value.break_default` and `fn_value.continue_default`.

### `ordering`

Replaces each standard comparison `Ordering` variant with either of the other
two. It also exchanges complementary zero-argument predicates:
`is_lt`/`is_ge`, `is_le`/`is_gt`, and `is_eq`/`is_ne`. Patterns are not rewritten.
Gamma recognizes imports and aliases. User-defined enums and
`std::sync::atomic::Ordering` do not qualify.

Functions returning comparison `Ordering`, including `Ord::cmp` implementations,
can receive `fn_value.less`, `fn_value.equal`, and `fn_value.greater` body
replacements. These values compose with existing nested return-value generation,
including `Option<Ordering>` for partial comparisons. Non-default `Some(...)`
body replacements retain the existing opt-in `fn_value.some` policy.

### `iter`

This family swaps `any`/`all`, `min`/`max`, `first`/`last`, and `take`/`skip`.
It also removes `rev`, `filter`, `sort`, or `dedup`.
A survivor means that the tests accept the changed selection or ordering.
For example, `min` and `max` return the same element for a one-element collection.

```rust
// original
let cheapest = prices.iter().min();

// iter.min_to_max
let cheapest = prices.iter().max();

// iter.remove_sort
let ordered = { names.sort(); names };
```

The family targets a selected set of standard-library method names.
A user-defined method with the same name does not necessarily have the same behavior.
For different concrete adapter types, `gamma_rt::Either` gives both branches one
iterator type.
The adapter applies only to iterator-shaped receivers.
`Option::filter` remains excluded.

### `string`

This family swaps paired `str`/`String` methods.
The pairs are `starts_with`/`ends_with`, `to_lowercase`/`to_uppercase`, and
`trim_start`/`trim_end`.
A survivor means that tests accept the changed end or letter case.

```rust
// original
if path.ends_with(".rs") { … }

// string.ends_with_to_starts_with
if path.starts_with(".rs") { … }

// string.trim_start_to_trim_end
let cleaned = raw.trim_end();
```

Gamma does not mutate failure-message text in `expect`, `panic!`, or `assert!`.
These messages appear after the program fails.
Changing them tests exact wording rather than the behavior that caused the failure.

### `collection`

This family removes one element and its separating comma from `vec![…]`.
The remaining list still parses.
A survivor means that tests accept the collection without that element.

```rust
// original
let allowed = vec!["GET", "POST", "DELETE"];

// collection.omit_element (removing "POST")
let allowed = vec!["GET", "DELETE"];
```

This mutation applies to `vec!`, not fixed-size arrays.
An array's length forms part of its type.
Removing an element from `[T; N]` changes `N`, not just the value.

## Every mutator

The `Alias` column gives an academic name where available.
You can use that alias to select the mutator.
The `Default` column states whether the mutator runs without `--mutators`.

<!-- begin generated: mutators -->

#### `fn_value`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `fn_value.default` | replace the function body with a default value | `RV` | yes |
| `fn_value.stated` | replace the body with the value the site states in #[gamma::value(...)] | `RV` | yes |
| `fn_value.unit` | replace the body of a unit function with () |  | yes |
| `fn_value.bool_true` | replace the body with true |  | yes |
| `fn_value.bool_false` | replace the body with false |  | yes |
| `fn_value.zero` | replace the body with 0 |  | yes |
| `fn_value.one` | replace the body with 1 |  | yes |
| `fn_value.minus_one` | replace the body with -1 |  | yes |
| `fn_value.empty_string` | replace the body with an empty string |  | yes |
| `fn_value.xyzzy_string` | replace the body with a non-empty string |  | yes |
| `fn_value.none` | replace the body with None |  | yes |
| `fn_value.some_default` | replace the body with Some(Default::default()) |  | yes |
| `fn_value.ok_default` | replace the body with Ok(Default::default()) |  | yes |
| `fn_value.err_default` | replace the body with Err(Default::default()) |  | yes |
| `fn_value.break_default` | replace the body with ControlFlow::Break(::core::default::Default::default()) |  | yes |
| `fn_value.continue_default` | replace the body with ControlFlow::Continue(::core::default::Default::default()) |  | yes |
| `fn_value.less` | replace the body with Ordering::Less |  | yes |
| `fn_value.equal` | replace the body with Ordering::Equal |  | yes |
| `fn_value.greater` | replace the body with Ordering::Greater |  | yes |
| `fn_value.err_with` | replace the body with Err(v) for each --error value |  | yes |
| `fn_value.two` | replace the body with 2 |  | yes |
| `fn_value.some` | replace the body with Some(value) |  | no |
| `fn_value.ok` | replace the body with Ok(value) |  | yes |
| `fn_value.empty_collection` | replace the body with an empty collection or iterator |  | yes |
| `fn_value.one_element` | replace the body with a one-element collection or iterator |  | yes |
| `fn_value.tuple` | replace the body with a tuple of replacement values |  | yes |

#### `relational`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `relational.lt_to_le` | replace < with <= | `ROR` | yes |
| `relational.lt_to_gt` | replace < with > | `ROR` | yes |
| `relational.le_to_lt` | replace <= with < | `ROR` | yes |
| `relational.le_to_ge` | replace <= with >= | `ROR` | yes |
| `relational.gt_to_ge` | replace > with >= | `ROR` | yes |
| `relational.gt_to_lt` | replace > with < | `ROR` | yes |
| `relational.ge_to_gt` | replace >= with > | `ROR` | yes |
| `relational.ge_to_le` | replace >= with <= | `ROR` | yes |
| `relational.eq_to_ne` | replace == with != | `ROR` | yes |
| `relational.ne_to_eq` | replace != with == | `ROR` | yes |

#### `arith`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `arith.add_to_sub` | replace + with - | `AOR` | yes |
| `arith.add_to_mul` | replace + with * | `AOR` | yes |
| `arith.sub_to_add` | replace - with + | `AOR` | yes |
| `arith.sub_to_div` | replace - with / | `AOR` | yes |
| `arith.mul_to_div` | replace * with / | `AOR` | yes |
| `arith.mul_to_add` | replace * with + | `AOR` | yes |
| `arith.div_to_mul` | replace / with * | `AOR` | yes |
| `arith.div_to_rem` | replace / with % | `AOR` | yes |
| `arith.rem_to_div` | replace % with / | `AOR` | yes |
| `arith.rem_to_mul` | replace % with * | `AOR` | yes |
| `arith.rem_to_add` | replace % with + | `AOR` | yes |

#### `bitwise`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `bitwise.and_to_or` | replace & with \| | `AOR` | yes |
| `bitwise.or_to_and` | replace \| with & | `AOR` | yes |
| `bitwise.xor_to_and` | replace ^ with & | `AOR` | yes |
| `bitwise.and_to_xor` | replace & with ^ | `AOR` | yes |

#### `shift`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `shift.shl_to_shr` | replace << with >> | `AOR` | yes |
| `shift.shr_to_shl` | replace >> with << | `AOR` | yes |

#### `assign`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `assign.add_to_sub` | replace += with -= | `ASR` | yes |
| `assign.add_to_mul` | replace += with *= | `ASR` | yes |
| `assign.sub_to_add` | replace -= with += | `ASR` | yes |
| `assign.mul_to_div` | replace *= with /= | `ASR` | yes |
| `assign.div_to_mul` | replace /= with *= | `ASR` | yes |
| `assign.rem_to_div` | replace %= with /= | `ASR` | yes |
| `assign.and_to_or` | replace &= with \|= | `ASR` | yes |
| `assign.or_to_and` | replace \|= with &= | `ASR` | yes |
| `assign.xor_to_and` | replace ^= with &= | `ASR` | yes |
| `assign.shl_to_shr` | replace <<= with >>= | `ASR` | yes |
| `assign.shr_to_shl` | replace >>= with <<= | `ASR` | yes |

#### `logical`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `logical.and_to_or` | replace && with \|\| | `LCR` | yes |
| `logical.or_to_and` | replace \|\| with && | `LCR` | yes |
| `logical.and_remove_left` | replace a && b with b | `LOR` | yes |
| `logical.and_remove_right` | replace a && b with a | `LOR` | yes |
| `logical.or_remove_left` | replace a \|\| b with b | `LOR` | yes |
| `logical.or_remove_right` | replace a \|\| b with a | `LOR` | yes |

#### `bool_expr`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `bool_expr.negate` | negate a boolean value outside a branch condition | `UOI` | yes |

#### `cond`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `cond.negate` | negate a branch condition | `COR` | yes |
| `cond.always_true` | force a branch condition to true | `COR` | yes |
| `cond.always_false` | force a branch condition to false | `COR` | yes |

#### `match_guard`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `match_guard.negate` | negate a match arm's guard | `COR` | yes |
| `match_guard.always_true` | force a match arm's guard to true | `COR` | yes |
| `match_guard.always_false` | force a match arm's guard to false | `COR` | yes |

#### `match_arm`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `match_arm.never_matches` | stop a match arm from matching, falling through to the wildcard | `SDL` | yes |

#### `struct_field`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `struct_field.omit` | omit a struct literal field, leaving the base expression to supply it | `SDL` | yes |

#### `range`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `range.exclusive_to_inclusive` | extend a .. range to cover its endpoint | `ROR` | yes |
| `range.inclusive_to_exclusive` | shrink a ..= range to stop short of its endpoint | `ROR` | yes |

#### `loop`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `loop.break_to_continue` | replace break with continue |  | yes |
| `loop.continue_to_break` | replace continue with break |  | yes |
| `loop.delete_break` | delete a break statement | `SDL` | yes |
| `loop.delete_continue` | delete a continue statement | `SDL` | yes |
| `loop.break_value_default` | replace a value carried by break with its default | `EVR` | yes |

#### `return_value`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `return_value.default` | replace an early return value with its default | `EVR` | yes |

#### `unary`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `unary.remove_neg` | remove a unary minus | `UOI` | yes |
| `unary.remove_not` | remove a unary not | `UOI` | yes |

#### `literal`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `literal.int_to_zero` | replace an integer literal with 0 | `CRP` | yes |
| `literal.int_to_one` | replace an integer literal with 1 | `CRP` | yes |
| `literal.int_increment` | add one to an integer literal | `CRP` | yes |
| `literal.int_decrement` | subtract one from an integer literal | `CRP` | yes |
| `literal.bool_flip` | invert a boolean literal | `CRP` | yes |
| `literal.str_to_empty` | replace a string literal with an empty string | `CRP` | yes |
| `literal.str_to_xyzzy` | replace a string literal with a different string | `CRP` | yes |
| `literal.float_to_zero` | replace a floating-point literal with zero | `CRP` | yes |
| `literal.float_to_one` | replace a floating-point literal with one | `CRP` | yes |
| `literal.float_negate` | negate a floating-point literal | `CRP` | yes |
| `literal.char_to_nul` | replace a character literal with NUL | `CRP` | yes |
| `literal.char_to_distinct` | replace a character literal with a distinct character | `CRP` | yes |
| `literal.byte_to_nul` | replace a byte literal with NUL | `CRP` | yes |
| `literal.byte_to_distinct` | replace a byte literal with a distinct byte | `CRP` | yes |

#### `stmt`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `stmt.delete_call` | delete a statement whose value is discarded | `SDL` | yes |
| `stmt.delete_assign` | delete an assignment statement, plain or compound | `SDL` | yes |

#### `expr`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `expr.increment` | add one to a numeric expression in a boundary-sensitive position | `EVR` | yes |
| `expr.decrement` | subtract one from a numeric expression in a boundary-sensitive position | `EVR` | yes |

#### `option`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `option.some_to_none` | replace Some(value) with None | `EVR` | yes |
| `option.none_to_some` | replace None with Some(Default::default()) | `EVR` | yes |
| `option.is_some_to_is_none` | replace is_some with is_none | `EVR` | yes |
| `option.is_none_to_is_some` | replace is_none with is_some | `EVR` | yes |

#### `result`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `result.ok_to_err` | replace Ok(value) with Err(Default::default()) | `EVR` | yes |
| `result.err_to_ok` | replace Err(value) with Ok(Default::default()) | `EVR` | yes |
| `result.is_ok_to_is_err` | replace is_ok with is_err | `EVR` | yes |
| `result.is_err_to_is_ok` | replace is_err with is_ok | `EVR` | yes |

#### `control_flow`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `control_flow.break_to_continue` | replace Break(value) with Continue(Default::default()) | `EVR` | yes |
| `control_flow.continue_to_break` | replace Continue(value) with Break(Default::default()) | `EVR` | yes |
| `control_flow.is_break_to_is_continue` | replace is_break with is_continue | `EVR` | yes |
| `control_flow.is_continue_to_is_break` | replace is_continue with is_break | `EVR` | yes |

#### `ordering`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `ordering.less_to_equal` | replace Ordering::Less with Ordering::Equal | `EVR` | yes |
| `ordering.less_to_greater` | replace Ordering::Less with Ordering::Greater | `EVR` | yes |
| `ordering.equal_to_less` | replace Ordering::Equal with Ordering::Less | `EVR` | yes |
| `ordering.equal_to_greater` | replace Ordering::Equal with Ordering::Greater | `EVR` | yes |
| `ordering.greater_to_less` | replace Ordering::Greater with Ordering::Less | `EVR` | yes |
| `ordering.greater_to_equal` | replace Ordering::Greater with Ordering::Equal | `EVR` | yes |
| `ordering.is_lt_to_is_ge` | replace Ordering::is_lt with is_ge | `EVR` | yes |
| `ordering.is_ge_to_is_lt` | replace Ordering::is_ge with is_lt | `EVR` | yes |
| `ordering.is_le_to_is_gt` | replace Ordering::is_le with is_gt | `EVR` | yes |
| `ordering.is_gt_to_is_le` | replace Ordering::is_gt with is_le | `EVR` | yes |
| `ordering.is_eq_to_is_ne` | replace Ordering::is_eq with is_ne | `EVR` | yes |
| `ordering.is_ne_to_is_eq` | replace Ordering::is_ne with is_eq | `EVR` | yes |

#### `try`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `try.propagate_to_unwrap` | replace ? propagation with unwrap | `EVR` | yes |

#### `fallback`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `fallback.unwrap_or_to_default` | replace unwrap_or with unwrap_or_default | `EVR` | yes |
| `fallback.unwrap_or_else_to_default` | replace an unwrap_or_else fallback with a default | `EVR` | yes |
| `fallback.map_or_to_default` | replace a map_or fallback with a default | `EVR` | yes |
| `fallback.map_or_else_to_default` | replace a map_or_else fallback with a default | `EVR` | yes |

#### `iter`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `iter.any_to_all` | replace any with all | `EVR` | yes |
| `iter.all_to_any` | replace all with any | `EVR` | yes |
| `iter.min_to_max` | replace min with max | `EVR` | yes |
| `iter.max_to_min` | replace max with min | `EVR` | yes |
| `iter.first_to_last` | replace first with last | `EVR` | yes |
| `iter.last_to_first` | replace last with first | `EVR` | yes |
| `iter.remove_sort` | remove a sort from a chain | `SDL` | yes |
| `iter.remove_dedup` | remove a deduplication from a chain | `SDL` | yes |
| `iter.remove_rev` | remove rev from an iterator pipeline | `EVR` | yes |
| `iter.remove_filter` | remove filter from an iterator pipeline | `EVR` | yes |
| `iter.take_to_skip` | replace take with skip | `EVR` | yes |
| `iter.skip_to_take` | replace skip with take | `EVR` | yes |

#### `string`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `string.starts_with_to_ends_with` | replace starts_with with ends_with | `EVR` | yes |
| `string.ends_with_to_starts_with` | replace ends_with with starts_with | `EVR` | yes |
| `string.lower_to_upper` | replace to_lowercase with to_uppercase | `EVR` | yes |
| `string.upper_to_lower` | replace to_uppercase with to_lowercase | `EVR` | yes |
| `string.trim_start_to_trim_end` | replace trim_start with trim_end | `EVR` | yes |
| `string.trim_end_to_trim_start` | replace trim_end with trim_start | `EVR` | yes |

#### `collection`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `collection.omit_element` | omit an element from a vec! literal | `SDL` | yes |
| `collection.reverse_vec` | reverse the elements of a vec! literal | `EVR` | yes |
| `collection.reverse_array` | reverse the elements of an array literal | `EVR` | yes |

#### `assign_value`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `assign_value.default` | replace an assigned value with its type's default | `EVR` | yes |

#### `call`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `call.replace_with_default` | replace a call and its side effects with a default value | `SDL` | yes |

#### `call_result`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `call_result.default` | preserve a call's side effects but replace its result with a default | `EVR` | yes |

#### `parameter`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `parameter.default_shadow` | shadow a function parameter with its type's default | `EVR` | yes |

#### `regex`

| Mutator | What it does | Alias | Default |
| --- | --- | --- | --- |
| `regex.remove_start_anchor` | remove a regular expression's leading anchor | `EVR` | yes |
| `regex.remove_end_anchor` | remove a regular expression's trailing anchor | `EVR` | yes |
| `regex.star_to_plus` | replace a regular-expression * quantifier with + | `EVR` | yes |
| `regex.plus_to_star` | replace a regular-expression + quantifier with * | `EVR` | yes |
| `regex.optional_to_required` | remove a regular-expression ? quantifier | `EVR` | yes |
| `regex.negate_character_class` | toggle negation of a regular-expression character class | `EVR` | yes |

<!-- end generated -->

## What the catalog deliberately omits

Gamma wraps each site as `if guard { mutant } else { original }`.
Both branches must have compatible types.
This requirement limits which replacements the schema can express.

Failure-message text remains unchanged.
Gamma does not mutate arguments to `expect` or `expect_err`, or traverse macro
contents such as `panic!`, `assert!`, and `assert_eq!`.
Those messages describe an existing failure.
Changing them tests wording rather than the behavior under test.
The call itself remains eligible for mutations such as method replacement.

The `range` family shifts endpoints instead of swapping `..` and `..=`.
For integers, `a..b + 1` covers the same values as `a..=b`, subject to overflow.
`Range` and `RangeInclusive` have different types, so a direct swap cannot compile.
For proven floats, Gamma shifts the endpoint by `1.0`.
That shift does not claim equivalent inclusive/exclusive behavior.

The `iter` family explicitly adapts type-changing pipelines.
`any`/`all` return `bool`, while `min`/`max` and `first`/`last` return `Option<T>`.
Those pairs already agree on their return type.
`take`/`skip`, filter removal, and reverse removal change the concrete adapter type.
Gamma wraps both branches in `gamma_rt::Either` to preserve their shared iterator
contract.

This adapter requires an iterator-shaped receiver.
It does not support `Option::filter`.
`sort` and `dedup` return `()` and modify their receiver.
Gamma removes their statements instead.

A non-iterator `impl Trait` return gets no inferred return-value mutant.
Its body chooses one concrete type, which an arbitrary replacement cannot necessarily
match.
`impl Iterator` is the supported exception because `gamma_rt::Either` can wrap both
iterator types.
The synthesis rules below describe the bounds that wrapper preserves.

Under default selection, expression increments and decrements require numeric evidence.
Evidence includes annotations, typed initializers, struct fields, casts, arithmetic,
numeric-only methods such as `saturating_sub`, indexing, and integer comparisons.
Without that evidence, Gamma avoids speculative mutations of non-numeric expressions.
This can also omit numeric sites whose source does not establish their type.
Explicit selectors admit the uncertain forms described under
[Choosing what to run](#choosing-what-to-run).

Const contexts generate no mutants.
These include `const fn` bodies, `const` and `static` initializers, and array lengths.
Mutation guards require a runtime function call, which const evaluation does not
permit.
A file full of `const fn` can therefore show few or no mutants.
That limit is not evidence that the code is well tested.

Gamma also omits proven already-default replacements.
Examples include `None` returns and `false` returns when `Default::default()`
resolves to the standard trait.
An unrelated same-named type elsewhere in the package does not invalidate local
name evidence.
Actual hidden names, unresolved imports, and unknown expansion still prevent proof.

### How return values are synthesized

`fn_value` constructs replacements recursively from the return type.
A `Result<Option<bool>, E>` yields `Ok(None)`, `Ok(Some(true))` and
`Ok(Some(false))`, plus `Err(Default::default())` when `E` has proven default evidence.
The same recursion covers tuples, collections, maps, `Box`, `Rc`, `Arc`,
`Cow` and `NonZero`.
Depth and width limits prevent deeply generic signatures from generating unbounded
populations.

Every generated `Default::default()` requires positive source-visible evidence for the
type being defaulted. This applies recursively and under explicit mutator selection too.
Supported standard types, resolved package derives or implementations, and applicable
`Default` bounds can provide that evidence. Unresolved dependency types, opaque macros,
conditional implementations, and unresolved array lengths do not justify a default.
Independent alternatives such as `None` and empty standard collections remain available
without a payload default. This intentionally omits some viable macro- or dependency-provided
defaults that source analysis cannot establish.

If you know a value that the signature accepts,
[state it explicitly](#stating-the-value-yourself).

To reach an error type that has no `Default`, name the values yourself:

```bash
cargo gamma run --error 'MyError::Io' --error 'MyError::Eof'
```

Each becomes its own `fn_value.err_with` mutant on every function returning a `Result`.

An error default requires positive evidence for the resolved error payload, including one
fixed by a crate-local alias such as `pub type Result<T> = std::result::Result<T, MyError>`.
Without that evidence, the function keeps its constructible `Ok` replacements but receives
no generated `Err` default. Use `--error` to supply error values explicitly.

Standard-type recognition uses the final path segment and type-argument count.
This supports bare, qualified, and re-exported names without full compiler name
resolution.
A custom `Vec` without type arguments does not match standard `Vec<T>`.
It needs its own `Default` evidence rather than a guessed `Vec::new()`.

A custom type can match both a standard name and its argument shape.
Positive workspace `Default` evidence selects `Default::default()` for that type.
Without such evidence, a guessed standard constructor can produce an unviable
mutant.

A function returning a reference is not given a fabricated leaked allocation. Such a
replacement can change ownership and lifetime behavior independently of its value.
Reference payloads also frequently lack source evidence for a compiling value. This
includes `&mut str`, for which a fabricated `String` allocation requires a leak.
Use `#[gamma::value(...)]` where a stable reference value is available and meaningful.

A function returning `impl Iterator` receives `core::iter::empty()`.
It also receives `core::iter::once(v)` for each constructible `Item` value.
The original body and replacement usually produce different concrete iterator types.
Gamma wraps each branch in a variant of `gamma_rt::Either`.
This two-parameter enum implements iteration when both variants do.

The wrapper needs no allocation or dynamic dispatch, which selects an implementation
at runtime.
It preserves `Send`, `Sync`, `Clone`, exact-size, and double-ended bounds when
both variants support them.
`Box<dyn Iterator>` does not preserve those bounds automatically.
The same approach covers `impl ExactSizeIterator`, `impl DoubleEndedIterator`,
and `impl FusedIterator`.
A bare `impl Iterator` without an explicit `Item` still receives an empty mutant.
The wrapper infers its item type from the original branch.

### Stating the value yourself

Source analysis cannot construct a suitable replacement for every return signature.
`#[gamma::value(<expr>)]` specifies the replacement explicitly.
For example:

```rust
#[gamma::value(Box::new(NullSink))]
pub fn sink(&self) -> Box<dyn Sink> {
    Box::new(FileSink::new(&self.path))
}
```

The site receives a `fn_value.stated` mutant substituting `Box::new(NullSink)` instead of being
omitted.
The attribute comes from `cargo-gamma-attrs`, like the
[suppression attributes](../README.md#suppressing-mutations).
It expands to the unchanged item and adds no runtime work to normal builds.

Use a stated value when Gamma cannot name one conservatively.
Examples include bare type parameters, unresolved associated types, references,
`Box<dyn Trait>`, and non-iterator `impl Trait`.
The explicit value lets the family test whether callers distinguish that return.

Use a stated value when an inferred replacement does not test the behavior you want.
It replaces inferred body values at that site rather than joining them.
For example, `#[gamma::value(u32::MAX)]` selects that boundary value instead of an
inferred value such as `0`.

An unresolved concrete type or alias receives no guessed default. A stated value supplies
the replacement explicitly and is still validated by the compiler.

The attribute follows these rules:

- Supply exactly one Rust expression and one `#[gamma::value]` per item.
  Missing, multiple, or invalid expressions and duplicate attributes are compile errors.
- Place it only on a function or method with a body.
  Modules, impl blocks, and trait methods without bodies reject it.
  Enclosing items never pass it to their children or implementations.
- Use it only to add or replace body values.
  It does not remove a site or change another family.
  A site can also carry a suppression, which takes precedence.
- Let the compiler judge type compatibility.
  Discovery accepts the expression without proving its type.
  An invalid replacement fails the build and is withdrawn as `unviable`.
- Use a non-const function or method with a nonempty body.
  Const functions and empty bodies do not support stated-value mutation.

A supported stated value is visible without building anything in `cargo gamma list mutants`.
Unsupported annotations are rejected rather than treated as working hints that quietly do nothing.

### Mutants that are never offered

Gamma omits replacements that reproduce the original code.
For example, `fn ready() -> bool { true }` receives no `fn_value.bool_true`.
No test can distinguish that identical program.
Gamma compares tokens, so layout and comments do not affect the decision.
Other replacement values remain available.

Gamma does not replace an `impl Default` method named `default` with
`Default::default()`.
That calls the same function recursively instead of returning a different answer.
Other mutations remain eligible.
For example, Gamma still changes the `7` in
`fn default() -> Self { Thing { n: 7 } }`.

### Mutants that cannot compile

Source analysis cannot prove that every candidate compiles.
Unknown types and speculative selection can produce invalid replacements.
Gamma withdraws proven compiler failures automatically, in batches rather than
with one build per mutant.
It reports them as `unviable` and excludes them from the score.
Use `--show-unviable` to list them.

## Mutator presets

A mutator preset names a set of mutators.
It selects related mutations without requiring a manually maintained list.
For example, `@arithmetic` selects arithmetic-related families.

Presets are written with a leading `@` and are accepted anywhere a mutator name is: `--mutators`, the
`mutators` key in `gamma.toml`, and every [suppression](../README.md#suppressing-mutations) directive. They compose with
families, individual mutators and `!` negation, applied left to right:

```bash
cargo gamma run --mutators @arithmetic            # just the number crunching
cargo gamma run --mutators @control,@logical      # two presets at once
cargo gamma run --mutators @all,!stmt             # everything but statement deletion
cargo gamma run --mutators @numeric,!literal.int_increment  # a preset, less one mutator
```

`cargo gamma list presets` prints the table below resolved against your current configuration.

<!-- begin generated: presets -->

| Mutator preset | What it selects | Expands to |
| --- | --- | --- |
| `@all` | every registered mutator | `*` |
| `@default` | the mutators enabled when none are named | `@default` |
| `@pedantic` | additional low-yield mutations excluded from the default selection | `fn_value.some` |
| `@boundary` | relational and boundary conditions | `relational`, `range`, `ordering` |
| `@arithmetic` | arithmetic, bitwise, shift and compound assignment | `arith`, `bitwise`, `shift`, `assign` |
| `@logical` | logical operators and branch conditions | `logical`, `bool_expr`, `cond`, `match_guard` |
| `@control` | the choices control flow makes: conditions, guards, arms and loop exits | `cond`, `match_guard`, `match_arm`, `loop`, `return_value`, `control_flow` |
| `@removal` | statement and side-effect deletion | `stmt`, `unary`, `match_arm`, `struct_field`, `collection.omit_element`, `call` |
| `@semantics` | Rust and library meaning: propagation, fallbacks, calls, iterators, regexes and collections | `option`, `result`, `control_flow`, `ordering`, `try`, `fallback`, `iter`, `string`, `collection`, `assign_value`, `call_result`, `regex` |
| `@literals` | literal and constant replacement | `literal` |
| `@numeric` | literal replacement and focused numeric expression perturbation | `literal.int_to_zero`, `literal.int_to_one`, `literal.int_increment`, `literal.int_decrement`, `literal.float_to_zero`, `literal.float_to_one`, `literal.float_negate`, `expr` |
| `@extreme` | a synonym for `all`, kept because scripts name it | `*` |

<!-- end generated -->

### Which one to reach for

Without `--mutators`, Gamma uses `@default`.
Scripts can name it explicitly.
For example, `@default,!literal` starts from the release's default policy and
removes literal mutations.

`@pedantic` currently contains only `fn_value.some`.
Select it alone to study that mutation.
Use `--mutators @default,@pedantic` to add it to an ordinary run.
Membership stays narrow until evidence from multiple repositories supports more
candidates.

`@boundary` focuses on comparisons and range boundaries.
Use it to investigate off-by-one behavior.
Inspect survivors for missing assertions and equivalent replacements.

A preset is a starting point.
To adjust it, name the preset and subtract unwanted mutators.
For example, `--mutators @semantics,!option` keeps the preset except for the
`option` family.

There is no cargo-mutants parity preset.
The two tools have overlapping but different catalogs.
One preset name cannot express equivalent populations.
Select families explicitly when comparing the tools.
