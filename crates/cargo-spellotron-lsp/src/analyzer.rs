// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::error::Error;
use core::fmt::{self, Display, Formatter};
use std::backtrace::Backtrace;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_text::Span;
use serde::{Deserialize, Serialize};

/// A failure to remember a word.
///
/// It records the destination and word without exposing its internal representation, and preserves
/// an underlying storage error when one exists.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::RememberError;
///
/// let error = RememberError::project_unavailable("spellotron");
///
/// assert_eq!(error.word(), "spellotron");
/// assert!(!error.is_everywhere());
/// assert!(error.is_unsupported());
/// ```
#[derive(Debug)]
pub struct RememberError {
    kind: RememberErrorKind,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum RememberErrorKind {
    Unsupported {
        word: String,
        everywhere: bool,
    },
    Failed {
        word: String,
        everywhere: bool,
        source: Box<dyn Error + Send + Sync>,
    },
}

impl RememberError {
    /// Reports that this analyzer has no project word list.
    ///
    /// See the [`RememberError` example](RememberError#example).
    pub fn project_unavailable(word: impl Into<String>) -> Self {
        Self::unsupported(word.into(), false)
    }

    /// Reports that this analyzer has no personal word list.
    ///
    /// See the [`RememberError` example](RememberError#example).
    pub fn user_unavailable(word: impl Into<String>) -> Self {
        Self::unsupported(word.into(), true)
    }

    /// Wraps a project word-list failure and preserves its source.
    ///
    /// See the [`RememberError` example](RememberError#example).
    pub fn project(word: impl Into<String>, source: impl Error + Send + Sync + 'static) -> Self {
        Self::failed(word.into(), false, source)
    }

    /// Wraps a personal word-list failure and preserves its source.
    ///
    /// See the [`RememberError` example](RememberError#example).
    pub fn user(word: impl Into<String>, source: impl Error + Send + Sync + 'static) -> Self {
        Self::failed(word.into(), true, source)
    }

    fn unsupported(word: String, everywhere: bool) -> Self {
        Self {
            kind: RememberErrorKind::Unsupported { word, everywhere },
            backtrace: Backtrace::capture(),
        }
    }

    fn failed(word: String, everywhere: bool, source: impl Error + Send + Sync + 'static) -> Self {
        Self {
            kind: RememberErrorKind::Failed {
                word,
                everywhere,
                source: Box::new(source),
            },
            backtrace: Backtrace::capture(),
        }
    }

    /// The word that could not be recorded.
    ///
    /// See the [`RememberError` example](RememberError#example).
    #[must_use]
    pub fn word(&self) -> &str {
        match &self.kind {
            RememberErrorKind::Unsupported { word, .. } | RememberErrorKind::Failed { word, .. } => word,
        }
    }

    /// Whether the requested destination was the user's personal list.
    ///
    /// See the [`RememberError` example](RememberError#example).
    #[must_use]
    pub const fn is_everywhere(&self) -> bool {
        match &self.kind {
            RememberErrorKind::Unsupported { everywhere, .. } | RememberErrorKind::Failed { everywhere, .. } => *everywhere,
        }
    }

    /// Whether the analyzer does not support this destination.
    ///
    /// See the [`RememberError` example](RememberError#example).
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(&self.kind, RememberErrorKind::Unsupported { .. })
    }

    /// The backtrace captured when remembering failed.
    ///
    /// See the [`RememberError` example](RememberError#example).
    pub const fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl Display for RememberError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let destination = if self.is_everywhere() {
            "the user's personal word list"
        } else {
            "the project word list"
        };

        match &self.kind {
            RememberErrorKind::Unsupported { .. } => {
                write!(f, "this analyzer has no {destination} for `{}`", self.word())
            }
            RememberErrorKind::Failed { source, .. } => {
                write!(f, "could not record `{}` in {destination}: {source}", self.word())
            }
        }
    }
}

impl Error for RememberError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            RememberErrorKind::Unsupported { .. } => None,
            RememberErrorKind::Failed { source, .. } => Some(source.as_ref()),
        }
    }
}

