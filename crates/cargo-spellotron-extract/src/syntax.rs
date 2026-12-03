// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

/// How a string literal is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StringSyntax {
    /// The opening delimiter.
    pub(crate) open: &'static str,

    /// The closing delimiter.
    pub(crate) close: &'static str,

    /// The character that quotes the next one, if the language has one.
    pub(crate) escape: Option<char>,

    /// Whether the literal may contain a newline.
    ///
    /// This is a correctness control, not a convenience one. Most languages terminate a quoted
    /// string at the end of the line, and a scanner that does not know it will treat an apostrophe
    /// in a comment as the start of a literal and swallow the rest of the file.
    pub(crate) multiline: bool,

    /// The kind of segment the contents make.
    ///
    /// Python's `"""` is a string literal to the compiler and documentation to every reader, and
    /// the reader is the one being served here.
    pub(crate) documentation: bool,
}

impl StringSyntax {
    /// A quoted literal ending at the end of the line, with backslash escapes.
    const fn quoted(delimiter: &'static str) -> Self {
        Self {
            open: delimiter,
            close: delimiter,
            escape: Some('\\'),
            multiline: false,
            documentation: false,
        }
    }

    /// A literal that may span lines.
    const fn block(delimiter: &'static str, documentation: bool) -> Self {
        Self {
            open: delimiter,
            close: delimiter,
            escape: Some('\\'),
            multiline: true,
            documentation,
        }
    }

    /// A literal opened by a prefix and closed by a bare delimiter, such as Rust's `b"..."`.
    const fn prefixed(open: &'static str, close: &'static str) -> Self {
        Self {
            open,
            close,
            escape: Some('\\'),
            multiline: true,
            documentation: false,
        }
    }

    /// A literal in which nothing is an escape, such as Rust's `r#"..."#`.
    const fn raw(open: &'static str, close: &'static str) -> Self {
        Self {
            open,
            close,
            escape: None,
            multiline: true,
            documentation: false,
        }
    }
}

/// How comments and literals are written in one language.
///
/// Languages are described by data rather than by code because the alternative — a hand-written
/// scanner per language — is how a multi-language tool ends up supporting three languages well and
/// twelve badly. One scanner, tested once, driven by a table, means adding a language is a table
/// entry and a test rather than a new place for bugs to live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a description of a language, where each flag is an independent property of that language rather than a state"
)]
pub(crate) struct Syntax {
    /// Line comment markers that introduce documentation, tried before [`Syntax::line`].
    pub(crate) doc_line: &'static [&'static str],

    /// Ordinary line comment markers.
    pub(crate) line: &'static [&'static str],

    /// Block comment delimiters that introduce documentation, tried before [`Syntax::block`].
    pub(crate) doc_block: &'static [(&'static str, &'static str)],

    /// Ordinary block comment delimiters.
    pub(crate) block: &'static [(&'static str, &'static str)],

    /// String literal forms, tried in order.
    pub(crate) strings: &'static [StringSyntax],

    /// Whether a block comment may contain another one.
    pub(crate) nested_blocks: bool,

    /// Whether a single-quoted character literal such as `'"'` is skipped as a unit.
    ///
    /// Without this, the quote inside `'"'` opens a string that runs to the next quote and swallows
    /// whatever comments lie between. A quote that does not begin a literal — a Rust lifetime or
    /// loop label such as `'a` — is stepped over like any other character.
    pub(crate) char_literals: bool,

    /// Whether a run of adjacent line comments continues across a change of comment marker.
    ///
    /// A fenced code block written across single-line comments is only recognized while the
    /// comments form one run, and what counts as one run is a matter of local convention. Rust
    /// writes a whole documentation comment in `///` or in `//!`, so a run that changed marker
    /// would be two comments and is left as two. `LDoc` opens a Lua documentation comment with
    /// `---` and continues it with `--`, so a run that changed marker is one comment and a fence
    /// opened on the first line closes on the fifth.
    ///
    /// Getting this wrong in the permissive direction lets an unterminated fence swallow an
    /// unrelated neighboring comment; getting it wrong in the strict direction reports every
    /// identifier in a documented example. Neither is a judgment the scanner can make, so the
    /// language table makes it.
    pub(crate) mixed_comment_runs: bool,

    /// Whether the whole file is prose, with no code to skip.
    pub(crate) prose: bool,

    /// Whether the prose is Markdown, whose code fences and code spans are not prose at all.
    pub(crate) markdown: bool,

    /// Keywords that introduce a declaration, each followed by the name it declares.
    ///
    /// A name is checked where it is declared and nowhere else. A misspelling in a name imported
    /// from a dependency is not something the reader can act on, so reporting it at every use is
    /// noise, and reporting it once where the project chose it is the whole value: the next person
    /// who needs the name copies its spelling rather than correcting it.
    ///
    /// The scanner cannot tell a declaration from a use, and this table is how it is told. A
    /// language that introduces no declaration by keyword — a C variable, a Haskell function, an R
    /// assignment — lists none and is unaffected, which is the honest answer for it: guessing
    /// would report every type name a file merely mentions.
    ///
    /// The reading is lexical, so a keyword whose name is a use rather than a declaration is
    /// followed anyway. C's `struct Node next;` names a type the file need not have declared; the
    /// cost is bounded, because a project that uses such a name usually declares it somewhere in
    /// the same tree.
    pub(crate) declarations: &'static [&'static str],

    /// Words that may stand between a declaration keyword and the name it introduces.
    ///
    /// Rust writes `let mut count`, and `mut` is not the name. Listing such a word here rather
    /// than among the declarations is what keeps it from introducing anything on its own: `&mut
    /// buffer` is a use of a name, and a table that could not tell the two apart would report
    /// every one of them.
    pub(crate) declaration_modifiers: &'static [&'static str],
}

