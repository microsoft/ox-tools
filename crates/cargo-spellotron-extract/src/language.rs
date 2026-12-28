// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{self, Display, Formatter};
use std::path::Path;

use crate::syntax::Syntax;

/// A language whose comments and literals this crate knows how to find.
///
/// Adding one is a table entry in [`Language::ALL`] and a syntax description; the scanner does not
/// change. That is the whole design: a spell checker that supports one language well is a spell
/// checker nobody can adopt, because nobody has a repository with one language in it.
///
/// The variants share the lookup and naming behavior demonstrated here.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_extract::Language;
///
/// let language = Language::from_extension("RS").expect("known extension");
///
/// assert_eq!(language, Language::Rust);
/// assert_eq!(language.name(), "rust");
/// assert_eq!(language.to_string(), "rust");
/// assert!(
///     Language::ALL
///         .iter()
///         .any(|&(candidate, _)| candidate == language)
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Language {
    /// C
    C,
    /// C++
    Cpp,
    /// C#
    CSharp,
    /// CSS
    Css,
    /// Dart
    Dart,
    /// Dockerfile
    Dockerfile,
    /// Elixir
    Elixir,
    /// Go
    Go,
    /// GraphQL
    GraphQL,
    /// Haskell
    Haskell,
    /// HTML
    Html,
    /// Java
    Java,
    /// JavaScript
    JavaScript,
    /// JSON with comments
    Json,
    /// Kotlin
    Kotlin,
    /// Lua
    Lua,
    /// Makefile
    Makefile,
    /// Markdown
    Markdown,
    /// Nix
    Nix,
    /// Perl
    Perl,
    /// PHP
    Php,
    /// Plain text
    PlainText,
    /// Protocol Buffers
    Protobuf,
    /// Python
    Python,
    /// R
    R,
    /// Ruby
    Ruby,
    /// Rust
    Rust,
    /// Scala
    Scala,
    /// Sass, in its SCSS syntax
    Scss,
    /// Shell
    Shell,
    /// SQL
    Sql,
    /// Swift
    Swift,
    /// TOML
    Toml,
    /// TypeScript
    TypeScript,
    /// Vim script
    Vim,
    /// XML
    Xml,
    /// YAML
    Yaml,
    /// Zig
    Zig,
}

impl Language {
    /// Every language, with the file extensions it is recognized by.
    ///
    /// One table, so that `spellotron syntaxes` and the extension lookup can never disagree about
    /// what is supported — a documentation drift that would otherwise be discovered by a user
    /// wondering why their files were skipped.
    ///
    /// See the [`Language`] example for lookup and iteration.
    pub const ALL: &'static [(Self, &'static [&'static str])] = &[
        (Self::C, &["c", "h"]),
        (Self::Cpp, &["cc", "cpp", "cxx", "hh", "hpp", "hxx"]),
        (Self::CSharp, &["cs"]),
        (Self::Css, &["css"]),
        (Self::Dart, &["dart"]),
        (Self::Dockerfile, &["dockerfile"]),
        (Self::Elixir, &["ex", "exs", "heex"]),
        (Self::Go, &["go"]),
        (Self::GraphQL, &["gql", "graphql", "graphqls"]),
        (Self::Haskell, &["hs"]),
        (Self::Html, &["htm", "html"]),
        (Self::Java, &["java"]),
        (Self::JavaScript, &["cjs", "js", "jsx", "mjs"]),
        (Self::Json, &["json", "jsonc"]),
        (Self::Kotlin, &["kt", "kts"]),
        (Self::Lua, &["lua"]),
        (Self::Makefile, &["mk"]),
        (Self::Markdown, &["markdown", "md"]),
        (Self::Nix, &["nix"]),
        (Self::Perl, &["pl", "pm", "pod"]),
        (Self::Php, &["php"]),
        (Self::PlainText, &["text", "txt"]),
        (Self::Protobuf, &["proto"]),
        (Self::Python, &["py", "pyi"]),
        (Self::R, &["r"]),
        (Self::Ruby, &["rb"]),
        (Self::Rust, &["rs"]),
        (Self::Scala, &["sbt", "sc", "scala"]),
        (Self::Scss, &["scss"]),
        (Self::Shell, &["bash", "sh", "zsh"]),
        (Self::Sql, &["sql"]),
        (Self::Swift, &["swift"]),
        (Self::Toml, &["toml"]),
        (Self::TypeScript, &["mts", "ts", "tsx"]),
        (Self::Vim, &["vim", "vimrc"]),
        (Self::Xml, &["xml", "xsd"]),
        (Self::Yaml, &["yaml", "yml"]),
        (Self::Zig, &["zig", "zon"]),
    ];