/// Why an issue was reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueKind {
    /// A word absent from the configured dictionary.
    #[default]
    Spelling,
    /// A known word written with the wrong capitalization.
    Capitalization,
    /// A word with a project-configured replacement.
    #[serde(rename = "replace")]
    Replacement,
    /// A known misspelling with a corpus-backed correction.
    #[serde(rename = "typo")]
    Correction,
    /// A word the project forbids outright, with no replacement.
    Forbidden,
    /// A link whose target file is missing.
    Link,
    /// A link whose target anchor is missing.
    Anchor,
    /// The minority of two spellings used by the project.
    Variant,
}

impl IssueKind {
    /// The stable diagnostic code and display name for this kind.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Spelling => "spelling",
            Self::Capitalization => "capitalization",
            Self::Replacement => "replace",
            Self::Correction => "typo",
            Self::Forbidden => "forbidden",
            Self::Link => "link",
            Self::Anchor => "anchor",
            Self::Variant => "variant",
        }
    }
}

impl Display for IssueKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How urgently an issue should be presented by the editor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueSeverity {
    /// Ordinary informational feedback.
    #[default]
    Ordinary,
}

impl IssueSeverity {
    /// The stable display name for this severity.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ordinary => "ordinary",
        }
    }
}

impl Display for IssueSeverity {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One thing worth telling the editor about.
///
/// Deliberately smaller than a protocol diagnostic: the analyzer says what it found, and this
/// crate decides how it is shown. That keeps the checking side free of protocol vocabulary and
/// lets it be tested without one.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::{Issue, IssueKind, IssueSeverity};
/// use cargo_spellotron_text::Span;
///
/// let issue = Issue {
///     word: "mispelled".to_owned(),
///     span: Span::new(3, 12),
///     kind: IssueKind::Spelling,
///     suggestions: vec!["misspelled".to_owned()],
///     expected: None,
///     note: None,
///     severity: IssueSeverity::Ordinary,
/// };
///
/// assert_eq!(issue.word, "mispelled");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// The word as it appears in the document; see the [`Issue` example](Issue#example).
    pub word: String,

    /// Where it appears in bytes; see the [`Issue` example](Issue#example).
    pub span: Span,

    /// Why the word was reported, which is what the server words the diagnostic from. A configured
    /// word, a wrong capitalization, and a dictionary miss are three different mistakes, and the
    /// reader is owed the right one.
    ///
    /// See the [`Issue` example](Issue#example).
    pub kind: IssueKind,

    /// What to write instead, best first; see the [`Issue` example](Issue#example).
    pub suggestions: Vec<String>,

    /// The form the word should have had, when the checker knows one: the right capitalization, a
    /// replacement, or the single correction a known misspelling has.
    ///
    /// See the [`Issue` example](Issue#example).
    pub expected: Option<String>,

    /// The sentence explaining a finding the reader cannot judge from the word alone.
    ///
    /// A misspelling explains itself; a dependency name that is one keystroke from a famous one
    /// does not, and the reason it is worth looking at is the whole of the note.
    ///
    /// See the [`Issue` example](Issue#example).
    pub note: Option<String>,

    /// How loudly the finding asks to be looked at; see the [`Issue` example](Issue#example).
    pub severity: IssueSeverity,
}

/// Text an analyzer offers to insert into a file, for the editor to preview and apply.
///
/// The offset is a byte position into the file's current text; the server turns it into the
/// protocol's line and column. Keeping it a byte offset rather than a position is what leaves
/// every protocol type on the server's side of the boundary.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::Insertion;
///
/// let insertion = Insertion {
///     at: 0,
///     text: String::from("// spellotron:ignore-file\n"),
/// };
///
/// assert_eq!(insertion.at, 0);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insertion {
    /// The byte offset in the file's current text where `text` begins.
    pub at: usize,

    /// The text to insert.
    pub text: String,
}