impl Syntax {
    /// A language with nothing to scan for, used as the base for the tables below.
    const EMPTY: Self = Self {
        doc_line: &[],
        line: &[],
        doc_block: &[],
        block: &[],
        strings: &[],
        nested_blocks: false,
        char_literals: false,
        mixed_comment_runs: false,
        prose: false,
        markdown: false,
        declarations: &[],
        declaration_modifiers: &[],
    };

    /// Rust: `//` and `/* */` with nesting, `///`, `//!`, `/**`, `/*!` for documentation.
    pub(crate) const RUST: Self = Self {
        // Longest first: `///` must be tried before `//`, or every doc comment reads as an
        // ordinary comment whose text begins with a slash.
        doc_line: &["///", "//!"],
        line: &["//"],
        doc_block: &[("/**", "*/"), ("/*!", "*/")],
        block: &[("/*", "*/")],
        // Longest first here too, so `r##"` is not read as `r#"` followed by a stray quote. Three
        // hashes is where real code stops; a deeper literal degrades to the ordinary quoted form,
        // which ends early rather than swallowing the file.
        strings: &[
            StringSyntax::raw("br###\"", "\"###"),
            StringSyntax::raw("br##\"", "\"##"),
            StringSyntax::raw("br#\"", "\"#"),
            StringSyntax::raw("r###\"", "\"###"),
            StringSyntax::raw("r##\"", "\"##"),
            StringSyntax::raw("r#\"", "\"#"),
            StringSyntax::raw("br\"", "\""),
            StringSyntax::raw("r\"", "\""),
            StringSyntax::prefixed("b\"", "\""),
            StringSyntax::block("\"", false),
        ],
        nested_blocks: true,
        char_literals: true,
        declarations: &[
            "fn",
            "struct",
            "enum",
            "trait",
            "mod",
            "type",
            "const",
            "static",
            "let",
            "union",
            "macro_rules!",
        ],
        declaration_modifiers: &["mut", "ref"],
        ..Self::EMPTY
    };

    /// C, C++, C#, Java, and everything else shaped like them.
    pub(crate) const C_LIKE: Self = Self {
        doc_line: &["///"],
        line: &["//"],
        doc_block: &[("/**", "*/")],
        block: &[("/*", "*/")],
        strings: &[StringSyntax::quoted("\"")],
        char_literals: true,
        declarations: &[
            "class",
            "struct",
            "enum",
            "interface",
            "union",
            "namespace",
            "record",
            "typedef",
            "delegate",
        ],
        ..Self::EMPTY
    };

