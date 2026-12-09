// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt;
use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Language;
use cargo_spellotron_lsp::{Analyzer, ConfigExclusion, HoverExplanation, Insertion, Issue, IssueKind, IssueSeverity};

use crate::commands::{CommonArgs, layers_for};
use crate::config::{self, Config, Explanation, user_words_path};
use crate::persist::Persistence;
use crate::profile::{Layered, ResolutionFailure, relative_to};
use crate::project_root::ProjectRoot;
use crate::report::FindingReason;
use crate::{Error, IoOperation, commands, discover, path, run, word_list};

/// The tool, seen through the eyes of the language server.
///
/// The editor and the command line share one checker, one configuration file, and one dictionary.
/// That is the whole point: a project whose editor and whose CI disagree about a word will teach
/// its authors to ignore the editor.
pub(crate) struct Workspace {
    root: Utf8PathBuf,

    /// How the configuration was asked for, kept so that reloading finds the same files again.
    ///
    /// A server that resolved `--config` once and then rediscovered from the directory would
    /// answer differently after the first accepted word than it did before it, which is the kind
    /// of difference nobody thinks to look for.
    discovery: CommonArgs,

    /// The same per-path resolution the command line uses, so that an `[[overrides]]` block means
    /// the same thing in both. Anything less makes the blocks decorative in the editor.
    profile: Layered,

    /// The project's `[files]` selection, so that a file `check` leaves out gets no diagnostics in
    /// the editor either.
    filter: discover::Filter,

    /// Where `remember` writes: a project- or manifest-owned word list, never the personal list.
    word_file: Option<Utf8PathBuf>,

    /// A problem the user has to hear about, held until the server has passed it on.
    notice: Option<String>,

    /// Configurations whose checker failed to build, so one broken override neither gets retried
    /// on every keystroke nor disables independently configured documents.
    unusable: Vec<Config>,

    /// Paths whose settings could not be resolved, kept separately because no configuration was
    /// produced to identify them by.
    unusable_paths: Vec<Utf8PathBuf>,

    scratch: run::EditorScratch,

    /// How accepted words are written to their word lists.
    persistence: Persistence,
}

impl Workspace {
    /// Prepares a workspace from the same options every other command resolves configuration with.
    ///
    /// The editor gets `--config`, `--directory` and `--no-user-config` because the command line
    /// has them: an editor started with a configuration file named on its command line and then
    /// checking against a different one is a tool that cannot be reasoned about.
    ///
    /// A workspace whose dictionary is missing is still a workspace: the editor is told about the
    /// problem once, through [`Analyzer::take_notice`], rather than being handed a server that
    /// refuses to start. An editor extension that vanishes silently is worse than one that reports
    /// nothing.
    ///
    /// # Errors
    ///
    /// Fails if a configuration file exists but cannot be read or understood, which is a mistake
    /// the user has to fix and wants to hear about.
    pub fn new(common: &CommonArgs, persistence: Persistence) -> Result<Self, Error> {
        let (root, layers) = layers_for(common)?;
        layers.validate()?;
        let confined_root = ProjectRoot::new(&root)?;
        let word_file = layers.project_word_file(&confined_root)?;
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Layered::new fails only through ProjectRoot::new on the same root or ResolutionPlan::new, whose only fallible step is layers.validate; both just succeeded above with the same inputs.")]
        let profile = Layered::new(&layers, root.clone())?.with_eager_checkers();
        let filter = discover::Filter::new(&profile.base()?)?;

        Ok(Self {
            discovery: common.clone(),
            profile,
            filter,
            root,
            word_file,
            notice: None,
            unusable: Vec::new(),
            unusable_paths: Vec::new(),
            scratch: run::EditorScratch::default(),
            persistence,
        })
    }

    /// The directory the configuration was resolved against.
    #[must_use]
    pub(crate) fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// Rebuilds everything, as after a word has been added or the configuration has changed.
    ///
    /// # Errors
    ///
    /// Fails if the configuration can no longer be read.
    pub(crate) fn reload(&mut self) -> Result<(), Error> {
        self.reload_for(&[])
    }

    /// Rebuilds and validates the profiles needed by the open documents before replacing them.
    fn reload_for(&mut self, paths: &[Utf8PathBuf]) -> Result<(), Error> {
        // #[gamma::skip(stmt.delete_call, tag = "performance-only", reason = "Resetting only releases scratch capacity before a rebuild; every check and hover clears the buffers it reads before use.")]
        self.scratch.reset();
        let (root, layers) = layers_for(&self.discovery)?;
        layers.validate()?;
        let confined_root = ProjectRoot::new(&root)?;
        let word_file = layers.project_word_file(&confined_root)?;
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Layered::new fails only through ProjectRoot::new on the same root or ResolutionPlan::new, whose only fallible step is layers.validate; both just succeeded above with the same inputs.")]
        let profile = Layered::new(&layers, root.clone())?.with_eager_checkers();
        profile.prime()?;
        profile.prime_paths(paths)?;
        let filter = discover::Filter::new(&profile.base()?)?;

        self.word_file = word_file;
        self.profile = profile;
        self.filter = filter;
        self.root = root;
        self.unusable.clear();
        self.unusable_paths.clear();
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "EditorScratch::check and word_at begin by clearing the same buffers, so findings left from before the reload never reach a result.")]
        self.scratch.clear();

        Ok(())
    }
}

impl Analyzer for Workspace {
    fn analyze(&mut self, path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "EditorScratch::check begins by clearing the same buffers, so this earlier clear cannot change a result.")]
        self.scratch.clear();
        self.analyze_inner(path, source, out);
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "The next check or hover clears these buffers before reading them, so retaining the last findings only delays freeing their contents.")]
        self.scratch.clear();
    }

    fn reload(&mut self, paths: &[Utf8PathBuf]) -> Result<(), String> {
        self.reload_for(paths).map_err(|error| error.to_string())
    }

    fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    fn remember(&mut self, word: &str) -> Result<(), cargo_spellotron_lsp::RememberError> {
        if word.is_empty() || word.chars().any(char::is_whitespace) {
            return Err(cargo_spellotron_lsp::RememberError::project(
                word,
                io::Error::other("a remembered word must be one non-whitespace token"),
            ));
        }

        let Some(path) = self.word_file.clone() else {
            return Err(cargo_spellotron_lsp::RememberError::project(
                word,
                io::Error::other("this project has no word list; add `word-files = [\"...\"]` under `[vocabulary]` in spellotron.toml"),
            ));
        };
        // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "self.root already passed ProjectRoot::new when the workspace was built or reloaded, so only an OS error while re-reading its metadata can fail here.")]
        let root = remember_root(&self.root, word)?;
        let path = remember_word_file(&root, &path, &self.root, word)?;

        append_word(&self.persistence, &path, word).map_err(|error| cargo_spellotron_lsp::RememberError::project(word, error))?;

        self.reload_after_remember(word, &path);

        Ok(())
    }

    #[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
    fn remember_everywhere(&mut self, word: &str) -> Result<(), cargo_spellotron_lsp::RememberError> {
        let path = everywhere(self.discovery.no_user_config, user_words_path())
            .map_err(|message| cargo_spellotron_lsp::RememberError::user(word, io::Error::other(message)))?;

        // Created rather than reported as missing: a user asking to accept a word everywhere has
        // said everything the tool needs, and answering with instructions for making a file would
        // be asking them to do the one thing a tool is for. The path always has a parent, being a
        // file name under the configuration directory, so the fallback is only there to keep the
        // creation unconditional.
        let directory = path.parent().unwrap_or(Utf8Path::new(
            // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "The personal word list is a file name under the configuration directory, so it always has a parent and this fallback is never used.")]
            ".",
        ));

        fs::create_dir_all(directory).map_err(|source| {
            cargo_spellotron_lsp::RememberError::user(
                word,
                Error::Io {
                    operation: IoOperation::Write,
                    path: directory.to_owned(),
                    source,
                },
            )
        })?;

        append_word(&self.persistence, &path, word).map_err(|error| cargo_spellotron_lsp::RememberError::user(word, error))?;

        self.reload_after_remember(word, &path);

        Ok(())
    }

    fn supports_hover(&self) -> bool {
        true
    }

    fn explain(&mut self, path: &Utf8Path, source: &str, offset: usize) -> Option<HoverExplanation> {
        if !self.selects(path) {
            return None;
        }

        // The same profile diagnostics resolve with, so the editor's hover and its squiggles never
        // disagree about which configuration is in force for this file.
        let Ok(Some(resolved)) = self.profile.resolve_for_path(path, &self.unusable) else {
            return None;
        };

        let language = resolved.language_for(path)?;
        let span = self.scratch.word_at(&resolved, path, language, source, offset)?;
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "word_at returns the span of a token the tokenizer cut from this same source, so its ends are in bounds and on character boundaries.")]
        let word = source.get(span.start..span.end)?;
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "word_at returns a span only after resolved.checker() succeeded, and the checker's result is built once and remembered, so this second call is always Ok.")]
        let verdict = resolved.checker().ok()?.explain(word);

        let (root, explanations) = self.provenance(path);
        let explanation = commands::why::explain(word, &verdict, &resolved.config, &explanations, &root);

        Some(HoverExplanation {
            span,
            contents: explanation.to_hover(&root),
        })
    }

    fn ignore_directive(&self, path: &Utf8Path, source: &str, word: Option<&str>) -> Option<Insertion> {
        // The file's own format, by its name, decides the comment: a directive checked as some
        // other language by an override would still corrupt the file on disk if it were written in
        // that language's comment rather than this file's. A name the tool does not recognize has
        // no known-safe comment, so the caller falls back to the configuration instead. Plain
        // `.json` is checked as JSON with comments, but a comment written into it would make it
        // invalid for every strict parser that reads it, so it gets the same fallback.
        if path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("json")) {
            return None;
        }
        let language = Language::from_path(path)?;
        let body = word.map_or_else(
            || String::from("spellotron:ignore-file"),
            |word| format!("spellotron:ignore-file {word}"),
        );
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Every supported language has a line or block comment marker or is prose, so line_directive never returns None.")]
        let directive = language.line_directive(&body)?;

        Some(Insertion {
            at: directive_offset(source),
            text: format!("{directive}\n"),
        })
    }

    fn exclude_via_config<'open>(&self, path: &Utf8Path, open: &dyn Fn(&Utf8Path) -> Option<&'open str>) -> Option<ConfigExclusion> {
        let config = config::find_project_file(&self.root).ok().flatten()?;
        let source = match open(&config) {
            Some(text) => text.to_owned(),
            None => fs::read_to_string(&config).ok()?,
        };
        let relative = relative_to(&self.root, path);
        let contents = with_exclusion(&source, &exact_glob(&relative))?;

        Some(ConfigExclusion {
            path: config,
            source,
            contents,
        })
    }
}