/// A change to a configuration file that withdraws a document from checking.
///
/// Offered when a document's format has no comment a `spellotron:ignore-file` directive could hide
/// in, so the exclusion cannot be written into the document itself. The analyzer has already read
/// the configuration, added the exclusion, and confirmed the result still parses; it hands back
/// the file, the text it currently holds, and the text it should hold, and the server turns the
/// two into the edit the editor previews.
///
/// # Example
///
/// ```
/// use camino::Utf8PathBuf;
/// use cargo_spellotron_lsp::ConfigExclusion;
///
/// let exclusion = ConfigExclusion {
///     path: Utf8PathBuf::from("spellotron.toml"),
///     source: String::from("[files]\nexclude = []\n"),
///     contents: String::from("[files]\nexclude = [\"src/x.bin\"]\n"),
/// };
///
/// assert_eq!(exclusion.path, "spellotron.toml");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigExclusion {
    /// The configuration file to edit.
    pub path: Utf8PathBuf,

    /// That file's current text, so the server can address the whole of it for replacement.
    pub source: String,

    /// The text the file should hold once the document is excluded.
    pub contents: String,
}

/// An explanation of one checked word, for an editor hover.
///
/// The span is a byte range into the document the hover was requested over; the server turns it
/// into the range the editor highlights. The contents are Markdown, already cleared of any path
/// the document has no business seeing.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::HoverExplanation;
/// use cargo_spellotron_text::Span;
///
/// let explanation = HoverExplanation {
///     span: Span::new(3, 12),
///     contents: String::from("`mispelled` would be reported: nothing knows it"),
/// };
///
/// assert_eq!(explanation.span, Span::new(3, 12));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverExplanation {
    /// The bytes of the word being explained.
    pub span: Span,

    /// The Markdown shown to the user.
    pub contents: String,
}

/// Whatever knows how to check a document.
///
/// The server does not know how a checker is built, which configuration file it came from, or
/// where its dictionary lives. That belongs to the tool, and putting it behind this trait is what
/// keeps this crate free of a dependency on the tool — and lets the server be tested against an
/// analyzer that returns whatever a test needs.
///
/// # Example
///
/// ```
/// use camino::Utf8Path;
/// use cargo_spellotron_lsp::{Analyzer, Issue};
///
/// struct Clean;
///
/// impl Analyzer for Clean {
///     fn analyze(&mut self, _path: &Utf8Path, _source: &str, _out: &mut Vec<Issue>) {}
/// }
///
/// let mut issues = Vec::new();
/// Clean.analyze(Utf8Path::new("src/lib.rs"), "fn main() {}", &mut issues);
/// assert!(issues.is_empty());
/// ```
pub trait Analyzer: Send {
    /// Checks `source`, which is the current contents of `path`.
    ///
    /// The path is given because the language, the configuration, and the word lists in force all
    /// depend on it. The contents are given separately because the file on disk is not what the
    /// editor is showing.
    ///
    /// See the [`Analyzer` example](Analyzer#example).
    fn analyze(&mut self, path: &Utf8Path, source: &str, out: &mut Vec<Issue>);

    /// Adds a word to the user's personal word list, if that is something this analyzer can do.
    ///
    /// Returning `Err` is how an analyzer declines; the server turns that into a message rather
    /// than a failure, because a user who asks to remember a word and is met with a crashed
    /// language server will not ask twice.
    ///
    /// # Errors
    ///
    /// Returns [`RememberError`] if the word cannot be recorded.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, Issue};
    ///
    /// struct ReadOnly;
    ///
    /// impl Analyzer for ReadOnly {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// let error = ReadOnly
    ///     .remember("spellotron")
    ///     .expect_err("the default refuses");
    /// assert_eq!(error.word(), "spellotron");
    /// ```
    fn remember(&mut self, word: &str) -> Result<(), RememberError> {
        Err(RememberError::project_unavailable(word))
    }