    /// Go, which is shaped like C and declares everything it declares by keyword.
    pub(crate) const GO: Self = Self {
        strings: &[StringSyntax::raw("`", "`"), StringSyntax::quoted("\"")],
        declarations: &["func", "type", "var", "const", "package"],
        ..Self::C_LIKE
    };

    /// Kotlin, whose declarations are its own.
    pub(crate) const KOTLIN: Self = Self {
        declarations: &["fun", "class", "interface", "object", "val", "var", "enum", "typealias", "package"],
        ..Self::C_LIKE
    };

    /// Swift, whose declarations are its own.
    pub(crate) const SWIFT: Self = Self {
        declarations: &[
            "func",
            "class",
            "struct",
            "enum",
            "protocol",
            "extension",
            "typealias",
            "let",
            "var",
            "actor",
        ],
        ..Self::C_LIKE
    };

    /// Protocol Buffers, whose declarations name the wire format everything else is generated from.
    pub(crate) const PROTOBUF: Self = Self {
        declarations: &["message", "service", "enum", "rpc", "oneof", "package"],
        ..Self::C_LIKE
    };

    /// PHP, which is shaped like C but also accepts the shell's `#` for a line comment.
    pub(crate) const PHP: Self = Self {
        doc_line: &["///"],
        line: &["//", "#"],
        doc_block: &[("/**", "*/")],
        block: &[("/*", "*/")],
        strings: &[StringSyntax::quoted("\""), StringSyntax::quoted("'")],
        declarations: &["function", "class", "interface", "trait", "enum", "const", "namespace"],
        ..Self::EMPTY
    };

    /// JavaScript and TypeScript, which add template literals.
    pub(crate) const JAVASCRIPT: Self = Self {
        doc_line: &["///"],
        line: &["//"],
        doc_block: &[("/**", "*/")],
        block: &[("/*", "*/")],
        strings: &[
            StringSyntax::block("`", false),
            StringSyntax::quoted("\""),
            StringSyntax::quoted("'"),
        ],
        declarations: &["function", "class", "const", "let", "var", "interface", "type", "enum", "namespace"],
        ..Self::EMPTY
    };

    /// Python, whose triple-quoted strings are where its documentation lives.
    pub(crate) const PYTHON: Self = Self {
        line: &["#"],
        strings: &[
            // Longest first, or `"""` opens an empty `""` literal followed by a stray quote.
            StringSyntax::block("\"\"\"", true),
            StringSyntax::block("'''", true),
            StringSyntax::quoted("\""),
            StringSyntax::quoted("'"),
        ],
        declarations: &["def", "class"],
        ..Self::EMPTY
    };

    /// Shell, YAML, TOML, and the rest of the `#` family.
    pub(crate) const HASH: Self = Self {
        line: &["#"],
        strings: &[StringSyntax::quoted("\""), StringSyntax::quoted("'")],
        ..Self::EMPTY
    };

    /// Ruby, which is shaped like the rest of the `#` family and declares by keyword.
    pub(crate) const RUBY: Self = Self {
        declarations: &["def", "class", "module"],
        ..Self::HASH
    };

    /// SQL.
    pub(crate) const SQL: Self = Self {
        line: &["--"],
        block: &[("/*", "*/")],
        strings: &[StringSyntax::quoted("'")],
        ..Self::EMPTY
    };

    /// Lua, whose `LDoc` convention opens a documentation comment with `---` and continues it
    /// with plain `--`.
    pub(crate) const LUA: Self = Self {
        doc_line: &["---"],
        line: &["--"],
        mixed_comment_runs: true,
        block: &[("--[[", "]]")],
        strings: &[StringSyntax::quoted("\""), StringSyntax::quoted("'")],
        declarations: &["function", "local"],
        ..Self::EMPTY
    };

    /// HTML and XML, which have comments and no literals worth checking.
    pub(crate) const MARKUP: Self = Self {
        block: &[("<!--", "-->")],
        ..Self::EMPTY
    };

    /// CSS, whose only comment is the block form.
    pub(crate) const CSS: Self = Self {
        block: &[("/*", "*/")],
        ..Self::EMPTY
    };