impl Workspace {
    /// The project root and per-setting provenance for a file, or the root and nothing when the
    /// configuration can no longer be resolved.
    ///
    /// Resolved from the plan the checker in force was built from, the same way `spellotron why
    /// --path` resolves the layers, so the hover names the layer and file that decided a setting
    /// exactly as the command line would, and never a setting the diagnostics are not yet using.
    fn provenance(&self, path: &Utf8Path) -> (Utf8PathBuf, Vec<Explanation>) {
        (self.root.clone(), self.provenance_for(path).unwrap_or_default())
    }

    fn provenance_for(&self, path: &Utf8Path) -> Result<Vec<Explanation>, Error> {
        self.profile.explanations_for(path)
    }
}

impl Workspace {
    /// Whether a whole-project `check` would check `path`. A file outside the project is not
    /// governed by its `[files]` settings, so it is checked as before.
    fn selects(&self, path: &Utf8Path) -> bool {
        path.strip_prefix(&self.root).map_or(true, |relative| self.filter.admits(relative))
    }

    fn analyze_inner(&mut self, path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
        if !self.selects(path) || self.unusable_paths.iter().any(|failed| failed == path) {
            return;
        }

        let resolved = match self.profile.resolve_for_path(path, &self.unusable) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => return,
            Err(failure) => {
                let ResolutionFailure { config, error } = failure;
                if let Some(config) = config {
                    self.unusable.push((*config).clone());
                } else {
                    self.unusable_paths.push(path.to_owned());
                }
                self.notice = Some(error.to_string());
                return;
            }
        };

        let Some(language) = resolved.language_for(path) else {
            return;
        };
        let viewed = crate::views::view_for(&resolved.config.views, resolved.relative(path), language).is_some();

        let findings = match self.scratch.check(&resolved, path, language, source) {
            Ok(findings) => findings,
            Err(error) => {
                self.notice = Some(error.to_string());
                return;
            }
        };

        out.extend(findings.iter().map(|finding| {
            Issue {
                word: finding.word().to_owned(),
                span: finding.span(),
                kind: issue_kind(finding.reason()),
                // A suggestion that cannot be written into this kind of text safely is not offered as a
                // quick fix, the same as `fix` leaves it for a person.
                suggestions: finding
                    .suggestions()
                    .filter(|suggestion| crate::fix::fits(finding, viewed, suggestion))
                    .map(str::to_owned)
                    .collect(),
                expected: finding.expected().map(str::to_owned),
                note: finding.note().map(str::to_owned),
                severity: IssueSeverity::Ordinary,
            }
        }));
    }
}

fn remember_root(root: &Utf8Path, word: &str) -> Result<ProjectRoot, cargo_spellotron_lsp::RememberError> {
    ProjectRoot::new(root).map_err(|error| cargo_spellotron_lsp::RememberError::project(word, io::Error::other(error.to_string())))
}

fn remember_word_file(
    root: &ProjectRoot,
    path: &Utf8Path,
    base: &Utf8Path,
    word: &str,
) -> Result<Utf8PathBuf, cargo_spellotron_lsp::RememberError> {
    root.resolve("vocabulary.word-files", path, base)
        .map_err(|error| cargo_spellotron_lsp::RememberError::project(word, io::Error::other(error.to_string())))
}

const fn issue_kind(reason: FindingReason) -> IssueKind {
    match reason {
        FindingReason::Unknown => IssueKind::Spelling,
        FindingReason::Capitalization => IssueKind::Capitalization,
        FindingReason::Replacement => IssueKind::Replacement,
        FindingReason::Correction => IssueKind::Correction,
        FindingReason::Forbidden => IssueKind::Forbidden,
        FindingReason::Link => IssueKind::Link,
        FindingReason::Anchor => IssueKind::Anchor,
        FindingReason::Variant => IssueKind::Variant,
    }
}

impl Workspace {
    fn reload_after_remember(&mut self, word: &str, path: &Utf8Path) {
        if let Err(error) = self.reload() {
            self.notice = Some(format!(
                "`{word}` was saved to {path}, but the workspace could not be reloaded: {error}. \
                 Existing diagnostics may remain until the configuration is fixed"
            ));
        }
    }
}

impl fmt::Debug for Workspace {
    /// Prints what is worth seeing in a log.
    ///
    /// The dictionary is deliberately summarized rather than printed: it holds tens of thousands
    /// of stems, and a language server that dumps them into an editor's log on every trace is a
    /// language server people turn tracing off for.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Workspace")
            .field("root", &self.root)
            .field("word_file", &self.word_file)
            .field("unusable", &self.unusable)
            .field("unusable_paths", &self.unusable_paths)
            .finish_non_exhaustive()
    }
}

/// Adds a word to a word list, keeping it sorted and free of duplicates, mapping any I/O failure
/// to the crate error type the language server reports.
///
/// The persistence itself lives in [`crate::word_list`], shared with `spellotron fix
/// --interactive`'s custom-word action so that both write a word list the same way.
fn append_word(persistence: &Persistence, path: &Utf8Path, word: &str) -> Result<(), Error> {
    word_list::append(persistence, path, word).map_err(|source| Error::Io {
        operation: IoOperation::Write,
        path: path.to_owned(),
        source,
    })
}

/// Where a word accepted everywhere should be written, or why there is nowhere to write it.
///
/// Separate from the writing so that both refusals can be tested: a machine with no configuration
/// directory at all is one no ordinary run can arrange, since the library falls back to the
/// account's home directory when the environment says nothing.
///
/// Under `--no-user-config` the word would land in a file this session has been told not to read,
/// so the squiggle would stay and the user would conclude the quick fix does not work. The refusal
/// says which flag is in the way and where the word can go instead.
fn everywhere(no_user_config: bool, path: Option<Utf8PathBuf>) -> Result<Utf8PathBuf, String> {
    if no_user_config {
        return Err(String::from(
            "this server was started with `--no-user-config`, so a word added to the personal word list would not be read; \
             add it to the project's word list instead",
        ));
    }

    path.ok_or_else(|| String::from("this machine has no configuration directory to keep a word list in"))
}

/// Where a whole-file directive is written into `source` so that the file stays valid.
///
/// A leading shebang or processing instruction — `#!/bin/sh`, `<?xml …?>`, `<?php` — has to remain
/// the very first thing in the file, so the directive goes on a new line after it. Everywhere else
/// it goes at the top, where a file-level comment belongs and where the reader will find it.
fn directive_offset(source: &str) -> usize {
    let first = source.lines().next().unwrap_or_default().trim_start();

    if first.starts_with("#!") || first.starts_with("<?") {
        source.find('\n').map_or(source.len(), |index| index + 1)
    } else {
        0
    }
}

/// A glob matching exactly `relative` and nothing else, written the same on every platform.
///
/// Separators become `/`, and every character a glob gives meaning to is wrapped in a class of its
/// own, so that `docs/[id].md` names that file rather than `docs/i.md`, and `a[b.md` is a
/// pattern rather than a configuration nobody can load.
fn exact_glob(relative: &Utf8Path) -> String {
    let mut glob = String::new();

    for character in path::portable(relative).chars() {
        match character {
            '?' | '*' | '[' | ']' | '{' | '}' => {
                glob.push('[');
                glob.push(character);
                glob.push(']');
            }
            // Only a Unix file name can hold one, and a class holding an escaped backslash reads as
            // that backslash whether or not the platform treats backslash as an escape.
            #[cfg(not(windows))]
            '\\' => glob.push_str("[\\\\]"),
            _ => glob.push(character),
        }
    }

    glob
}

