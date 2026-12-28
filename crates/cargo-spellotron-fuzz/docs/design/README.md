# Extraction, directive, and tokenization fuzz targets

This unpublished workspace crate retains Spellotron's Bolero extraction, directive, and
tokenization targets and their checked-in corpora. Each target is an explicitly named, harness-free
Cargo test so the generated Anvil fuzz workflow can discover it without colliding with
other workspace targets.

The targets exercise arbitrary source text and supported language combinations, checking
that extraction and tokenization remain bounded and produce valid original-source
ranges. Each target also checks content, so a target that silently returns too little
output fails:

- extraction must find a word placed in each language's comment form, and a trailing
  newline must not change the segments of any input;
- directive scanning must withdraw nothing past the end of any input, and a directive of
  each scope written around a generated word must withdraw that word, in any casing, over
  exactly its scope and no other word outside its own tail;
- tokenization must keep every earlier word when a non-ASCII word is appended, find that
  word exactly once, and report exactly the lowercase letter runs of text built from
  letters and non-joining separators.

The tokenization corpus holds tokenizer-specific seeds (identifier casing, apostrophes,
URLs, backtick runs, Unicode whitespace, CRLF line endings, and non-Latin scripts), the
directive corpus holds every scope, unclosed and misordered regions, several directives
on one line, near-miss markers, and case-folded names, and every corpus includes CRLF text. Corpus files are test data, not Rust application
sources, even when their extensions resemble source files.

Normal workspace builds must compile the targets. Campaign execution uses Anvil's
existing fuzz setup and CI policy; this crate introduces no separate release or public
API. The root `fuzz` profile retains the upstream optimized, non-incremental build
settings. See the [extraction design](../../../cargo-spellotron-extract/docs/design/README.md)
and [engine design](../../../cargo-spellotron-engine/docs/design/README.md).