    /// SCSS, which adds the line comment CSS does not have.
    ///
    /// Separate from [`Syntax::CSS`] rather than folded into it, because `//` is not a comment in
    /// plain CSS: a stylesheet importing `url(https://example.com/x.css)` would have the rest of
    /// the line read as prose and its domain name reported as a misspelling.
    pub(crate) const SCSS: Self = Self {
        doc_line: &["///"],
        line: &["//"],
        block: &[("/*", "*/")],
        ..Self::EMPTY
    };

    /// Zig, which has line comments and no block form at all.
    ///
    /// Zig deliberately has no block comment, so `/*` is nothing to it and must not be listed: a
    /// table that listed one would swallow everything after a `/*` written inside a comment.
    pub(crate) const ZIG: Self = Self {
        doc_line: &["///", "//!"],
        line: &["//"],
        strings: &[StringSyntax::quoted("\"")],
        declarations: &["fn", "const", "var"],
        ..Self::EMPTY
    };

    /// Nix, whose `''...''` literal is the one that spans lines.
    pub(crate) const NIX: Self = Self {
        line: &["#"],
        block: &[("/*", "*/")],
        // Longest first, or `''` opens two empty single-quoted literals.
        strings: &[StringSyntax::raw("''", "''"), StringSyntax::quoted("\"")],
        ..Self::EMPTY
    };

    /// Dart, whose block comments nest and whose triple quotes span lines.
    pub(crate) const DART: Self = Self {
        doc_line: &["///"],
        line: &["//"],
        doc_block: &[("/**", "*/")],
        block: &[("/*", "*/")],
        strings: &[
            StringSyntax::block("\"\"\"", false),
            StringSyntax::block("'''", false),
            StringSyntax::quoted("\""),
            StringSyntax::quoted("'"),
        ],
        nested_blocks: true,
        declarations: &["class", "enum", "mixin", "extension", "typedef", "var", "final", "const"],
        ..Self::EMPTY
    };

    /// Scala, whose block comments nest and whose `"""` literal spans lines.
    pub(crate) const SCALA: Self = Self {
        doc_line: &["///"],
        line: &["//"],
        doc_block: &[("/**", "*/")],
        block: &[("/*", "*/")],
        strings: &[StringSyntax::block("\"\"\"", false), StringSyntax::quoted("\"")],
        nested_blocks: true,
        declarations: &["def", "val", "var", "class", "object", "trait", "type", "package"],
        ..Self::EMPTY
    };

    /// Haskell, with Haddock's `-- |` and `{-| -}` and nested `{- -}` blocks.
    pub(crate) const HASKELL: Self = Self {
        doc_line: &["-- |", "-- ^"],
        line: &["--"],
        doc_block: &[("{-|", "-}"), ("{- |", "-}")],
        block: &[("{-", "-}")],
        strings: &[StringSyntax::quoted("\"")],
        nested_blocks: true,
        declarations: &["data", "newtype", "type", "class", "instance", "module"],
        ..Self::EMPTY
    };

    /// Elixir, whose `@doc """..."""` attribute is where its documentation lives.
    pub(crate) const ELIXIR: Self = Self {
        line: &["#"],
        strings: &[
            StringSyntax::block("\"\"\"", true),
            StringSyntax::block("'''", true),
            StringSyntax::quoted("\""),
            StringSyntax::quoted("'"),
        ],
        declarations: &["defmodule", "defmacrop", "defmacro", "defstruct", "defp", "def"],
        ..Self::EMPTY
    };

    /// Perl, whose documentation is POD: a block opened by a `=` command and closed by `=cut`.
    ///
    /// Only the commands that open prose are listed. `=cut` closes whichever one opened, so the
    /// pairs all share it.
    pub(crate) const PERL: Self = Self {
        line: &["#"],
        doc_block: &[
            ("=pod", "=cut"),
            ("=head1", "=cut"),
            ("=head2", "=cut"),
            ("=over", "=cut"),
            ("=item", "=cut"),
            ("=begin", "=cut"),
        ],
        strings: &[StringSyntax::quoted("\""), StringSyntax::quoted("'")],
        declarations: &["sub", "package"],
        ..Self::EMPTY
    };

