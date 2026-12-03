# Source extraction

This crate identifies languages and extracts prose-bearing source regions and identifiers
using declarative syntax descriptions and shared lexical scanners. It depends on
`cargo-spellotron-text`, not on dictionaries or application configuration. Like the other Spellotron library crates, it is an internal implementation detail of
`cargo-spellotron`, not a supported library; its API changes without notice.

Input is a source string and language description; output is a sequence of typed segments
whose spans refer to the original input bytes. Strings are not decoded: escapes stay raw,
so a proposed correction can be applied to the source rather than to an imaginary decoded
buffer. Malformed or incomplete source must not cause invalid spans or panics.

Scanners recognize character literals in the Rust and C language families, so a quote
character such as `'"'` does not open a string that swallows the rest of the file. Markdown
code spans close only on a backtick run of the same length as the one that opened them,
following the Markdown specification.

Language discovery, supported scopes, and scanner behavior are exercised by checked-in
language fixtures, integration tests, and the companion fuzz crate. The library must
compile for WebAssembly, musl, and ARM Linux without C, build scripts, parser generators,
or generated grammars. It performs no filesystem discovery or writes.

Tree-sitter is not used because its grammars are generated C, compiled by a C compiler at build
time. Locating comments needs lexical scanning rather than a full parse tree, and a scanner
driven by a per-language table provides that precision without a C toolchain. The cost is that
this crate knows where comments, literals, and declared names *are*, and nothing about what
they *mean*: it cannot tell a test fixture's string from a user-facing one, and it recognizes a
declaration by the keyword that introduces it rather than by parsing one.

See the [application design](../../../cargo-spellotron/docs/design/README.md) for how
extraction feeds document analysis.