    /// Adds a word to the user's own word list, which applies in every project they open.
    ///
    /// Separate from [`Analyzer::remember`] because the two answer different questions. A word
    /// this project uses belongs in the project's list, where a reviewer can see it and where
    /// everyone working on the project gets it; a word only this user writes — their name, their
    /// employer's product — belongs to them, and putting it in the project's list makes everyone
    /// else's checker accept it for no reason they can see.
    ///
    /// # Errors
    ///
    /// Returns [`RememberError`] if the word cannot be recorded.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, Issue};
    ///
    /// struct ReadOnly;
    ///
    /// impl Analyzer for ReadOnly {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// let error = ReadOnly
    ///     .remember_everywhere("spellotron")
    ///     .expect_err("the default refuses");
    /// assert!(error.is_everywhere());
    /// ```
    fn remember_everywhere(&mut self, word: &str) -> Result<(), RememberError> {
        Err(RememberError::user_unavailable(word))
    }

    /// Reloads configuration and checker state after the editor reports a watched-file change.
    ///
    /// Implementations must leave their previous state usable when rebuilding fails. The default
    /// has no external state to reload.
    ///
    /// # Errors
    ///
    /// Returns a message suitable for showing to the user when the new configuration cannot be
    /// loaded.
    fn reload(&mut self, _paths: &[Utf8PathBuf]) -> Result<(), String> {
        Ok(())
    }

    /// A problem the user needs to know about, taken so that it is shown once.
    ///
    /// An analyzer that cannot check anything — because the dictionary it was told to use is not
    /// there — must say so, or the user is left with a language server that reports nothing and
    /// gives no reason, which they will reasonably read as the extension being broken. Taking
    /// rather than reading is what keeps it to one message instead of one per keystroke.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, Issue};
    ///
    /// struct Ready;
    ///
    /// impl Analyzer for Ready {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// assert_eq!(Ready.take_notice(), None);
    /// ```
    fn take_notice(&mut self) -> Option<String> {
        None
    }

    /// A directive that quiets `word` — or, with `word` `None`, the whole document — written so
    /// that a file of this document's format stays valid, or `None` when none can be.
    ///
    /// This is the file-local acceptance the editor offers as a first choice: narrower than a word
    /// list and deleted with the line it sits on. `None` is how an analyzer says it has no safe
    /// way to write the directive into this document — a format with no comment, say — so that the
    /// server can fall back to [`Analyzer::exclude_via_config`] rather than corrupt the file. The
    /// default has no notion of a document's format and so offers nothing.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, Issue};
    ///
    /// struct Plain;
    ///
    /// impl Analyzer for Plain {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// assert!(
    ///     Plain
    ///         .ignore_directive(Utf8Path::new("a.rs"), "text", Some("word"))
    ///         .is_none()
    /// );
    /// ```
    // #[gamma::skip(parameter.default_shadow, tag = "equivalent", reason = "The default ignore_directive body never reads _word and always returns None. Rebinding this unused parameter to None changes neither its return nor any side effect.")]
    fn ignore_directive(&self, _path: &Utf8Path, _source: &str, _word: Option<&str>) -> Option<Insertion> {
        None
    }