/// The configuration text with `glob` added to `[files] exclude`, or `None` if it cannot be.
///
/// The edit preserves the file's comments, key order, and layout; only the exclusion list grows.
/// The result is read back through the real configuration parser before it is offered, so a file
/// the tool could not itself load is never proposed as an edit. A path already excluded, or a
/// `files` or `exclude` that is not the shape an exclusion needs, yields `None` rather than a
/// change that would do nothing or break the file.
fn with_exclusion(source: &str, glob: &str) -> Option<String> {
    let mut document = source.parse::<toml_edit::DocumentMut>().ok()?;

    let files = document
        .entry("files")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()?;

    let exclude = files
        .entry("exclude")
        .or_insert_with(|| toml_edit::Item::Value(toml_edit::Value::Array(toml_edit::Array::new())))
        .as_array_mut()?;

    if exclude.iter().any(|value| value.as_str() == Some(glob)) {
        return None;
    }

    exclude.push(glob);

    let contents = document.to_string();
    let _valid = config::parse(Utf8Path::new(config::FILE_NAME), &contents).ok()?;

    Some(contents)
}

#[cfg(test)]
mod tests {
    use core::fmt::Write as _;
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::time::Duration;
    use std::sync::mpsc;
    use std::{fs, io, thread};

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Dictionary, Language, Policy, WordChecker};
    use cargo_spellotron_lsp::{Analyzer as _, Issue, IssueKind, Server};
    use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
    use serde_json::Value;
    use tempfile::TempDir;

    use super::{Workspace, append_word, everywhere, with_exclusion};
    use crate::commands::{self, CommonArgs};
    use crate::config::{self, Config, user_words_path};
    use crate::persist::Persistence;
    use crate::profile::{Fixed, Profile as _};
    use crate::report::FindingReason;
    use crate::word_list::{append, append_after_lock, insert};
    use crate::{Error, run};

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "6\nthe\nquick\nbrown\nfox\ndependencies\nlodash\n";

    #[test]
    fn editor_check_errors_become_a_notice() {
        let fixed = Fixed::new(
            Config {
                skip_patterns: vec![String::from("[")],
                ..Config::default()
            },
            WordChecker::new(Dictionary::new(AFF, DIC).expect("dictionary"), Policy::default()),
        );
        let resolved = fixed.for_path(camino::Utf8Path::new("source.rs")).expect("resolved");
        let mut scratch = run::EditorScratch::default();

        let error = scratch
            .check(&resolved, camino::Utf8Path::new("source.rs"), Language::Rust, "// the qiuck fox\n")
            .expect_err("invalid ignores are reported");
        assert!(error.to_string().contains("regex"));
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn workspace_check_errors_are_reported_once_as_a_notice() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("workspace");
        workspace.scratch.error_next();

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
        let notice = workspace.take_notice().expect("the check failure is reported");
        assert!(notice.contains("injected editor check failure"), "{notice}");
        assert_eq!(workspace.take_notice(), None);
    }

    /// The options an editor started in `root` would have resolved configuration with.
    ///
    /// The user's own configuration is left out, so that a word list on the machine running the
    /// tests cannot decide what these tests see.
    fn options(root: &Utf8PathBuf) -> CommonArgs {
        CommonArgs {
            config: None,
            directory: Some(root.clone()),
            no_user_config: true,
            color: commands::ColorMode::Auto,
        }
    }

    /// A workspace an editor rooted at `root` would have.
    fn workspace(root: &Utf8PathBuf) -> Result<Workspace, Error> {
        Workspace::new(&options(root), Persistence::owned())
    }

    /// A project with a dictionary, a configuration file, and a word list.
    fn project() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("project.words"), "# ours\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("written");

        (guard, root)
    }

    fn issues(workspace: &mut Workspace, name: &str, source: &str) -> Vec<Issue> {
        let root = workspace.root().to_owned();
        let mut found = Vec::new();

        workspace.analyze(&root.join(name), source, &mut found);

        found
    }

    /// The real workspace adapter and protocol server, driven over the same connection an editor
    /// uses.
    struct LspSession {
        client: Option<Connection>,
        server: Option<thread::JoinHandle<()>>,
    }

    impl LspSession {
        fn start(workspace: Workspace) -> Self {
            let (server_end, client) = Connection::memory();
            let server = thread::spawn(move || {
                Server::new(workspace)
                    .serve(&server_end)
                    .expect("the production analyzer serves the editor");
            });

            Self {
                client: Some(client),
                server: Some(server),
            }
        }

        fn notify(&self, method: &str, params: Value) {
            self.client
                .as_ref()
                .expect("the client is connected")
                .sender
                .send(Message::Notification(Notification {
                    method: String::from(method),
                    params,
                }))
                .expect("the server is listening");
        }

        fn request(&self, request: Request) -> Message {
            self.client
                .as_ref()
                .expect("connected")
                .sender
                .send(Message::Request(request))
                .expect("the server is listening");

            self.client
                .as_ref()
                .expect("connected")
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the server responds")
        }

        fn open(&self, path: &Utf8PathBuf, text: &str) -> Vec<Value> {
            self.notify(
                "textDocument/didOpen",
                serde_json::json!({
                    "textDocument": {
                        "uri": url::Url::from_file_path(path).expect("the fixture path is absolute").to_string(),
                        "languageId": "manifest",
                        "version": 1,
                        "text": text,
                    }
                }),
            );

            self.diagnostics()
        }

        fn diagnostics(&self) -> Vec<Value> {
            let message = self
                .client
                .as_ref()
                .expect("the client is connected")
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the server publishes diagnostics");
            let Message::Notification(notification) = message else {
                unreachable!("a document event produces a notification");
            };

            assert_eq!(notification.method, "textDocument/publishDiagnostics");

            notification
                .params
                .get("diagnostics")
                .and_then(Value::as_array)
                .cloned()
                .expect("the publication carries diagnostics")
        }
    }

    impl Drop for LspSession {
        fn drop(&mut self) {
            drop(self.client.take());

            if let Some(server) = self.server.take() {
                server.join().expect("the server stops cleanly");
            }
        }
    }

    #[test]
    fn a_workspace_checks_a_document_using_the_projects_configuration() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let found = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word, "qiuck");
    }

    #[test]
    fn a_document_carries_the_reason_a_word_was_reported_to_the_editor() {
        // The editor decides how to word a diagnostic from the reason, so a workspace that lost it
        // on the way out of the checker would make every finding read as a dictionary miss.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let found = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");

        assert_eq!(found[0].kind, IssueKind::Spelling);
    }

    #[test]
    fn a_workspace_checks_a_structured_document_through_a_view() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n\
             [[views]]\npaths = [\"**/*.yaml\"]\n[[views.select]]\npath = \"info.description\"\nkind = \"prose\"\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        // The selected value is checked through the view; the editor sees the misspelling.
        let found = issues(&mut workspace, "api.yaml", "info:\n  description: the qiuck fox\n");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word, "qiuck");

        // An unselected value in the same document is out of view and reports nothing.
        assert_eq!(issues(&mut workspace, "api.yaml", "info:\n  title: the qiuck fox\n").len(), 0);

        // A malformed buffer is the ordinary transient state of editing; it reports nothing rather
        // than crashing or complaining on every keystroke.
        assert_eq!(issues(&mut workspace, "api.yaml", "info: [unclosed\n").len(), 0);
    }

    #[test]
    fn a_file_in_a_language_the_tool_does_not_know_is_left_alone() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "logo.png", "qiuck").len(), 0);
    }

    #[test]
    fn syntax_rules_cover_unknown_extensions_and_remap_known_ones() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n\
             [files.syntax]\n\"**/*.inc\" = \"rust\"\n\"**/*.rs\" = \"text\"\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("workspace");

        assert_eq!(issues(&mut workspace, "header.inc", "// the qiuck fox\n").len(), 1);
        assert!(
            issues(&mut workspace, "lib.rs", "let qiuck = 1;\n")
                .iter()
                .any(|issue| issue.word == "qiuck")
        );
    }

    #[test]
    fn a_path_whose_override_cannot_be_resolved_is_reported_once() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\
             [[overrides]]\npaths = [\"[\"]\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the base configuration is usable");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
        let notice = workspace.take_notice().expect("invalid override is reported");
        assert!(notice.contains("valid glob"), "{notice}");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
        assert_eq!(workspace.take_notice(), None);
        assert_eq!(workspace.unusable_paths, [root.join("lib.rs")]);
    }

    #[test]
    fn every_finding_reason_maps_to_the_issue_kind_the_editor_expects() {
        assert_eq!(super::issue_kind(FindingReason::Unknown), IssueKind::Spelling);
        assert_eq!(super::issue_kind(FindingReason::Capitalization), IssueKind::Capitalization);
        assert_eq!(super::issue_kind(FindingReason::Replacement), IssueKind::Replacement);
        assert_eq!(super::issue_kind(FindingReason::Correction), IssueKind::Correction);
        assert_eq!(super::issue_kind(FindingReason::Link), IssueKind::Link);
        assert_eq!(super::issue_kind(FindingReason::Anchor), IssueKind::Anchor);
        assert_eq!(super::issue_kind(FindingReason::Variant), IssueKind::Variant);
    }

    #[test]
    fn workspace_debug_output_is_bounded_and_identifying() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");

        let rendered = format!("{workspace:?}");

        assert!(rendered.contains(&format!("{:?}", root.as_str())), "{rendered}");
        assert!(rendered.contains("word_file"), "{rendered}");
        assert!(rendered.ends_with(".. }"), "{rendered}");
    }

    #[test]
    fn the_real_language_server_handles_save_text_and_close_notifications() {
        let (_guard, root) = project();
        let path = root.join("lib.rs");
        let session = LspSession::start(workspace(&root).expect("the project is usable"));

        assert_eq!(session.open(&path, "// the qiuck fox\n").len(), 1);

        session.notify(
            "textDocument/didSave",
            serde_json::json!({
                "textDocument": {"uri": url::Url::from_file_path(&path).expect("the fixture path is absolute").to_string()},
                "text": "// the quick fox\n",
            }),
        );
        assert_eq!(session.diagnostics().len(), 0);

        session.notify(
            "textDocument/didClose",
            serde_json::json!({"textDocument": {"uri": url::Url::from_file_path(&path).expect("the fixture path is absolute").to_string()}}),
        );
        assert_eq!(session.diagnostics().len(), 0);
    }

    #[test]
    fn the_real_language_server_handles_code_action_and_execute_requests() {
        let (_guard, root) = project();
        let path = root.join("lib.rs");
        let uri = url::Url::from_file_path(&path).expect("the fixture path is absolute").to_string();
        let session = LspSession::start(workspace(&root).expect("the project is usable"));
        let diagnostics = session.open(&path, "// the qiuck fox\n");

        let _response = session.request(Request {
            id: RequestId::from(1),
            method: String::from("textDocument/codeAction"),
            params: serde_json::json!({
                "textDocument": {"uri": uri},
                "range": diagnostics[0]["range"],
                "context": {"diagnostics": diagnostics},
            }),
        });
        let _response = session.request(Request {
            id: RequestId::from(2),
            method: String::from("workspace/executeCommand"),
            params: serde_json::json!({
                "command": cargo_spellotron_lsp::REMEMBER_COMMAND,
                "arguments": ["qiuck"],
            }),
        });

        assert_eq!(session.diagnostics().len(), 0);
    }

    #[test]
    #[should_panic(expected = "a document event produces a notification")]
    fn the_test_session_rejects_a_non_notification_diagnostic_message() {
        let (server_end, client) = Connection::memory();
        server_end
            .sender
            .send(Message::Response(Response::new_ok(RequestId::from(1), Value::Null)))
            .expect("connected");
        let session = LspSession {
            client: Some(client),
            server: None,
        };

        let _ignored = session.diagnostics();
    }

    #[test]
    fn a_word_the_project_accepts_is_not_reported() {
        let (_guard, root) = project();
        fs::write(root.join("project.words"), "# ours\nqiuck\n").expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
    }

    #[test]
    fn remembering_a_word_stops_it_being_reported() {
        // The whole value of the quick fix: the word goes away, and stays away on the next run of
        // the command line tool too, because both read the same file.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);

        workspace.remember("qiuck").expect("the word list is writable");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
        let text = fs::read_to_string(root.join("project.words")).expect("read back");
        assert!(text.contains("qiuck"), "{text}");
    }

    #[test]
    fn project_word_list_destinations_cannot_escape_the_workspace() {
        let (_guard, root) = project();
        let outside_guard = TempDir::new().expect("outside directory");
        let outside = Utf8PathBuf::from_path_buf(outside_guard.path().join("outside.words")).expect("UTF-8 path");
        fs::write(&outside, "sentinel\n").expect("outside sentinel");

        for configured in [outside.to_string(), String::from("../outside.words")] {
            fs::write(
                root.join("spellotron.toml"),
                format!(
                    "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"{}\"]\n",
                    configured.replace('\\', "\\\\")
                ),
            )
            .expect("configuration written");

            let error = workspace(&root).expect_err("outside word destination is refused");
            assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
            assert_eq!(fs::read_to_string(&outside).expect("outside unchanged"), "sentinel\n");
        }
    }

    #[test]
    fn remembered_words_must_be_one_non_whitespace_token() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("workspace");

        for word in ["", "two words", "line\nbreak"] {
            let error = workspace.remember(word).expect_err("invalid remembered word");
            assert!(error.to_string().contains("one non-whitespace token"), "{error}");
        }

        assert_eq!(
            fs::read_to_string(root.join("project.words")).expect("word list unchanged"),
            "# ours\n"
        );
    }

    #[test]
    fn a_project_word_list_cannot_follow_a_symlink_outside() {
        use crate::test_links::symlink_dir;

        let (_guard, root) = project();
        let outside_guard = TempDir::new().expect("outside directory");
        let outside = outside_guard.path().join("outside.words");
        fs::write(&outside, "sentinel\n").expect("outside sentinel");
        symlink_dir(outside_guard.path(), root.join("escape"));
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"escape/outside.words\"]\n",
        )
        .expect("configuration written");

        let error = workspace(&root).expect_err("symlink escape is refused");

        assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
        assert_eq!(fs::read_to_string(outside).expect("outside unchanged"), "sentinel\n");
    }

    #[test]
    fn a_word_list_replaced_by_an_escaping_symlink_is_rechecked_before_writing() {
        use crate::test_links::symlink_file;

        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("workspace");
        let outside_guard = TempDir::new().expect("outside directory");
        let outside = outside_guard.path().join("outside.words");
        fs::write(&outside, "sentinel\n").expect("outside sentinel");
        fs::remove_file(root.join("project.words")).expect("remove project list");
        symlink_file(&outside, root.join("project.words"));

        let error = workspace.remember("qiuck").expect_err("changed destination is refused");

        assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
        assert_eq!(fs::read_to_string(outside).expect("outside unchanged"), "sentinel\n");
    }

    #[test]
    fn a_configuration_file_named_on_the_command_line_is_the_one_the_editor_checks_against() {
        // An editor told to use one configuration file and checking against another is a tool
        // whose answers cannot be reproduced from the command line, which is the point of sharing
        // the resolution in the first place.
        let (_guard, root) = project();
        fs::write(root.join("ci.words"), "qiuck\n").expect("written");
        fs::write(
            root.join("ci.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"ci.words\"]\n",
        )
        .expect("written");

        let mut named = options(&root);
        named.config = Some(root.join("ci.toml"));
        let mut workspace = Workspace::new(&named, Persistence::owned()).expect("the project is usable");

        assert!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty(),
            "the word list the named file points at was not read"
        );
    }

    #[test]
    fn reloading_reads_the_file_the_editor_was_started_with_rather_than_looking_again() {
        // Rediscovering here would quietly hand the session back to `spellotron.toml`, so the first
        // accepted word would be written to one list and looked up in another.
        let (_guard, root) = project();
        fs::write(root.join("ci.words"), "# theirs\n").expect("written");
        fs::write(
            root.join("ci.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"ci.words\"]\n",
        )
        .expect("written");

        let mut named = options(&root);
        named.config = Some(root.join("ci.toml"));
        let mut workspace = Workspace::new(&named, Persistence::owned()).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);

        workspace.remember("qiuck").expect("the word list is writable");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
        assert!(
            fs::read_to_string(root.join("ci.words")).expect("read back").contains("qiuck"),
            "the word went to the project's list rather than the named one"
        );
    }

    #[test]
    fn accepting_a_word_everywhere_is_refused_when_the_personal_configuration_is_ignored() {
        // The word would be written to a file this session has been told not to read, so the
        // squiggle would stay and the user would conclude the quick fix does not work.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let error = workspace
            .remember_everywhere("qiuck")
            .expect_err("there is nowhere it would be read");

        assert!(error.to_string().contains("--no-user-config"), "{error}");
    }

    #[test]
    fn a_project_word_list_that_becomes_unwritable_reports_the_word() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let word_file = root.join("project.words");
        fs::remove_file(&word_file).expect("word file removed");
        fs::create_dir(&word_file).expect("directory in its place");

        let error = workspace.remember("qiuck").expect_err("the word list is not writable");

        assert!(error.to_string().contains("qiuck"), "{error}");
    }

    #[test]
    fn accepting_a_word_everywhere_writes_it_to_the_personal_word_list() {
        let (_guard, root) = project();
        let mut allowed = options(&root);
        allowed.no_user_config = false;
        let mut workspace = Workspace::new(&allowed, Persistence::owned()).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
        workspace.remember_everywhere("qiuck").expect("the personal word list is writable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
        let text = fs::read_to_string(user_words_path().expect("test-owned personal path")).expect("the list was written");
        assert!(text.contains("qiuck"), "{text}");
    }

    #[test]
    fn project_and_personal_remember_actions_keep_their_destinations_separate() {
        let (_guard, root) = project();
        let personal = user_words_path().expect("test-owned personal path");
        fs::create_dir_all(personal.parent().expect("configuration directory")).expect("created");
        fs::write(&personal, "# personal\nsentinel\n").expect("personal sentinel");
        let personal_before = fs::read_to_string(&personal).expect("personal sentinel");
        let project = root.join("project.words");
        let project_before = fs::read_to_string(&project).expect("project sentinel");
        let mut allowed = options(&root);
        allowed.no_user_config = false;
        let mut workspace = Workspace::new(&allowed, Persistence::owned()).expect("workspace");
        workspace.remember("projectword").expect("project write");
        assert_eq!(fs::read_to_string(&personal).expect("personal unchanged"), personal_before);
        let project_after = fs::read_to_string(&project).expect("project changed");
        assert!(project_after.contains("projectword"), "{project_after}");
        workspace.remember_everywhere("personalword").expect("personal write");
        assert_eq!(fs::read_to_string(&project).expect("project stable"), project_after);
        let personal_after = fs::read_to_string(&personal).expect("personal changed");
        assert!(personal_after.contains("personalword"), "{personal_after}");
        assert!(!personal_after.contains("projectword"), "{personal_after}");
        assert_ne!(project_after, project_before);
    }

    #[test]
    fn a_personal_word_list_that_cannot_be_kept_anywhere_names_the_directory_in_the_way() {
        let (_guard, root) = project();
        let personal = user_words_path().expect("test-owned personal path");
        fs::write(personal.parent().expect("configuration directory"), "not a directory\n").expect("written");
        let mut allowed = options(&root);
        allowed.no_user_config = false;
        let mut workspace = Workspace::new(&allowed, Persistence::owned()).expect("the project is usable");
        let error = workspace.remember_everywhere("qiuck").expect_err("the directory cannot be made");
        assert!(error.to_string().contains("cannot write"), "{error}");
    }

    #[test]
    fn a_personal_word_list_that_becomes_unwritable_reports_the_word() {
        let (_guard, root) = project();
        let personal = user_words_path().expect("test-owned personal path");
        fs::create_dir_all(&personal).expect("directory in place of word list");
        let mut allowed = options(&root);
        allowed.no_user_config = false;
        let mut workspace = Workspace::new(&allowed, Persistence::owned()).expect("the project is usable");
        let error = workspace.remember_everywhere("qiuck").expect_err("the word list is not writable");
        assert!(error.to_string().contains("qiuck"), "{error}");
    }

    #[test]
    fn a_machine_with_nowhere_to_keep_a_personal_word_list_says_so_rather_than_guessing() {
        // Called directly because no ordinary run reaches it: asked for a configuration directory,
        // the library falls back to the account's home directory when the environment says
        // nothing, so there is no environment a child process could be given to produce this.
        let error = everywhere(false, None).expect_err("there is nowhere to keep it");

        assert!(error.contains("configuration directory"), "{error}");
    }

    #[test]
    fn a_project_with_no_word_list_says_what_to_do_rather_than_failing_silently() {
        let (_guard, root) = project();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        let error = workspace.remember("qiuck").expect_err("there is nowhere to write");

        assert!(error.to_string().contains("word-files"), "{error}");
    }

    #[test]
    fn a_word_list_that_cannot_be_read_names_the_path() {
        let guard = TempDir::new().expect("a temporary directory");
        let path = Utf8PathBuf::from_path_buf(guard.path().join("words")).expect("UTF-8");
        fs::create_dir(&path).expect("directory");

        let error = append_word(&Persistence::owned(), &path, "qiuck").expect_err("a directory is not a word list");

        assert!(error.to_string().contains(path.as_str()), "{error}");
    }

    #[test]
    fn per_path_overrides_apply_in_the_editor_too() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"**/tests/**\"]\n",
                "options.scope = []\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(), 1);
        assert_eq!(issues(&mut workspace, "tests/thing.rs", "// the qiuck fox\n").len(), 0);
    }

    #[test]
    fn an_override_that_accepts_a_word_applies_in_the_editor_too() {
        // The regression this guards: the settings were resolved per path but the checker was
        // built once from the base configuration, so `options.scope` — the only setting the
        // checker is not involved in — worked, and the eight that reach the checker did not. A
        // project whose `docs/**` word list is honored in CI and ignored in the editor teaches
        // its authors to ignore the editor, which is the thing this design exists to prevent.
        let (_guard, root) = project();
        fs::write(root.join("docs.words"), "qiuck\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"docs/**\"]\n",
                "vocabulary.word-files = [\"docs.words\"]\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(), 1);
        assert_eq!(issues(&mut workspace, "docs/guide.md", "the qiuck fox\n").len(), 0);
    }

    #[test]
    fn a_broken_override_does_not_disable_documents_with_valid_settings() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"broken/**\"]\n",
                "vocabulary.word-files = [\"missing.words\"]\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the base configuration is usable");

        assert_eq!(issues(&mut workspace, "broken/guide.md", "the qiuck fox\n").len(), 0);
        assert!(workspace.take_notice().is_some(), "the broken override should be reported");

        assert_eq!(
            issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(),
            1,
            "the independent base configuration should still be checked"
        );

        let _ignored = issues(&mut workspace, "broken/other.md", "the qiuck fox\n");
        assert_eq!(workspace.take_notice(), None, "the same broken configuration should stay latched");
    }

    #[test]
    fn an_override_that_changes_the_minimum_length_applies_in_the_editor_too() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"generated/**\"]\n",
                "options.min-length = 99\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(), 1);
        assert_eq!(issues(&mut workspace, "generated/out.rs", "// the qiuck fox\n").len(), 0);
    }

    #[test]
    fn a_workspace_without_a_dictionary_reports_nothing_rather_than_refusing_to_start() {
        // An editor extension that vanishes because a dictionary is missing teaches the user that
        // the extension is broken. Reporting nothing is recoverable; not running is not.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let mut workspace = workspace(&root).expect("a missing dictionary is not a startup failure");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);
    }

    #[test]
    fn a_workspace_without_a_dictionary_says_so_once_and_stops_looking() {
        // Two defects in one: the failure was discarded with no report at all, and because it was
        // discarded the whole dictionary search re-ran on every keystroke in every document and
        // threw the result away.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let mut workspace = workspace(&root).expect("a missing dictionary is not a startup failure");

        let _ignored = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");

        let notice = workspace.take_notice().expect("the user is told why nothing is reported");
        assert!(notice.contains("xx_YY"), "{notice}");

        // Nothing further to say, and nothing further attempted.
        let _ignored = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");
        assert_eq!(workspace.take_notice(), None);
        assert!(!workspace.unusable.is_empty(), "{workspace:?}");
    }

    #[test]
    fn installing_the_dictionary_and_reloading_makes_the_workspace_try_again() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        // A language no host dictionary directory will have, so that the workspace really is
        // without one until the files below are written.
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_TEST\"\nsearch-paths = [\".\"]\n",
        )
        .expect("written");

        let mut workspace = workspace(&root).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 0);

        fs::write(root.join("xx_TEST.aff"), AFF).expect("written");
        fs::write(root.join("xx_TEST.dic"), DIC).expect("written");
        workspace.reload().expect("the configuration is still readable");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
    }

    #[test]
    fn repeated_analysis_and_reload_produce_identical_diagnostics() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\nsearch-paths = [\".\"]\n",
                "[vocabulary]\nword-files = [\"project.words\"]\n",
                "[options]\nskip-patterns = [\"https?://[^ ]+\", \"`[^`]+`\", \"#[0-9]+\"]\n",
            ),
        )
        .expect("configuration written");
        let mut workspace = workspace(&root).expect("workspace");
        let source = "/// the qiuck fox at https://example.invalid/mispelled\n";
        let expected = issues(&mut workspace, "src/lib.rs", source);

        assert_eq!(issues(&mut workspace, "src/lib.rs", source), expected);
        workspace.reload().expect("reload");
        assert_eq!(issues(&mut workspace, "src/lib.rs", source), expected);
    }

    #[test]
    fn an_editor_scratch_error_cannot_leak_into_the_next_analysis() {
        let invalid = Fixed::new(
            Config {
                skip_patterns: vec![String::from("[")],
                ..Config::default()
            },
            WordChecker::new(Dictionary::new(AFF, DIC).expect("dictionary"), Policy::default()),
        )
        .for_path(camino::Utf8Path::new("source.rs"))
        .expect("resolved");
        let valid = Fixed::new(
            Config::default(),
            WordChecker::new(Dictionary::new(AFF, DIC).expect("dictionary"), Policy::default()),
        )
        .for_path(camino::Utf8Path::new("source.rs"))
        .expect("resolved");
        let mut scratch = run::EditorScratch::default();

        let _error = scratch
            .check(&invalid, camino::Utf8Path::new("source.rs"), Language::Rust, "// the qiuck fox\n")
            .expect_err("invalid ignores fail");
        let findings = scratch
            .check(&valid, camino::Utf8Path::new("source.rs"), Language::Rust, "// the quick fox\n")
            .expect("the next analysis succeeds");
        assert_eq!(findings.len(), 0);
    }

    #[test]
    fn reloading_validates_open_document_profiles_before_replacing_the_checker() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_MISSING\"\nsearch-paths = [\".\"]\n",
        )
        .expect("valid configuration with an unavailable dictionary");

        let error = workspace.reload_for(&[path]).expect_err("the replacement checker cannot be built");

        assert!(error.to_string().contains("xx_MISSING"), "{error}");
        assert_eq!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old checker remains active"
        );
    }

    #[test]
    fn concurrent_reload_validation_is_transactional_when_one_override_fails() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let paths: Vec<_> = (0..16).map(|index| root.join(format!("group-{index}/lib.rs"))).collect();
        let mut configuration = String::from("[dictionary]\nsearch-paths = [\".\"]\n");
        for index in 0..16 {
            write!(
                configuration,
                "\n[[overrides]]\npaths = [\"group-{index}/**\"]\noptions.min-length = {}\n",
                index + 3
            )
            .expect("writing to a string succeeds");
        }
        configuration.push_str("\n[[overrides]]\npaths = [\"group-15/**\"]\nvocabulary.word-files = [\"missing.words\"]\n");
        fs::write(root.join("spellotron.toml"), configuration).expect("configuration written");

        let error = workspace
            .reload_for(&paths)
            .expect_err("one concurrently validated override is broken");

        assert!(error.to_string().contains("missing.words"), "{error}");
        assert_eq!(
            issues(&mut workspace, "group-0/lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old profile remains active after the failed reload"
        );
    }

    #[test]
    fn reloading_with_open_document_paths_primes_each_one_successfully_too() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");
        fs::write(&path, "// the quick fox\n").expect("written");

        workspace
            .reload_for(&[path])
            .expect("a valid configuration reloads cleanly with an open document");
    }

    #[test]
    fn the_editor_facing_reload_method_revalidates_open_documents_before_replacing_the_checker() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_MISSING\"\nsearch-paths = [\".\"]\n",
        )
        .expect("valid configuration with an unavailable dictionary");

        // Calling through the `Analyzer` trait itself, the way the language server does, rather
        // than through the inherent `Workspace::reload`, is what exercises the trait method's own
        // body instead of the free function it happens to share a name with.
        let error = cargo_spellotron_lsp::Analyzer::reload(&mut workspace, &[path]).expect_err("the replacement checker cannot be built");

        assert!(error.contains("xx_MISSING"), "{error}");
        assert_eq!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old checker remains active"
        );
    }

    #[test]
    fn remembering_reports_saved_when_reloading_the_workspace_fails() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
        fs::write(root.join("spellotron.toml"), "[dictionary\n").expect("made invalid after startup");

        workspace.remember("qiuck").expect("the durable mutation succeeded");

        let text = fs::read_to_string(root.join("project.words")).expect("read back");
        assert!(text.contains("qiuck"), "{text}");

        let notice = workspace.take_notice().expect("partial success is reported");
        assert!(notice.contains("was saved"), "{notice}");
        assert!(notice.contains("could not be reloaded"), "{notice}");

        assert_eq!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old checker remains active until the invalid configuration can be reloaded"
        );
    }

    #[test]
    fn a_malformed_configuration_file_is_reported_at_startup() {
        // Unlike a missing dictionary: a broken file is something the user typed and can fix.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        fs::write(root.join("spellotron.toml"), "[dictionary\n").expect("written");

        let _ignored = workspace(&root).expect_err("a directory with no configuration and no dictionary");
    }

    #[test]
    fn words_are_added_in_sorted_order() {
        // The file lives in version control, and an append-only list conflicts on every branch.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "# ours\nalpha\ngamma\n").expect("written");

        append(&Persistence::owned(), &path, "beta").expect("written");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "# ours\nalpha\nbeta\ngamma\n");
    }

    #[test]
    fn adding_a_word_twice_records_it_once() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "alpha\n").expect("written");

        append(&Persistence::owned(), &path, "alpha").expect("written");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "alpha\n");
    }

    #[test]
    fn a_word_list_that_does_not_exist_yet_is_created() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("new.words");

        append(&Persistence::owned(), &path, "alpha").expect("written");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "alpha\n");
    }

    #[test]
    fn a_blank_line_between_groups_of_words_stays_where_the_author_put_it() {
        // An interior blank line is not an entry: a file somebody arranged into groups must not be
        // reflowed by a quick-fix keystroke.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "# ours\nalpha\n\n# theirs\ngamma\n").expect("written");

        append(&Persistence::owned(), &path, "beta").expect("written");

        assert_eq!(
            fs::read_to_string(&path).expect("read back"),
            "# ours\nalpha\n\n# theirs\nbeta\ngamma\n"
        );
    }

    #[test]
    fn remembering_preserves_labeled_groups_crlf_and_a_missing_final_newline() {
        let existing = "# first\r\nalpha\r\n\r\n# second\r\nbeta";

        assert_eq!(insert(existing, "delta"), "# first\r\nalpha\r\n\r\n# second\r\nbeta\r\ndelta");
    }

    #[test]
    fn remembering_keeps_the_order_of_existing_equal_folding_entries() {
        let existing = "# words\nAlpha\nalpha\ngamma\n";

        assert_eq!(insert(existing, "ALPHA"), "# words\nAlpha\nalpha\nALPHA\ngamma\n");
    }

    #[test]
    fn a_legacy_temporary_name_does_not_collide_with_a_new_replacement() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "# ours\nalpha\ngamma\n").expect("written");

        fs::create_dir(path.with_extension("spellotron-new")).expect("created");

        append(&Persistence::owned(), &path, "beta").expect("a unique temporary file is used");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "# ours\nalpha\nbeta\ngamma\n");
    }

    #[test]
    fn a_word_list_that_cannot_be_read_is_not_mistaken_for_one_that_is_not_there() {
        // A list that is missing starts empty; a list that cannot be read is a different thing,
        // and treating the two alike would replace a file the user has with one holding one word.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::create_dir(&path).expect("created");

        let error = append(&Persistence::owned(), &path, "beta").expect_err("a directory cannot be read as a word list");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        assert!(temporary_files(&root).is_empty(), "nothing should have been written");
    }

    #[test]
    fn a_replacement_that_cannot_be_completed_takes_its_half_written_file_with_it() {
        // The new contents land in a sibling file first. If the rename then fails, that sibling is
        // rubbish sitting in the user's project, and it is in the directory they keep in version
        // control.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        // A file cannot be renamed over a directory, which fails after the sibling is written.
        let path = root.join("project.words");
        fs::create_dir(&path).expect("created");

        let error = Persistence::owned()
            .replace(&path, b"alpha\n")
            .expect_err("a directory cannot be replaced by a file");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        assert!(temporary_files(&root).is_empty(), "the half-written file was left behind: {error}");
    }

    #[test]
    fn concurrent_word_list_additions_are_serialized_and_preserve_both_words() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "alpha\n").expect("written");
        let persistence = Persistence::owned();
        let first_left = AtomicBool::new(false);

        let (first_locked_tx, first_locked_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let (second_resolved_tx, second_resolved_rx) = mpsc::channel();

        thread::scope(|scope| {
            let (persistence, path, first_left) = (&persistence, &path, &first_left);
            let first = scope.spawn(move || {
                append_after_lock(
                    || persistence.lock(path),
                    path,
                    "beta",
                    || {
                        first_locked_tx.send(()).expect("the coordinator is waiting");
                        release_first_rx.recv().expect("the first writer is released");
                        first_left.store(true, Ordering::SeqCst);
                    },
                )
            });

            first_locked_rx.recv().expect("the first writer acquired the lock");

            let second = scope.spawn(move || {
                let mut entered_early = false;
                // The first writer is released only once this one has finished resolving its lock
                // path, which reads the destination, so that resolution cannot overlap the
                // first writer replacing the file.
                let lock = || {
                    persistence.lock_after_resolving(path, || {
                        second_resolved_tx.send(()).expect("the coordinator is waiting");
                    })
                };
                append_after_lock(lock, path, "gamma", || {
                    entered_early = !first_left.load(Ordering::SeqCst);
                })
                .map(|()| entered_early)
            });

            second_resolved_rx.recv().expect("the second writer resolved its lock path");
            release_first_tx.send(()).expect("the first writer is waiting");
            first
                .join()
                .expect("the first writer did not panic")
                .expect("the first word was written");
            let entered_early = second
                .join()
                .expect("the second writer did not panic")
                .expect("the second word was written");
            assert!(
                !entered_early,
                "the second writer entered the read-modify-replace section before the first left it"
            );
        });

        assert_eq!(fs::read_to_string(path).expect("read back"), "alpha\nbeta\ngamma\n");
    }

    /// The hover explanation for the byte at `offset` in `source`, checked as `name`.
    fn hover(workspace: &mut Workspace, name: &str, source: &str, offset: usize) -> Option<cargo_spellotron_lsp::HoverExplanation> {
        let root = workspace.root().to_owned();

        workspace.explain(&root.join(name), source, offset)
    }

    /// The byte offset of `needle` in `source`.
    fn at(source: &str, needle: &str) -> usize {
        source.find(needle).expect("the needle is in the source")
    }

    #[test]
    fn hovering_a_misspelled_word_explains_it_and_marks_exactly_the_word() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let source = "// the qiuck fox\n";

        let explanation = hover(&mut workspace, "lib.rs", source, at(source, "qiuck")).expect("a checked word is explained");

        assert!(explanation.contents.contains("qiuck"), "{}", explanation.contents);
        assert!(explanation.contents.contains("would be reported"), "{}", explanation.contents);

        let start = source.find("qiuck").expect("the word is there");
        assert_eq!(explanation.span.start, start);
        assert_eq!(explanation.span.end, start + "qiuck".len());
    }

    #[test]
    fn hovering_an_accepted_word_explains_why_it_is_accepted() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation = hover(&mut workspace, "lib.rs", "// the quick fox\n", at("// the quick fox\n", "quick"))
            .expect("accepted words are explained too");

        assert!(explanation.contents.contains("is accepted"), "{}", explanation.contents);
        assert!(explanation.contents.contains("the dictionary knows it"), "{}", explanation.contents);
    }

    #[test]
    fn hovering_a_forbidden_word_names_the_policy_that_forbids_it() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\nforbidden = [\"fox\"]\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation =
            hover(&mut workspace, "lib.rs", "// the fox\n", at("// the fox\n", "fox")).expect("a forbidden word is explained");

        assert!(explanation.contents.contains("the project forbids it"), "{}", explanation.contents);
    }

    #[test]
    fn hovering_a_replaced_word_names_what_to_write_instead() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\nreplacements = { fox = \"vixen\" }\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation = hover(&mut workspace, "lib.rs", "// the fox\n", at("// the fox\n", "fox")).expect("a replaced word is explained");

        assert!(
            explanation.contents.contains("replaces it with `vixen`"),
            "{}",
            explanation.contents
        );
    }

    #[test]
    fn hovering_a_skipped_word_names_the_rule_and_its_setting() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation =
            hover(&mut workspace, "lib.rs", "// see utf8 here\n", at("// see utf8 here\n", "utf8")).expect("a skipped word is explained");

        assert!(explanation.contents.contains("it contains a digit"), "{}", explanation.contents);
        assert!(explanation.contents.contains("skip-words-with-digits"), "{}", explanation.contents);
    }

    #[test]
    fn hovering_where_no_checked_word_sits_explains_nothing() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        // Offset zero is the comment marker, which is not a checked word.
        assert!(workspace.explain(&root.join("lib.rs"), "// the qiuck fox\n", 0).is_none());
    }

    #[test]
    fn hovering_an_undecorated_code_word_explains_nothing() {
        // A bare use in code is not a declaration, so the checker never reads it and there is
        // nothing to explain — the same words the editor leaves unsquiggled.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        assert!(
            hover(
                &mut workspace,
                "lib.rs",
                "fn run() { let value = qiuck; }\n",
                at("fn run() { let value = qiuck; }\n", "qiuck")
            )
            .is_none()
        );
    }

    #[test]
    fn a_rust_file_accepts_a_word_with_a_line_comment_directive() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");

        let insertion = workspace
            .ignore_directive(&path, "fn main() {}\n", Some("qiuck"))
            .expect("a rust file can carry a directive");

        assert_eq!(insertion.at, 0);
        assert_eq!(insertion.text, "// spellotron:ignore-file qiuck\n");

        let bare = workspace
            .ignore_directive(&path, "fn main() {}\n", None)
            .expect("a bare directive excludes the file");
        assert_eq!(bare.text, "// spellotron:ignore-file\n");
    }

    #[test]
    fn a_markdown_file_hides_a_directive_in_an_html_comment() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");

        let insertion = workspace
            .ignore_directive(&root.join("README.md"), "# Title\n", Some("qiuck"))
            .expect("markdown can carry a directive");

        assert_eq!(insertion.text, "<!-- spellotron:ignore-file qiuck -->\n");
    }

    #[test]
    fn a_directive_goes_after_a_shebang_rather_than_before_it() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");
        let source = "#!/bin/sh\necho hi\n";

        let insertion = workspace
            .ignore_directive(&root.join("script.sh"), source, None)
            .expect("a shell script can carry a directive");

        assert_eq!(insertion.at, "#!/bin/sh\n".len());
        assert_eq!(insertion.text, "# spellotron:ignore-file\n");
    }

    #[test]
    fn strict_json_has_no_safe_directive_but_json_with_comments_does() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");

        for strict in ["package.json", "data.JSON"] {
            assert!(
                workspace.ignore_directive(&root.join(strict), "{}\n", Some("qiuck")).is_none(),
                "{strict}"
            );
            assert!(workspace.ignore_directive(&root.join(strict), "{}\n", None).is_none(), "{strict}");
        }

        let insertion = workspace
            .ignore_directive(&root.join("settings.jsonc"), "{}\n", None)
            .expect("JSON with comments can carry a directive");
        assert_eq!(insertion.text, "// spellotron:ignore-file\n");
    }

    #[test]
    fn a_file_of_an_unknown_kind_has_no_safe_directive() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");

        assert!(workspace.ignore_directive(&root.join("data.unknownext"), "x\n", None).is_none());
    }

    #[test]
    fn regression_a_correction_that_would_break_its_literal_is_not_offered_as_a_quick_fix() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[options]\nscope = [\"prose\", \"string\"]\n\
             [vocabulary]\ncorrections = { dont = \"don't\" }\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        let literal = issues(&mut workspace, "lib.py", "message = 'dont'\n");
        let prose = issues(&mut workspace, "notes.txt", "dont\n");

        assert_eq!(literal.len(), 1, "the finding is still reported");
        assert!(literal[0].suggestions.is_empty(), "{:?}", literal[0].suggestions);
        assert_eq!(prose[0].suggestions, ["don't"]);
    }

    #[test]
    fn regression_a_file_the_configuration_excludes_gets_no_editor_diagnostics() {
        let (_guard, root) = project();
        let before = workspace(&root).expect("the project is usable");
        let exclusion = before
            .exclude_via_config(&root.join("notes.txt"), &|_| None)
            .expect("a configuration exclusion is offered");
        fs::write(&exclusion.path, &exclusion.contents).expect("written");

        let mut after = workspace(&root).expect("the edited project is still usable");

        assert_eq!(issues(&mut after, "notes.txt", "the qiuck fox\n").len(), 0);
        assert!(after.explain(&root.join("notes.txt"), "the qiuck fox\n", 4).is_none());
        assert_eq!(issues(&mut after, "kept.txt", "the qiuck fox\n").len(), 1);
    }

    #[test]
    fn a_file_with_no_safe_directive_is_excluded_through_the_configuration() {
        let (_guard, root) = project();
        let first = workspace(&root).expect("the project is usable");

        let exclusion = first
            .exclude_via_config(&root.join("data.bin"), &|_| None)
            .expect("a configuration exclusion is offered");

        assert_eq!(exclusion.path, root.join("spellotron.toml"));
        assert!(exclusion.contents.contains("data.bin"), "{}", exclusion.contents);
        assert!(exclusion.source.contains("[dictionary]"), "the current text is carried");

        // A configuration open in the editor is edited as the buffer, not as the file on disk.
        let config = root.join("spellotron.toml");
        let buffer = "[files]\nexclude = [\"keep.txt\"]\n";
        let unsaved = first
            .exclude_via_config(&root.join("data.bin"), &|path| (path == config.as_path()).then_some(buffer))
            .expect("the open buffer can be excluded from");
        assert_eq!(unsaved.source, buffer);
        assert!(
            unsaved.contents.contains("keep.txt") && unsaved.contents.contains("data.bin"),
            "{}",
            unsaved.contents
        );

        // The proposed text is valid configuration, and excluding the same file again changes
        // nothing and is not offered.
        let _parsed = config::parse(camino::Utf8Path::new("spellotron.toml"), &exclusion.contents).expect("the edit parses");
        fs::write(root.join("spellotron.toml"), &exclusion.contents).expect("written");
        let edited = workspace(&root).expect("the edited project is still usable");
        assert!(edited.exclude_via_config(&root.join("data.bin"), &|_| None).is_none());
    }

    #[test]
    fn an_excluded_file_name_holding_glob_syntax_excludes_exactly_that_file() {
        for (name, neighbour) in [("docs/[id].md", "docs/i.md"), ("a[b.md", "ab.md"), ("x{y,z}*?.md", "xy*?.md")] {
            let contents = with_exclusion("", &super::exact_glob(camino::Utf8Path::new(name))).expect("the exclusion is offered");
            let mut layers = config::Layers::new();
            layers.push(
                config::Source::Project(Utf8PathBuf::from("spellotron.toml")),
                config::parse(camino::Utf8Path::new("spellotron.toml"), &contents).expect("the edit parses"),
            );
            let resolved = layers.resolve(None).expect("the edited configuration loads");
            let filter = crate::discover::Filter::new(&resolved.config).expect("the exclusion compiles");

            assert!(!filter.admits(camino::Utf8Path::new(name)), "{name}: {contents}");
            assert!(filter.admits(camino::Utf8Path::new(neighbour)), "{neighbour}: {contents}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_exclusion_written_on_windows_uses_portable_separators() {
        assert_eq!(super::exact_glob(camino::Utf8Path::new(r"docs\notes.md")), "docs/notes.md");
    }

    #[cfg(unix)]
    #[test]
    fn an_exclusion_for_a_unix_name_holding_a_backslash_matches_it_literally() {
        let glob = globset::Glob::new(&super::exact_glob(camino::Utf8Path::new(r"docs/a\nb.md")))
            .expect("the glob compiles")
            .compile_matcher();

        assert!(glob.is_match(r"docs/a\nb.md"));
        assert!(!glob.is_match("docs/anb.md"));
    }

    #[test]
    fn exclusions_and_directives_that_cannot_be_written_are_not_offered() {
        let (_guard, root) = project();
        let started = workspace(&root).expect("the project is usable");

        for source in ["[files\n", "files = 1\n", "[files]\nexclude = \"x\"\n", "[files]\nexclude = [1]\n"] {
            assert_eq!(with_exclusion(source, "data.bin"), None, "{source}");
        }

        fs::write(root.join("spellotron.toml"), [0xff, 0xfe]).expect("written");
        assert!(started.exclude_via_config(&root.join("data.bin"), &|_| None).is_none());
        fs::remove_file(root.join("spellotron.toml")).expect("removed");
        assert!(started.exclude_via_config(&root.join("data.bin"), &|_| None).is_none());
    }

    #[test]
    fn a_root_that_cannot_be_confined_fails_startup_and_reload() {
        let (_guard, root) = project();
        let mut started = workspace(&root).expect("the project is usable");
        let elsewhere = TempDir::new().expect("a temporary directory");
        let dangling = Utf8PathBuf::from_path_buf(elsewhere.path().join("dangling")).expect("a UTF-8 path");
        crate::test_links::symlink_dir(elsewhere.path().join("missing"), &dangling);

        assert!(matches!(workspace(&dangling), Err(Error::Io { path, .. }) if path == dangling));
        started.discovery.directory = Some(dangling.clone());
        assert!(matches!(started.reload(), Err(Error::Io { path, .. }) if path == dangling));
    }

    #[test]
    fn general_settings_that_cannot_be_resolved_or_compiled_fail_startup_and_reload() {
        let (_guard, root) = project();
        let mut started = workspace(&root).expect("the project is usable");
        let config = root.join("spellotron.toml");
        let valid = fs::read_to_string(&config).expect("read");

        fs::write(&config, format!("{valid}[files]\nexclude = [\"{}*\"]\n", "?".repeat(200_000))).expect("written");
        assert!(matches!(workspace(&root), Err(Error::Setting { key, .. }) if key == "files.exclude"));
        assert!(matches!(started.reload(), Err(Error::Setting { key, .. }) if key == "files.exclude"));

        // An override covering the root gives priming a language, so only the general settings,
        // which have none, fail.
        let without_language = format!(
            "{}[[overrides]]\npaths = [\"**\"]\n[overrides.dictionary]\nlanguage = [\"en_US\"]\n",
            valid.replace("[dictionary]\n", "[dictionary]\nlanguage = []\n")
        );
        fs::write(&config, without_language).expect("written");
        assert!(matches!(workspace(&root), Err(Error::Setting { key, .. }) if key == "dictionary.language"));
        assert!(matches!(started.reload(), Err(Error::Setting { key, .. }) if key == "dictionary.language"));
    }

    #[test]
    fn reloading_adopts_a_new_exclusion() {
        let (_guard, root) = project();
        let mut started = workspace(&root).expect("the project is usable");
        let config = root.join("spellotron.toml");
        let valid = fs::read_to_string(&config).expect("read");
        assert_eq!(issues(&mut started, "notes.md", "the qiuck fox\n").len(), 1);

        fs::write(&config, format!("{valid}[files]\nexclude = [\"notes.md\"]\n")).expect("written");
        started.reload().expect("the edited configuration is usable");

        assert_eq!(issues(&mut started, "notes.md", "the qiuck fox\n").len(), 0);
    }

    #[test]
    fn a_file_outside_the_project_is_checked_and_explained_by_its_own_name() {
        let (_guard, root) = project();
        let mut started = workspace(&root).expect("the project is usable");
        let outside = root.parent().expect("a temporary directory has a parent");
        let source = "the qiuck fox\n";

        assert_eq!(issues(&mut started, outside.join("elsewhere.md").as_str(), source).len(), 1);
        assert!(
            hover(
                &mut started,
                outside.join("elsewhere.unknownext").as_str(),
                source,
                at(source, "qiuck")
            )
            .is_none()
        );
    }

    #[test]
    fn invalid_settings_or_an_escaping_root_fail_startup_and_reload() {
        let (_guard, root) = project();
        let mut started = workspace(&root).expect("the project is usable");
        let config = root.join("spellotron.toml");
        let valid = fs::read_to_string(&config).expect("read");

        fs::write(&config, format!("{valid}[options]\nskip-patterns = [\"(\"]\n")).expect("written");
        assert!(matches!(workspace(&root), Err(Error::Setting { key, .. }) if key == "options.skip-patterns"));
        assert!(matches!(started.reload(), Err(Error::Setting { key, .. }) if key == "options.skip-patterns"));

        fs::write(&config, valid.replace("project.words", "../outside.words")).expect("written");
        assert!(matches!(started.reload(), Err(Error::Setting { key, .. }) if key == "vocabulary.word-files"));

        fs::write(&config, &valid).expect("written");
        let escaping = Utf8PathBuf::from("/../outside");
        let escapes = |error: &Error| matches!(error, Error::Io { source, .. } if source.to_string() == "path escapes its filesystem root");
        assert!(Workspace::new(&options(&escaping), Persistence::owned()).is_err_and(|error| escapes(&error)));
        started.discovery.directory = Some(escaping);
        assert!(started.reload().is_err_and(|error| escapes(&error)));
    }

    #[test]
    fn reloading_adopts_the_new_root_and_word_list_and_forgets_earlier_failures() {
        let guard = TempDir::new().expect("a temporary directory");
        let top = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let child = top.join("child");
        fs::create_dir(&child).expect("created");
        fs::write(top.join("en_US.aff"), AFF).expect("written");
        fs::write(top.join("en_US.dic"), DIC).expect("written");
        let mut started = workspace(&child).expect("a directory without configuration is usable");
        assert_eq!(started.root(), child);
        assert_eq!(started.word_file, None);
        started.unusable.push(Config::default());
        started.unusable_paths.push(child.join("lib.rs"));

        fs::write(top.join("other.words"), "").expect("written");
        fs::write(
            top.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"other.words\"]\n",
        )
        .expect("written");
        started.reload().expect("the new configuration is usable");

        assert_eq!(started.root(), top);
        assert!(
            started.word_file.as_ref().is_some_and(|path| path.ends_with("other.words")),
            "{:?}",
            started.word_file
        );
        assert_eq!(started.unusable, Vec::<Config>::new());
        assert_eq!(started.unusable_paths, Vec::<Utf8PathBuf>::new());
    }

    #[test]
    fn hover_covers_exactly_the_word_and_survives_an_unresolvable_configuration() {
        let (_guard, root) = project();
        let mut started = workspace(&root).expect("the project is usable");
        let source = "// the qiuck fox\n";
        let start = at(source, "qiuck");

        assert!(hover(&mut started, "lib.rs", source, start - 1).is_none());
        let last = hover(&mut started, "lib.rs", source, start + "qiuck".len() - 1).expect("the last byte is in the word");
        assert_eq!(last.span.start, start);
        assert!(hover(&mut started, "notes.unknownext", source, start).is_none());

        let valid = fs::read_to_string(root.join("spellotron.toml")).expect("read");
        fs::write(root.join("spellotron.toml"), valid.replace("project.words", "../outside.words")).expect("written");
        let _error = started.reload().expect_err("the new configuration is unusable");
        assert!(hover(&mut started, "lib.rs", source, start).is_some());

        started.root = root.join("removed");
        assert!(hover(&mut started, "lib.rs", source, start).is_some());
    }

    #[test]
    fn provenance_applies_the_files_overrides_and_falls_back_when_configuration_breaks() {
        let (_guard, root) = project();
        let valid = fs::read_to_string(root.join("spellotron.toml")).expect("read");
        fs::write(
            root.join("spellotron.toml"),
            format!("{valid}[[overrides]]\npaths = [\"*.rs\"]\n[overrides.options]\nmin-length = 8\n"),
        )
        .expect("written");
        let mut started = workspace(&root).expect("the project is usable");
        let file = root.join("lib.rs");

        assert_eq!(min_length_for(&started, &file), "8");

        // A hover names the settings the diagnostics are using, which an edit on disk does not
        // change until the workspace reloads.
        let configured = fs::read_to_string(root.join("spellotron.toml")).expect("read");
        fs::write(root.join("spellotron.toml"), configured.replace("min-length = 8", "min-length = 6")).expect("written");
        assert_eq!(min_length_for(&started, &file), "8");
        started.reload().expect("the edited configuration is usable");
        assert_eq!(min_length_for(&started, &file), "6");

        let mut broken = config::Layers::new();
        broken.push(
            config::Source::Project(root.join("spellotron.toml")),
            toml::from_str("[[overrides]]\npaths = ['[']\n").expect("parsed"),
        );
        started.profile = crate::profile::Layered::new(&broken, root.clone()).expect("selectors compile without failing the plan");
        let _error = started.provenance_for(&file).expect_err("the selector cannot be matched");
        let (fallback_root, fallback) = started.provenance(&file);
        assert_eq!(fallback_root, root);
        assert!(fallback.is_empty(), "{fallback:?}");
    }

    fn min_length_for(workspace: &Workspace, file: &Utf8Path) -> String {
        let (_root, explanations) = workspace.provenance(file);

        explanations
            .into_iter()
            .find(|explanation| explanation.key == "options.min-length")
            .expect("every setting is explained")
            .value
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn temporary_files(root: &Utf8PathBuf) -> Vec<String> {
        fs::read_dir(root)
            .expect("the directory is readable")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(".project.words.spellotron-"))
            .filter(|name| !name.ends_with("-lock"))
            .collect()
    }
}

#[cfg(test)]
mod service_regressions {
    use super::*;

    #[test]
    fn directives_follow_indented_processing_instructions_and_unterminated_headers() {
        for source in ["<?xml version='1.0'?>", "  <?php", "#!/bin/sh"] {
            assert_eq!(directive_offset(source), source.len(), "{source}");
        }
        assert_eq!(directive_offset("  <?php\nbody"), 8);
        assert_eq!(directive_offset("plain text\nbody"), 0);
    }

    #[test]
    fn workspace_hover_capability_produces_an_explanation_without_host_configuration() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services");
        let mut workspace = Workspace {
            root: root.clone(),
            discovery: CommonArgs {
                config: None,
                directory: Some(root.clone()),
                no_user_config: true,
                color: commands::ColorMode::Auto,
            },
            profile: Layered::new(&crate::config::Layers::new(), root.clone()).unwrap(),
            filter: discover::Filter::new(&Config::default()).unwrap(),
            word_file: None,
            notice: None,
            unusable: Vec::new(),
            unusable_paths: Vec::new(),
            scratch: run::EditorScratch::default(),
            persistence: Persistence::owned(),
        };
        assert!(workspace.supports_hover());
        assert!(workspace.explain(&root.join("first.txt"), "word", 1).is_some());
        let confined = ProjectRoot::new(&root).unwrap();
        let error = remember_word_file(&confined, Utf8Path::new("../outside"), &root, "word").unwrap_err();
        assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
    }
}
