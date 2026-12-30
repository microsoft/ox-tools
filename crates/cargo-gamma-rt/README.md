<div align="center">
 <img src="./logo.png" alt="Cargo-Gamma-Rt Logo" width="96">

# Cargo-Gamma-Rt

[![crates.io](https://img.shields.io/crates/v/cargo-gamma-rt.svg)](https://crates.io/crates/cargo-gamma-rt)
[![docs.rs](https://docs.rs/cargo-gamma-rt/badge.svg)](https://docs.rs/cargo-gamma-rt)
[![MSRV](https://img.shields.io/crates/msrv/cargo-gamma-rt)](https://crates.io/crates/cargo-gamma-rt)
[![CI](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml/badge.svg)](https://github.com/microsoft/ox-tools/actions/workflows/anvil-scheduled.yml)
[![Coverage](https://codecov.io/gh/microsoft/ox-tools/graph/badge.svg?token=FCUG0EL5TI)](https://codecov.io/gh/microsoft/ox-tools)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../LICENSE)
<a href="../.."><img src="../../logo.svg" alt="This crate was developed as part of the Oxidizer project" width="20"></a>

</div>

Runtime support injected into crates under mutation test by `cargo-gamma`.

This crate is injected into the dependency graph of the crate under test while a mutation run
is in progress. You should never need to depend on it directly.

`cargo-gamma` rewrites the crate under test so that every mutation site carries a *guard*: a
cheap runtime check that activates exactly one mutant. That lets a whole population of mutants
live in a single compiled artifact — the *mutant schema*, after Untch, Offutt and Harrold, who
introduced the construction in 1993 — instead of requiring one build per mutant. Since a build
is by far the most expensive step in the loop, testing a mutant drops from minutes to the cost
of launching a process.

## What a guard looks like

[`a`][__link0] selects the active guard branch. Guard shape follows what Rust accepts at the mutation
site:

```text
// an expression, whose value the mutant replaces
(if ::gamma_rt::a(7u32) { (a) <= (b) } else { a < b })

// a block, whose body the mutant replaces
{ if ::gamma_rt::a(12u32) { Default::default() } else { ..the real body.. } }

// a statement, which the mutant deletes
if !::gamma_rt::a(19u32) { self.entries.push(value); }
```

Sites nest — in `a + b < c` the `<` site contains the `+` site — and only the `else` arm carries
instrumented children. Exactly one mutant is live in a process, so if the `<` mutant is active
then no `+` mutant can be, and the taken arm can hold plain original text. That is what keeps
the encoding linear in the size of the source rather than exponential in nesting depth.

## You do not depend on this crate

`cargo-gamma` copies the workspace to a scratch tree, writes this crate into it, and adds the
dependency there. Nothing is added to your manifest, nothing is fetched from the network, and
your own build is never instrumented. The package is `cargo-gamma-rt` but its library is named
`gamma_rt`, which is why instrumented source can say `::gamma_rt::a` without a rename.

The copy embedded in the tool is this exact source, so the vendored runtime cannot drift from
the one the guards were generated against.

## Why this crate has no dependencies

It has zero dependencies, no build script and no `std`, by design. Its empty features expose
only coordinator or repository test plumbing; the vendored crate enables none of them.
Anything else would perturb feature unification in *the user’s* tree, which could change what
their code compiles to and therefore what their tests prove, or stop a `no_std` tree from
building once the shim is injected into it. Zero dependencies is a correctness requirement,
not a preference.

For the same reason [`a`][__link1] must stay trivial. It is called at every mutation site of every
execution of the suite, so its cost is multiplied by the whole population: a cached atomic load
and a comparison, behind a branch the predictor learns immediately.

## A worked example

Given this function, and a mutant that turns `<` into `<=`:

```rust
fn below(a: u32, b: u32) -> bool {
    a < b
}
```

`cargo-gamma` rewrites it in the scratch tree as:

```rust
fn below(a: u32, b: u32) -> bool {
    if ::gamma_rt::a(7u32) {
        (a) <= (b)
    } else {
        a < b
    }
}
```

The whole population lives in one binary, and the run launches it once per mutant:

```text
GAMMA_ACTIVE=7  ./target/debug/deps/my_crate-abc123   # mutant 7 is live
GAMMA_ACTIVE=8  ./target/debug/deps/my_crate-abc123   # mutant 8 is live
./target/debug/deps/my_crate-abc123                   # nothing is live: the baseline
```

## Selection protocol

The active mutant is named by the [`ACTIVE_VAR`][__link2] environment variable, captured exactly once
during process startup before user code can start threads. The value is a decimal mutant
ordinal. [`NONE`][__link3] means no mutant is active, which is how the baseline run and every ordinary
build behave — including builds of proc macros, where an active mutant could otherwise hang the
compiler.

An unset, empty, or unparsable value all mean [`NONE`][__link4]. A build that links this crate but is not
being driven by a mutation run must behave exactly as it did before, and the ordinals are
1-based precisely so that “absent” and “explicitly unmutated” are the same answer. Failure to
acquire the startup environment is different: the runtime emits [`ENVIRONMENT_ERROR_MARKER`][__link5]
and exits, so the parent cannot mistake a mutant that never activated for a survivor.

That distinction covers [`REACH_VAR`][__link6] as well as [`ACTIVE_VAR`][__link7]. Alongside a positive active
ordinal it records whether that active guard was reached without changing mutant selection.
With no active mutant it records no guards. A variable this process could not *read*
is a startup failure, not an absent one. A read interrupted by a signal is retried rather than
counted as a failure, since an interruption is not evidence of anything.

On Windows, the runtime installs its captured state before ordinary `.CRT$XCU` user
constructors, so instrumented code in those constructors can use guards normally.

Two further failure shapes exist because “captured, but wrong” is worse than either of the
above:

* If some other native constructor — a loader or C-runtime startup hook that runs before
  `main` — runs instrumented code before this crate’s own constructor installs the captured
  selection, a guard reached in that window emits a fixed diagnostic and terminates immediately
  without unwinding rather than silently reporting the baseline. This applies on a hosted target
  outside a Miri execution, where that installation is expected. `NONE` would otherwise be
  ambiguous between “genuinely unmutated” and “asked too early to know”, and only the first may
  ever be reported as a passing mutant.
* On a Unix with no immutable startup environment image, [`ACTIVE_VAR`][__link8] is read through
  `getenv` under the POSIX process-wide precondition that no native environment mutation runs
  concurrently. This capture happens before Rust `main`, so safe Rust has not had an opportunity
  to start a thread that violates the precondition; Rust environment mutation is unsafe for the
  same reason. A foreign native constructor that starts concurrent `setenv`, `putenv`,
  `unsetenv`, or equivalent mutation is outside this abstraction. The runtime still performs a
  second independent read and rejects a disagreement through [`ENVIRONMENT_ERROR_MARKER`][__link9] and
  immediate exit. That double-read is integrity detection for a visibly inconsistent result,
  not a proof of memory safety or proof that forbidden foreign mutation did not occur.

```rust
use gamma_rt::{ACTIVE_VAR, NONE, a, active, any};

// With no mutant selected, every guard takes its original arm.
if active() == NONE {
    assert!(!any());
    assert!(!a(NONE));
    assert!(!a(1));
    assert!(!a(9_999));
}

// Only a positive ordinal can select a mutant.
if active() != NONE {
    assert!(a(active()));
}

assert_eq!(ACTIVE_VAR, "GAMMA_ACTIVE");
```

Reading it once, rather than per call, is what makes the guard cheap; it also means a test that
sets the variable on itself changes nothing, which is the honest behavior. The run drives
selection by launching a fresh process per mutant.

## Runtime entry points

Guards call [`a`][__link10] to select a branch. Type-preserving replacements can additionally call
[`default_after`][__link11], [`increment`][__link12], [`decrement`][__link13], or [`panic_on_failure`][__link14].
[`active`][__link15] and [`any`][__link16] are there for the tool’s own diagnostics and for anyone inspecting a
scratch tree by hand:

```rust
use gamma_rt::{active, any};

// Useful in a scratch tree when you are trying to work out which mutant a failing
// reproduction actually ran.
if any() {
    println!("mutant {} is live", active());
} else {
    println!("baseline");
}
```

## Making two iterators one type

[`Either`][__link17] exists because the guard is an `if`. A function returning `impl Iterator<Item = T>`
returns a single concrete type that its body picks, so
`if a(n) { core::iter::empty() } else { ..the real body.. }` has arms of two
different types and will not compile. Wrapping each arm in a variant makes them one type:

```text
{ if ::gamma_rt::a(4u32) { ::gamma_rt::Either::L(core::iter::empty()) }
  else { ::gamma_rt::Either::R({ ..the real body.. }) } }
```

See [`Either`][__link18] for why this is not a `Box<dyn Iterator>`.

## `no_std`, and what it does not buy

This crate is `#![no_std]`. It has to be: it is injected into the dependency graph of every
crate the tool instruments, so a shim that linked `std` could not be instrumented into a tree
whose target has no `std` in its sysroot — and that failure is not attributable to any mutant,
so the rollback loop cannot withdraw anything to rescue it. The whole tree simply stops
building. The tests link `std`, which costs nothing because they are never compiled into a
user’s build.

What `no_std` does not buy is a mutation run on a target with no environment. A mutant is
selected by reading `GAMMA_ACTIVE`, which needs POSIX `getenv` or the Win32 equivalent; a
target with neither gets the arm that reports no mutant at all, so the instrumented code
compiles and runs the original everywhere. That is deliberately the safe direction — every
mutant is reported as surviving rather than a mutated program being reported as correct — but
it means the useful case is a `no_std` *crate* whose tests are run on a hosted target, which is
how nearly every `no_std` library is tested anyway.


<hr/>
<sub>
This crate was developed as part of <a href="../..">The Oxidizer Project</a>. Browse this crate's <a href="https://github.com/microsoft/ox-tools/tree/main/crates/cargo-gamma-rt">source code</a>.
</sub>

 [__cargo_doc2readme_dependencies_info]: ggGmYW0CYXZlMC43LjNhdIQblRYhli3L8qob_NSi_WYo69wbWnMVqZw3jJwb3u56HnT6RDphYvRhcoQbTTxXy_yoWDwbrm4AvjVZJYsbg1C4Hd-RZs4bs4e-38V8CWRhZIGDbmNhcmdvLWdhbW1hLXJ0ZjAuMTAuMG5jYXJnb19nYW1tYV9ydA
 [__link0]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=a
 [__link1]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=a
 [__link10]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=a
 [__link11]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=default_after
 [__link12]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=increment
 [__link13]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=decrement
 [__link14]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=panic_on_failure
 [__link15]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=active
 [__link16]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=any
 [__link17]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=Either
 [__link18]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=Either
 [__link2]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=ACTIVE_VAR
 [__link3]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=NONE
 [__link4]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=NONE
 [__link5]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=ENVIRONMENT_ERROR_MARKER
 [__link6]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=REACH_VAR
 [__link7]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=ACTIVE_VAR
 [__link8]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=ACTIVE_VAR
 [__link9]: https://docs.rs/cargo-gamma-rt/0.10.0/cargo_gamma_rt/?search=ENVIRONMENT_ERROR_MARKER
