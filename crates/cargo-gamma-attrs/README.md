<div align="center">
 <img src="./logo.png" alt="Cargo-Gamma-Attrs Logo" width="96">

# Cargo-Gamma-Attrs

[![crates.io](https://img.shields.io/crates/v/cargo-gamma-attrs.svg)](https://crates.io/crates/cargo-gamma-attrs)
[![docs.rs](https://docs.rs/cargo-gamma-attrs/badge.svg)](https://docs.rs/cargo-gamma-attrs)
[![MSRV](https://img.shields.io/crates/msrv/cargo-gamma-attrs)](https://crates.io/crates/cargo-gamma-attrs)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

Attribute macros for controlling mutations and declaring shared test resources to
[`cargo-gamma`][__link0].

```rust
#[gamma::skip]
fn hand_verified(x: u32) -> u32 {
    x + 1
}

#[gamma::skip(arith, reason = "fixed-point math, checked by proptest")]
fn scaled(a: i64, b: i64) -> i64 {
    a * b / 1000
}

#[gamma::test_timeout_multiplier(3.0)]
fn slow_algorithm(data: &[u8]) -> usize {
    data.len() * 2
}
```

Mutation-control macros such as [`skip`][__link1] and [`test_timeout_multiplier`][__link2] expand to
the annotated item unchanged. Those attributes exist so that `cargo-gamma` can see them, and so
that a typo in a selector list or invalid argument is a compile error in your crate rather than
a silently ineffective directive. [`resource`][__link3] preserves the annotated test or module and
also emits a hidden ignored test that lets `cargo-gamma` discover its resource declaration from
the compiled test harness.

## Depending on it

```toml
[dependencies]
cargo-gamma-attrs = "0.8"
```

The package is `cargo-gamma-attrs` but its library is named `gamma`, which is what lets the
attributes be written as `#[gamma::skip]` with no `use` and no rename in the manifest. That
spelling matters more than it looks: it is the same text as the comment form, so the two
channels stay character-for-character identical and one can become the other by deleting two
slashes.

Use an ordinary dependency for mutation-control attributes written on the code being measured:
`cargo build` compiles a library target without its dev-dependencies. The crates are tiny and
those attributes expand to nothing, so what ships is a build-time dependency and no code. A
crate that would rather not carry one at all has the comment form, which needs no dependency
whatever:

```text
// #[gamma::skip(arith)]
fn scaled(a: i64, b: i64) -> i64 { a * b / 1000 }
```

If the crate uses only [`resource`][__link4] on tests, a dev-dependency is enough:

```toml
[dev-dependencies]
cargo-gamma-attrs = "0.8"
```

## The vocabulary

Mutation-control arguments use the same selector language as the command line and config file, so one name
learned is one name that works everywhere. A selector is a mutator name (`arith.add_to_sub`), a
family prefix (`arith`), a profile (`@arithmetic`), or an academic alias (`ROR`); `!` in front
removes one from the set, and selectors apply left to right, so `arith, !arith.add_to_sub`
means what it reads as. No arguments at all means every mutator.

```rust
// Every mutator.
#[gamma::skip]
fn everything() {}

// One mutator, by its full name.
#[gamma::skip(relational.lt_to_le)]
fn one_mutator(a: u32, b: u32) -> bool {
    a < b
}

// A whole family.
#[gamma::skip(literal)]
fn a_family() -> &'static str {
    "not asserted on"
}

// A profile.
#[gamma::skip(@arithmetic)]
fn a_profile(a: i32, b: i32) -> i32 {
    a * b + 1
}

// An academic alias, matched case-insensitively.
#[gamma::skip(ROR)]
fn an_alias(a: u32, b: u32) -> bool {
    a >= b
}

// A family, minus one of its members.
#[gamma::skip(arith, !arith.add_to_sub)]
fn all_but_one(a: i32, b: i32) -> i32 {
    a * b - 1
}
```

Two optional named arguments may follow the selectors:

* `reason = "..."` — why the suppression exists. It is carried into the report, so a reviewer
  meets the justification beside the number rather than having to go and find the line.
* `tag = "..."` — a label for grouping suppressions, so a project can audit “everything we
  skipped for performance” as a set.

```rust
#[gamma::skip(stmt, reason = "instrumentation only", tag = "telemetry")]
fn record(counter: &mut u64) {
    *counter += 1;
}
```

Both must be string literals. Writing `reason = performance` or `reason("...")` is a compile
error, which is the point: a suppression that does not parse should fail loudly rather than
quietly cover nothing.

These next four examples are compiled and required to *fail*, because the claim above is the
whole reason this crate exists and asserting it anywhere else would only prove that a token
stream containing `compile_error!` was produced — not that a user’s build stops. The failure
reaches the user’s build or it does not, and only compiling one can tell.

```rust
// `reason` is not a string literal.
#[gamma::skip(reason = performance)]
fn scaled(a: i64) -> i64 {
    a * 2
}
```

```rust
// `reason` is called rather than assigned.
#[gamma::skip(reason("hand verified"))]
fn scaled(a: i64) -> i64 {
    a * 2
}
```

```rust
// `tag` is a number.
#[gamma::expect_survived(literal, tag = 7)]
fn describe(n: usize) -> String {
    format!("{n} items")
}
```

```rust
// The same rule applies however deeply the argument is nested.
#[gamma::expect_killed(a(b(tag = 7)))]
fn checksum(bytes: &[u8]) -> usize {
    bytes.len()
}
```

```rust
// A named value ends at the literal, so a selector-free typo cannot become `skip` for all.
#[gamma::skip(reason = "hand verified" + unexpected)]
fn scaled(a: i64) -> i64 {
    a * 2
}
```

The item itself still parses in every one of those cases: the macro expands to the item
*preceded* by the `compile_error!`, so the build reports the malformed attribute and nothing
else. An expansion that swallowed the item would bury one honest diagnostic under every use of
the function it annotated.

```rust
#[gamma::skip(reason = performance)]
fn scaled(a: i64) -> i64 {
    a * 2
}

// Resolves, which it could not if the attribute had eaten the item it was written on. The only
// error this example produces is the one about `reason`.
fn caller() -> i64 {
    scaled(21)
}
```

## The suppression macros

[`skip`][__link5] withdraws mutants. [`expect_survived`][__link6] and [`expect_killed`][__link7] assert
the opposite things about them and fail the run when the assertion breaks: the first is a
ratchet for a known gap, so that closing it is deliberate and visible rather than accidental,
and the second pins a test whose value someone wants protected from erosion.

```rust
// Records a gap. If someone later writes a test that kills these mutants, the run fails until
// the attribute is removed — so the gap closes on purpose, with the record cleaned up.
#[gamma::expect_survived(literal, reason = "log text is deliberately not asserted on")]
fn describe(n: usize) -> String {
    format!("processed {n} items")
}

// Pins a guarantee. If a refactor weakens the suite until one of these mutants survives, the
// run fails immediately rather than after the score has slowly drifted.
#[gamma::expect_killed]
fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u32::from(*b))
    })
}

// Both take the same selectors, so an expectation can be as narrow as a suppression.
#[gamma::expect_killed(relational, reason = "the boundary tests exist to catch exactly these")]
fn in_range(x: i32, low: i32, high: i32) -> bool {
    x >= low && x <= high
}
```

## Stating a value

[`value`][__link8] states the expression
`cargo-gamma` substitutes for a function’s body when it mutates the value that function
returns, in place of the one it would otherwise guess from the return type:

```rust
// The tool cannot name a value of `dyn Reader`, so without this the site is never mutated and
// nothing ever asks whether the returned reader is checked.
#[gamma::value(Box::new(File))]
fn reader() -> Box<dyn Reader> {
    Box::new(File)
}

// Here it replaces a guess rather than creating a mutant that did not exist.
#[gamma::value(u32::MAX)]
fn budget() -> u32 {
    512
}
```

It takes one expression rather than selectors, and it can only ever *add* a mutant or change
what an existing one substitutes — it is not a suppression channel, and the site it is written
on keeps being mutated whether the stated value compiles or not. A value that does not
type-check becomes an unviable mutant and is withdrawn on the round that discovers it, exactly
as a bad guess would have been.

Write exactly one, directly on the function or method it applies to. Two on the same item is a
compile error rather than a rule about which one wins, and it is not inherited from an `impl`
block or a module, because one expression essentially never type-checks as the body of every
function beneath one.

```rust
// Two stated values, which would otherwise leave the answer to expansion order.
#[gamma::value(0)]
#[gamma::value(1)]
fn budget() -> u32 {
    512
}
```

## Where they can go

The suppression macros go on any item, and cover everything beneath it — so an attribute on a
module covers the module, and one on an `impl` covers every method in it:

```rust
#[gamma::skip(arith, reason = "generated fixed-point tables")]
mod tables {
    pub fn scale(x: i64) -> i64 {
        x * 4096
    }
}

struct Cursor {
    at: usize,
}

#[gamma::skip(reason = "exercised only through the fuzzer")]
impl Cursor {
    fn advance(&mut self) {
        self.at += 1;
    }

    fn at_start(&self) -> bool {
        self.at == 0
    }
}
```

[`value`][__link9] is the exception, and deliberately so: it goes on a function or a method and
nowhere else, because the expression it states has to type-check as that one signature’s body.

## Relationship to the comment form

Attributes in statement and expression position are still unstable, so the primary channel for
surgical suppression is a comment that is *character-for-character* the attribute form:

```text
// #[gamma::skip(arith)]
let total = a * scale + offset;
```

When expression attributes stabilize, deleting the two slashes turns every such comment into
real Rust. This crate is what those comments become.

The comment form takes exactly the same arguments, so nothing has to be relearned to move from
one to the other:

```text
// #[gamma::skip(relational, reason = "the bound is checked one frame later")]
if index < self.len {
    // #[gamma::skip(stmt, tag = "telemetry")]
    self.hits += 1;
}

// #[gamma::expect_killed(@boundary)]
let clamped = value.min(limit);
```

The comment form is not validated by the compiler, since it is a comment — `cargo-gamma`
diagnoses a misspelled selector there instead, and refuses to treat an unrecognized directive
as a suppression that quietly did nothing.

Choose the attribute when the unit being excused is a whole item, and the comment when it is one
statement or one expression inside an item that is otherwise worth mutating. A third channel,
`gamma.toml`, is the right place for a policy that is about the project rather than about
any particular line.


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-gamma-attrs">source code</a>.
</sub>

 [__cargo_doc2readme_dependencies_info]: ggGmYW0CYXZlMC43LjNhdIQblRYhli3L8qob_NSi_WYo69wbWnMVqZw3jJwb3u56HnT6RDphYvRhcoQblLYnJB56AyEbfbb2_t-JneYbibCopPaBtqQbUZoWvxNlBMRhZIGDcWNhcmdvLWdhbW1hLWF0dHJzZjAuMTAuMHFjYXJnb19nYW1tYV9hdHRycw
 [__link0]: https://crates.io/crates/cargo-gamma
 [__link1]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.skip.html
 [__link2]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.test_timeout_multiplier.html
 [__link3]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.resource.html
 [__link4]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.resource.html
 [__link5]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.skip.html
 [__link6]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.expect_survived.html
 [__link7]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.expect_killed.html
 [__link8]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.value.html
 [__link9]: https://docs.rs/cargo-gamma-attrs/0.10.0/cargo_gamma_attrs/attr.value.html