    /// A validated configuration edit that withdraws `path` from checking, for the documents whose
    /// format has nowhere to hide a directive, or `None` when no such edit can be offered.
    ///
    /// Consulted only after [`Analyzer::ignore_directive`] has declined, so that the in-file
    /// directive is always preferred. An analyzer that returns `Some` has already read the
    /// configuration and confirmed the edited file still parses; one that cannot do so safely
    /// returns `None` rather than a broken configuration. The default owns no configuration and so
    /// offers nothing.
    ///
    /// `open` gives the editor's text for a file that is open there, which may hold edits not yet
    /// saved; the configuration has to be read through it, because that buffer is what the edit
    /// will be applied to. The server withholds an edit whose [`ConfigExclusion::source`] differs
    /// from the open buffer.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, Issue};
    ///
    /// struct Plain;
    ///
    /// impl Analyzer for Plain {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// assert!(
    ///     Plain
    ///         .exclude_via_config(Utf8Path::new("a.bin"), &|_| None)
    ///         .is_none()
    /// );
    /// ```
    fn exclude_via_config<'open>(&self, _path: &Utf8Path, _open: &dyn Fn(&Utf8Path) -> Option<&'open str>) -> Option<ConfigExclusion> {
        None
    }

    /// Whether this analyzer can explain a checked word, and so whether hover is worth advertising.
    ///
    /// The server asks this before any document is open, so it cannot be derived from a call to
    /// [`Analyzer::explain`]; an analyzer that overrides `explain` overrides this too. The default
    /// has nothing to explain.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, Issue};
    ///
    /// struct Plain;
    ///
    /// impl Analyzer for Plain {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// assert!(!Plain.supports_hover());
    /// ```
    fn supports_hover(&self) -> bool {
        false
    }

    /// Explains the checked word at byte `offset` in `source`, as a command-line `why` would, or
    /// `None` when no checked word sits there.
    ///
    /// A word in code the checker never reads, or a position between words, has no explanation;
    /// so does every position when [`Analyzer::supports_hover`] is `false`, which is why the
    /// default returns `None`.
    ///
    /// # Example
    ///
    /// ```
    /// use camino::Utf8Path;
    /// use cargo_spellotron_lsp::{Analyzer, Issue};
    ///
    /// struct Plain;
    ///
    /// impl Analyzer for Plain {
    ///     fn analyze(&mut self, _: &Utf8Path, _: &str, _: &mut Vec<Issue>) {}
    /// }
    ///
    /// assert!(Plain.explain(Utf8Path::new("a.rs"), "text", 0).is_none());
    /// ```
    fn explain(&mut self, _path: &Utf8Path, _source: &str, _offset: usize) -> Option<HoverExplanation> {
        None
    }
}

#[cfg(test)]
mod tests {
    use core::error::Error as _;
    use std::io;

    use camino::{Utf8Path, Utf8PathBuf};

    use super::{Analyzer, Issue, RememberError};

    #[derive(Debug)]
    struct NoOp;

    impl Analyzer for NoOp {
        fn analyze(&mut self, _path: &Utf8Path, _source: &str, _out: &mut Vec<Issue>) {}
    }

    #[test]
    fn an_unsupported_remember_error_names_the_missing_list_without_a_cause() {
        let project_error = RememberError::project_unavailable("spellotron");
        assert_eq!(
            project_error.to_string(),
            "this analyzer has no the project word list for `spellotron`"
        );
        assert!(project_error.source().is_none());
        let _ = project_error.backtrace();

        let user_error = RememberError::user_unavailable("spellotron");
        assert_eq!(
            user_error.to_string(),
            "this analyzer has no the user's personal word list for `spellotron`"
        );
        assert!(user_error.source().is_none());
        let _ = user_error.backtrace();
    }

    #[test]
    fn a_failed_remember_error_carries_its_cause_in_the_message_and_the_source() {
        let project_error = RememberError::project("spellotron", io::Error::other("disk full"));
        assert_eq!(
            project_error.to_string(),
            "could not record `spellotron` in the project word list: disk full"
        );
        assert_eq!(project_error.source().expect("the io cause").to_string(), "disk full");
        let _ = project_error.backtrace();

        let user_error = RememberError::user("spellotron", io::Error::other("disk full"));
        assert_eq!(
            user_error.to_string(),
            "could not record `spellotron` in the user's personal word list: disk full"
        );
        assert!(user_error.source().is_some());
        let _ = user_error.backtrace();
    }

    #[test]
    fn the_default_reload_accepts_any_paths_and_leaves_nothing_to_report() {
        let mut analyzer = NoOp;

        analyzer.reload(&[Utf8PathBuf::from("a.rs"), Utf8PathBuf::from("b.rs")]).unwrap();

        let mut found = Vec::new();
        analyzer.analyze(Utf8Path::new("a.rs"), "text", &mut found);
        assert_eq!(found.len(), 0);
    }
}
