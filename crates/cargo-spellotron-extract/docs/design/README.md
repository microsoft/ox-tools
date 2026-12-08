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

Markdown extraction and link checking share one reading of a document. `markdown_outline`
runs the same scan as `extract` and returns, beside the prose, where each block of prose
starts and every inline link and link reference definition with the spans of its destination
and label. Link checking takes all of its Markdown structure from it, so the two can never
disagree about what is code, prose, a definition, or a destination.

Markdown HTML tags and link reference definitions are recognized by the specification's
single-line forms and skipped whole, attribute values and definition titles included, matching
how HTML files and inline link titles are treated; a form split across lines stays prose. A
backslash-escaped `<` opens no tag. A definition must start a block: it cannot interrupt a
paragraph, which a blank line, an ATX heading, a one-line HTML comment, a thematic break, or a
heading underline ends, with any block-quote markers before them set aside. A definition must also
be indented fewer than four columns from the margin (indentation inside a list item is not
measured from the item's content, so such a line stays prose), have a label of at most 999
characters, name a non-empty destination (or `<>`) whose unescaped parentheses balance, and end
with at most one complete title separated from the destination by whitespace. A footnote
definition (`[^label]: text`) is prose.

An inline link's destination and title are skipped up to the `)` that closes the link:
parentheses nest only inside a bare destination, so one in an angle-bracket destination or a
title neither opens nor closes anything, and a link whose parenthesis never closes on its line
stays prose. A bare destination ends at ASCII whitespace, and a backslash in it escapes only ASCII
punctuation, as in the specification.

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