    /// R, whose `roxygen2` convention writes documentation as `#'`.
    pub(crate) const R: Self = Self {
        doc_line: &["#'"],
        line: &["#"],
        strings: &[StringSyntax::quoted("\""), StringSyntax::quoted("'")],
        ..Self::EMPTY
    };

    /// Vim script, whose comment marker is a double quote.
    ///
    /// That is also its string delimiter, and the two cannot be told apart without parsing. The
    /// comment reading is the one that finds prose, and the cost of being wrong — a string read as
    /// a comment — is that some strings get checked. The other way round loses every comment in
    /// the file, so no double-quoted string form is listed here.
    ///
    /// Vim9's `#` comment is deliberately *not* listed: `#` separates the parts of an autoload
    /// name, so `call foo#bar()` would have `bar()` read as prose and reported.
    pub(crate) const VIM: Self = Self {
        line: &["\""],
        strings: &[StringSyntax::quoted("'")],
        ..Self::EMPTY
    };

    /// GraphQL, whose `"""` block is a schema description.
    pub(crate) const GRAPHQL: Self = Self {
        line: &["#"],
        strings: &[StringSyntax::block("\"\"\"", true), StringSyntax::quoted("\"")],
        declarations: &["type", "interface", "enum", "input", "scalar", "union", "fragment", "directive"],
        ..Self::EMPTY
    };

    /// A file that is prose from beginning to end.
    pub(crate) const PROSE: Self = Self {
        prose: true,
        ..Self::EMPTY
    };

    /// Markdown, which is prose with code embedded in it.
    pub(crate) const MARKDOWN: Self = Self {
        prose: true,
        markdown: true,
        ..Self::EMPTY
    };
}

#[cfg(test)]
mod tests {
    use super::{StringSyntax, Syntax};

    #[test]
    fn a_quoted_string_does_not_span_lines() {
        let syntax = StringSyntax::quoted("\"");

        assert!(!syntax.multiline);
        assert_eq!(syntax.escape, Some('\\'));
        assert!(!syntax.documentation);
    }

    #[test]
    fn a_prefixed_string_is_closed_by_a_bare_delimiter() {
        // Rust's `b"..."` opens with two characters and closes with one, so the two ends of the
        // form cannot be the same string.
        let syntax = StringSyntax::prefixed("b\"", "\"");

        assert_eq!(syntax.open, "b\"");
        assert_eq!(syntax.close, "\"");
        assert_eq!(syntax.escape, Some('\\'));
        assert!(!syntax.documentation);
    }

    #[test]
    fn a_raw_string_has_no_escape_character() {
        // A raw literal ends at its closing delimiter and nowhere else, so a trailing backslash
        // must not be allowed to quote it away.
        let syntax = StringSyntax::raw("r#\"", "\"#");

        assert_eq!(syntax.open, "r#\"");
        assert_eq!(syntax.close, "\"#");
        assert_eq!(syntax.escape, None);
        assert!(syntax.multiline);
    }

    #[test]
    fn a_block_string_spans_lines() {
        assert!(StringSyntax::block("\"\"\"", true).multiline);
    }

    #[test]
    fn doc_markers_are_listed_before_the_ordinary_ones_they_extend() {
        // The scanner tries `doc_line` first, so `///` must not be reachable as `//` plus text.
        for marker in Syntax::RUST.line {
            assert!(
                Syntax::RUST.doc_line.iter().all(|doc| doc.len() > marker.len()),
                "the doc marker must be the longer of the two, or it can never match"
            );
        }
    }

    #[test]
    fn python_tries_triple_quotes_before_single_ones() {
        let first = Syntax::PYTHON.strings.first().expect("python has string forms");

        assert_eq!(first.open, "\"\"\"");
    }

    #[test]
    fn nesting_is_a_per_language_decision_rather_than_a_global_one() {
        assert_ne!(Syntax::RUST.nested_blocks, Syntax::C_LIKE.nested_blocks);
    }

    #[test]
    fn prose_syntax_has_nothing_to_skip() {
        assert_eq!(Syntax::PROSE.line.len(), 0);
        assert_eq!(Syntax::PROSE.strings.len(), 0);
        assert_eq!(Syntax::PROSE.block.len(), 0);
    }
}