    /// The language a file extension names, if it is one this crate knows.
    ///
    /// The comparison is case insensitive, because `README.MD` and `Main.RS` exist and a file
    /// skipped for its capitalization is a file skipped silently.
    ///
    /// See the [`Language`] example for extension lookup.
    #[must_use]
    pub fn from_extension(extension: &str) -> Option<Self> {
        let extension = extension.to_ascii_lowercase();

        Self::ALL
            .iter()
            .find(|&&(_, extensions)| extensions.contains(&extension.as_str()))
            .map(|&(language, _)| language)
    }

    /// Returns the language a path names, if it is one this crate knows.
    ///
    /// Well-known file names and extensions are recognized only when the relevant path component
    /// is valid UTF-8. A non-UTF-8 stem does not prevent recognition of a valid UTF-8 extension.
    ///
    /// # Examples
    ///
    /// Both owned and borrowed paths are accepted:
    ///
    /// ```
    /// use std::path::{Path, PathBuf};
    ///
    /// use cargo_spellotron_extract::Language;
    ///
    /// let owned = PathBuf::from("src/lib.rs");
    /// assert_eq!(Language::from_path(owned), Some(Language::Rust));
    ///
    /// let borrowed = Path::new("README.md");
    /// assert_eq!(Language::from_path(borrowed), Some(Language::Markdown));
    /// ```
    #[must_use]
    pub fn from_path(path: impl AsRef<Path>) -> Option<Self> {
        Self::from_path_ref(path.as_ref())
    }

    fn from_path_ref(path: &Path) -> Option<Self> {
        // Extensionless files with well-known names are worth recognizing: a repository's
        // `Dockerfile` and `Makefile` carry as many comments as its source does.
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && let Some(language) = Self::from_file_name(name)
        {
            return Some(language);
        }

        path.extension().and_then(|e| e.to_str()).and_then(Self::from_extension)
    }

    /// The language a bare file name names, for the files that carry no extension.
    ///
    /// Matched case sensitively apart from the spellings that are genuinely in use: `makefile` and
    /// `GNUmakefile` are both ordinary, whereas folding the case of every name would claim a
    /// `dockerfile` directory or a `readme` and check it as shell.
    fn from_file_name(name: &str) -> Option<Self> {
        match name {
            "Dockerfile" | "Containerfile" => Some(Self::Dockerfile),
            "Makefile" | "makefile" | "GNUmakefile" => Some(Self::Makefile),
            "Justfile" | "justfile" | ".gitignore" | ".dockerignore" | ".gitattributes" => Some(Self::Shell),
            _ => None,
        }
    }

