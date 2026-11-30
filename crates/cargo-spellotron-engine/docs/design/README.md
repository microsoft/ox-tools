# Spell-checking engine

This crate is an internal implementation detail of `cargo-spellotron`, not a supported
library; its API changes without notice. The application supplies dictionaries, spelling
policy, and document text; the engine produces word- and document-level findings with
original-source byte spans and bounded suggestions.

The engine composes the extraction and text crates with the pure-Rust `spellbook`
dictionary implementation. Tokenization, identifier splitting, capitalization,
suppressions, corrections, and suggestion selection belong here. Repository discovery,
configuration files, caches, report formats, and editor transport do not.

Findings retain the distinction between an unknown word and an authoritative correction;
the application uses that distinction when choosing which fixes are safe to automate.
Optional `serde` support enables serialization of domain values.

Suggestions are a pure function of the dictionary text, the words accepted into it, and the
misspelling. `spellbook`'s suggester keeps the first of equally scored candidates in its word
tables' iteration order, so the engine builds those tables with a fixed-seed hasher rather than
the randomly seeded default; otherwise two runs over the same tree could offer different
suggestions, and `fix` would rewrite a different set of findings.

A `WordChecker` is shared by every checking worker. Each worker keeps a small, bounded
memo of the verdicts it has already reached for the current checker. Suggestions are
expensive, so the checker shares a bounded suggestion cache across workers, evicting with a
CLOCK sweep that never removes a word whose suggestions are still being computed. Only one
caller computes a given word's suggestions; the others wait for that result, and if the
computing caller gives up, they all retry. Repeated findings for one word share a single
suggestion list rather than copying it.

Tests cover the checker, dictionaries, document checking, Unicode text, and tokenizer
properties. Property suites use fixed seeds and check content invariants: every token is the
source text at its span, and spans are ordered and do not overlap. The suggestion cache's
coordination is model-checked with Loom by the `cargo-spellotron-engine-loom` test target,
which runs only when built with `--cfg loom` and the `loom` feature. The existing checking benchmark is retained. The crate must build
for WebAssembly, musl, and ARM Linux, so native dependencies, build scripts, and generated
grammars are forbidden in this graph. CI does not currently check this; the distribution guide
describes the manual check.

The [application design](../../../cargo-spellotron/docs/design/README.md) describes the
batch and editor consumers.