    /// A stable lowercase name, as used in configuration and on the command line.
    ///
    /// See the [`Language`] example for the stable name and its [`Display`] representation.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::CSharp => "csharp",
            Self::Css => "css",
            Self::Dart => "dart",
            Self::Dockerfile => "dockerfile",
            Self::Elixir => "elixir",
            Self::Go => "go",
            Self::GraphQL => "graphql",
            Self::Haskell => "haskell",
            Self::Html => "html",
            Self::Java => "java",
            Self::JavaScript => "javascript",
            Self::Json => "json",
            Self::Kotlin => "kotlin",
            Self::Lua => "lua",
            Self::Makefile => "makefile",
            Self::Markdown => "markdown",
            Self::Nix => "nix",
            Self::Perl => "perl",
            Self::Php => "php",
            Self::PlainText => "text",
            Self::Protobuf => "protobuf",
            Self::Python => "python",
            Self::R => "r",
            Self::Ruby => "ruby",
            Self::Rust => "rust",
            Self::Scala => "scala",
            Self::Scss => "scss",
            Self::Shell => "shell",
            Self::Sql => "sql",
            Self::Swift => "swift",
            Self::Toml => "toml",
            Self::TypeScript => "typescript",
            Self::Vim => "vim",
            Self::Xml => "xml",
            Self::Yaml => "yaml",
            Self::Zig => "zig",
        }
    }

    /// Wraps `body` as a line a file of this language can hold without becoming invalid, or
    /// `None` when the language has no way to carry inert text.
    ///
    /// This is what lets an editor integration write a `spellotron:ignore-file` directive into a
    /// document as a comment rather than as bare text that would break the file it is trying to
    /// quiet. A line comment is preferred, a block comment is used where that is the only comment
    /// form, and a prose format takes the text as it is. Markdown, whose comments are HTML, is
    /// wrapped the way HTML is even though its ordinary content is prose.
    ///
    /// # Example
    ///
    /// ```
    /// use cargo_spellotron_extract::Language;
    ///
    /// assert_eq!(
    ///     Language::Rust.line_directive("spellotron:ignore-file"),
    ///     Some(String::from("// spellotron:ignore-file")),
    /// );
    /// assert_eq!(
    ///     Language::Html.line_directive("spellotron:ignore-file foo"),
    ///     Some(String::from("<!-- spellotron:ignore-file foo -->")),
    /// );
    /// assert_eq!(
    ///     Language::PlainText.line_directive("spellotron:ignore-file"),
    ///     Some(String::from("spellotron:ignore-file")),
    /// );
    /// ```
    #[must_use]
    pub fn line_directive(self, body: &str) -> Option<String> {
        let syntax = self.syntax();

        if let Some(marker) = syntax.line.first() {
            return Some(format!("{marker} {body}"));
        }

        if let Some((open, close)) =
            // #[gamma::skip(iter.first_to_last, tag = "equivalent", reason = "Every currently supported Language syntax has at most one ordinary block-comment pair. first() and last() select the same pair (or both None); documentation-block alternatives are not read here.")]
            syntax.block.first()
        {
            return Some(format!("{open} {body} {close}"));
        }

        if
        // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "For every currently supported Language, either an ordinary line/block marker returns above, or the syntax is Markdown/PlainText with prose=true. Thus the prose condition is necessarily true when reached, and the final None return is unreachable.")]
        syntax.prose {
            // Markdown has no comment marker of its own, but it is HTML underneath, and an HTML
            // comment is invisible where the ordinary prose of a plain-text file would show.
            return Some(if syntax.markdown {
                format!("<!-- {body} -->")
            } else {
                body.to_owned()
            });
        }

        // #[gamma::skip(option.none_to_some, tag = "equivalent", reason = "For every currently supported Language, either an ordinary line/block marker returns above, or the syntax is Markdown/PlainText with prose=true. Thus the prose condition is necessarily true when reached, and the final None return is unreachable.")]
        None
    }

    /// How this language writes comments and literals.
    pub(crate) const fn syntax(self) -> &'static Syntax {
        match self {
            Self::Rust => &Syntax::RUST,
            Self::C | Self::Cpp | Self::CSharp | Self::Java | Self::Json => &Syntax::C_LIKE,
            Self::Go => &Syntax::GO,
            Self::Kotlin => &Syntax::KOTLIN,
            Self::Swift => &Syntax::SWIFT,
            Self::Protobuf => &Syntax::PROTOBUF,
            Self::Php => &Syntax::PHP,
            Self::JavaScript | Self::TypeScript => &Syntax::JAVASCRIPT,
            Self::Python => &Syntax::PYTHON,
            Self::Dockerfile | Self::Makefile | Self::Shell | Self::Toml | Self::Yaml => &Syntax::HASH,
            Self::Ruby => &Syntax::RUBY,
            Self::Sql => &Syntax::SQL,
            Self::Lua => &Syntax::LUA,
            Self::Html | Self::Xml => &Syntax::MARKUP,
            Self::Css => &Syntax::CSS,
            Self::Scss => &Syntax::SCSS,
            Self::Markdown => &Syntax::MARKDOWN,
            Self::Dart => &Syntax::DART,
            Self::Elixir => &Syntax::ELIXIR,
            Self::GraphQL => &Syntax::GRAPHQL,
            Self::Haskell => &Syntax::HASKELL,
            Self::Nix => &Syntax::NIX,
            Self::Perl => &Syntax::PERL,
            Self::R => &Syntax::R,
            Self::Scala => &Syntax::SCALA,
            Self::Vim => &Syntax::VIM,
            Self::Zig => &Syntax::ZIG,
            Self::PlainText => &Syntax::PROSE,
        }
    }
}

impl Display for Language {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::Language;

    #[test]
    fn every_language_describes_some_text_worth_checking() {
        // A language may claim an extension only if the syntax it maps to says where that
        // language keeps its prose. Without this, a file is walked, read, and reported clean
        // because nothing in it was ever looked at — the one failure a spell checker must not
        // have, because it is invisible.
        for &(language, extensions) in Language::ALL {
            let syntax = language.syntax();

            // Each place prose can live is looked at in turn rather than in one short-circuiting
            // chain, so that a table entry describing only string literals is still accepted.
            let places = [
                syntax.prose,
                !syntax.doc_line.is_empty(),
                !syntax.line.is_empty(),
                !syntax.doc_block.is_empty(),
                !syntax.block.is_empty(),
                !syntax.strings.is_empty(),
            ];

            assert!(
                places.contains(&true),
                "{language} claims {extensions:?} but its syntax describes nothing to check"
            );
        }
    }

    #[test]
    fn every_language_has_something_to_scan_for() {
        for &(language, _) in Language::ALL {
            let syntax = language.syntax();
            let rules = [
                syntax.prose,
                !syntax.line.is_empty(),
                !syntax.doc_line.is_empty(),
                !syntax.block.is_empty(),
                !syntax.doc_block.is_empty(),
            ];

            assert!(rules.contains(&true), "{language} would silently yield nothing");
        }
    }

    #[test]
    fn a_line_comment_language_wraps_a_directive_with_its_marker() {
        assert_eq!(
            Language::Python.line_directive("spellotron:ignore-file word"),
            Some(String::from("# spellotron:ignore-file word"))
        );
    }

    #[test]
    fn a_block_only_language_wraps_a_directive_in_the_block_form() {
        // CSS has no line comment, so the directive has to be a block comment or nothing.
        assert_eq!(
            Language::Css.line_directive("spellotron:ignore-file"),
            Some(String::from("/* spellotron:ignore-file */"))
        );
    }

    #[test]
    fn markdown_hides_a_directive_in_an_html_comment_and_plain_text_shows_it() {
        assert_eq!(
            Language::Markdown.line_directive("spellotron:ignore-file"),
            Some(String::from("<!-- spellotron:ignore-file -->"))
        );
        assert_eq!(
            Language::PlainText.line_directive("spellotron:ignore-file"),
            Some(String::from("spellotron:ignore-file"))
        );
    }

    #[test]
    fn every_known_language_can_carry_an_inert_directive() {
        // The editor's file-local suppression depends on this: a language with no way to hold the
        // directive would silently offer no such action, which is a gap worth catching here.
        for &(language, _) in Language::ALL {
            assert!(
                language.line_directive("spellotron:ignore-file").is_some(),
                "{language} cannot carry a directive"
            );
        }
    }
}
