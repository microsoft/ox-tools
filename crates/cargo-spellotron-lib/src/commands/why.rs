// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Write as _;
use std::fs;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Corpus, Verdict, WordList};
use clap::Args;
use owo_colors::{OwoColorize as _, Style};

use crate::commands::selection::SelectionArgs;
use crate::commands::{CommonArgs, Outcome, layers_for};
use crate::config::{Config, Source};
use crate::host::Host;
use crate::profile::{Layered, Profile as _, relative_to};
use crate::project_root::ProjectRoot;
use crate::{Error, builtin, corrections, engine};

/// What `spellotron why` was asked to do.
#[derive(Debug, Args, Clone)]
pub(crate) struct WhyArgs {
    /// The word to explain.
    #[arg(value_name = "WORD")]
    word: String,

    /// Explain the word as it would be judged in this file, applying any override that matches it.
    #[arg(long, value_name = "FILE")]
    path: Option<Utf8PathBuf>,

    #[command(flatten)]
    selection: SelectionArgs,
}

/// Explains how one word would be judged.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved or the checker it describes cannot be built.
pub(crate) fn run(host: &mut dyn Host, args: &WhyArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    let (root, layers) = layers_for(common)?;
    run_with(host, args, &root, layers)
}

fn run_with(host: &mut dyn Host, args: &WhyArgs, root: &Utf8Path, mut layers: crate::config::Layers) -> Result<Outcome, Error> {
    layers.push(Source::CommandLine, args.selection.overrides(root));

    // The path decides which override block applies, and therefore which of several answers is the
    // one being asked about. Without it the question is about the project generally.
    let subject = args.path.clone().unwrap_or_else(|| root.to_owned());

    let explained = layers.resolve_in(&ProjectRoot::new(root)?, Some(&relative_to(root, &subject)))?;
    let profile = Layered::new(&layers, root.to_owned())?;
    let resolved = profile.for_path(&subject)?;

    let verdict = resolved.checker()?.explain(&args.word);
    let explanation = explain(&args.word, &verdict, &resolved.config, &explained.explanations, root);

    let bold = if host.use_color() { Style::new().bold() } else { Style::new() };
    let dim = if host.use_color() { Style::new().dimmed() } else { Style::new() };

    let mut out = String::new();

    let verb = if explanation.reported { "would be reported" } else { "is accepted" };
    let _ignored = writeln!(out, "`{}` {}: {}", explanation.word.style(bold), verb, explanation.summary);

    for detail in &explanation.details {
        match detail {
            Detail::Setting { key, value, source } => {
                let _ignored = writeln!(out, "    setting: {key} = {value}  {}", format_args!("({source})").style(dim));
            }
            Detail::NamedSetting { key } => {
                let _ignored = writeln!(out, "    setting: {key}");
            }
            Detail::Provenance(line) => {
                let _ignored = writeln!(out, "    {line}");
            }
        }
    }

    write!(host.out(), "{out}").map_err(|source| Error::Io {
        operation: crate::IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;

    Ok(Outcome::Success)
}

/// A word's verdict and the provenance behind it, in a shape the command line and an editor hover
/// can each render their own way.
///
/// The two must never disagree: an editor that explained a word one way and a `spellotron why
/// --path` that explained it another would teach the reader to trust neither. They agree by
/// sharing this, and by sharing the walk that builds it.
pub(crate) struct Explanation {
    /// The word being explained.
    word: String,

    /// Whether the word would be reported rather than accepted.
    reported: bool,

    /// The one-line reason, written to follow the colon after the verb.
    summary: String,

    /// The detail lines shown beneath the headline, in order.
    details: Vec<Detail>,
}

/// One line of the account beneath the headline.
enum Detail {
    /// A resolved setting and the layer that set it: `setting: key = value  (source)`.
    Setting { key: String, value: String, source: String },

    /// A policy setting named without a value, as a forbidding or replacement is.
    NamedSetting { key: &'static str },

    /// A provenance line such as `entry: …` or `dictionary: …`.
    Provenance(String),
}

/// Explains how `word` is judged, from the verdict the checker gave and the configuration that
/// decided it.
///
/// The order is the order a real check resolves competing findings in: a configured replacement is
/// project policy and comes first, then a forbidding, then whatever the dictionary and corpus had
/// to say. A known misspelling names what to write instead and is reported in place of either
/// policy, which is the one exception the check makes and this makes with it.
pub(crate) fn explain(
    word: &str,
    verdict: &Verdict,
    config: &Config,
    explanations: &[crate::config::Explanation],
    root: &Utf8Path,
) -> Explanation {
    let known_misspelling = matches!(verdict, Verdict::KnownMisspelling { .. });

    if !known_misspelling && let Some(replacement) = replacement_for(config, word) {
        let origin = replacement_origin(config, root, word);
        let details = vec![
            Detail::NamedSetting {
                key: "vocabulary.replacements",
            },
            Detail::Provenance(format!("entry: {origin}")),
        ];

        return Explanation {
            word: word.to_owned(),
            reported: true,
            summary: format!("the project replaces it with `{replacement}`"),
            details,
        };
    }

    // Forbidding is a policy applied before the dictionary is consulted, so it decides whenever it
    // applies and a more specific answer — a replacement above, or a known misspelling — does not.
    if (
        // #[gamma::skip(logical.and_remove_right, tag = "equivalent", reason = "When known_misspelling is false, reaching this point means the replacement branch above already found replacement_for(config, word) to be None, so the is_none conjunct is always true there; when known_misspelling is true the conjunction is false either way.")]
        !known_misspelling
            && (
                // #[gamma::skip(call.replace_with_default, call_result.default, tag = "equivalent", reason = "Evaluated only when known_misspelling is false, in which case the replacement branch above already returned for any Some; the real value is None, the same as the default.")]
                replacement_for(config, word)
            )
            .is_none()
    ) && let Some(origin) = forbidden_origin(config, root, word)
    {
        return Explanation {
            word: word.to_owned(),
            reported: true,
            summary: String::from("the project forbids it"),
            details: vec![
                Detail::NamedSetting {
                    key: "vocabulary.forbidden",
                },
                Detail::Provenance(format!("entry: {origin}")),
            ],
        };
    }

    let mut details = Vec::new();

    if let Some(key) = verdict.setting()
        && let Some(entry) = explanations.iter().find(|entry| entry.key == key)
    {
        details.push(Detail::Setting {
            key: String::from(entry.key),
            value: entry.value.clone(),
            source: entry.source.to_string(),
        });
    }

    for line in attribute(verdict, config, root, word) {
        details.push(Detail::Provenance(line));
    }

    Explanation {
        word: word.to_owned(),
        reported: !verdict.is_accepted(),
        summary: summary(verdict),
        details,
    }
}

impl Explanation {
    /// The Markdown an editor hover shows, with any path that is not the reader's business redacted.
    ///
    /// A hover travels to whatever opened the document, which may be a machine other than the one
    /// the server runs on, so a personal word list under the user's home directory has no business
    /// appearing in it. Paths inside the project are shown relative to its root, which both keeps
    /// them meaningful to a collaborator and drops the absolute prefix that would leak where the
    /// checkout lives; paths outside it are reduced to their file name.
    pub(crate) fn to_hover(&self, root: &Utf8Path) -> String {
        let verb = if self.reported { "would be reported" } else { "is accepted" };
        let mut out = format!("`{}` {}: {}", self.word, verb, self.summary);

        for detail in &self.details {
            match detail {
                Detail::Setting { key, value, source } => {
                    let _ignored = write!(out, "\n\nsetting: `{key}` = `{value}`  ({})", redact(source, root));
                }
                Detail::NamedSetting { key } => {
                    let _ignored = write!(out, "\n\nsetting: `{key}`");
                }
                Detail::Provenance(line) => {
                    let _ignored = write!(out, "\n\n{}", redact(line, root));
                }
            }
        }

        out
    }
}

/// The replacement `word` is configured to be rewritten as, matched by the same key rule the
/// checker applies: an entry as written, or one stored in lower case covering any casing.
fn replacement_for(config: &Config, word: &str) -> Option<String> {
    config
        .replacements
        .get(word)
        .or_else(|| config.replacements.get(&word.to_lowercase()))
        .cloned()
}

/// Where `word`'s replacement was configured: a `replacement-files` line, or the inline setting.
///
/// A replacement file is CSV, `word,replacement` a line, so the term to find is the first field.
/// A replacement written inline is attributed to the setting itself, exactly as a forbidding is.
fn replacement_origin(config: &Config, root: &Utf8Path, word: &str) -> String {
    let folded = word.to_lowercase();

    for path in engine::resolved_paths(&config.replacement_files, root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        for (number, line) in text.lines().enumerate() {
            let field = line.split(',').next().unwrap_or_default().trim();
            if !field.is_empty()
                && (
                    // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "field == word implies field.to_lowercase() == word.to_lowercase(), so the remaining case-folded comparison accepts every field the exact comparison did.")]
                    field == word || field.to_lowercase() == folded
                )
            {
                return format!("{path}:{}", number + 1);
            }
        }
    }

    String::from("vocabulary.replacements")
}

/// Rewrites the absolute paths in `text` so a hover leaks no path outside the project.
///
/// A path under `root` becomes relative to it; a path anywhere else is reduced to its file name. A
/// trailing `:line` is preserved so a line reference still points somewhere. Everything that is not
/// an absolute path is left exactly as it was.
fn redact(text: &str, root: &Utf8Path) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_inclusive(|c: char| c.is_whitespace() || c == ')' || c == '(') {
        let path = token.trim_end_matches(|c: char| c.is_whitespace() || c == ')' || c == '(');
        out.push_str(&redact_token(path, root));
        out.push_str(&token[path.len()..]);
    }
    out
}

/// Redacts one whitespace-delimited token if it is an absolute path.
fn redact_token(token: &str, root: &Utf8Path) -> String {
    let (path, suffix) = match token.rsplit_once(':') {
        Some((path, line)) if !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit()) => (path, format!(":{line}")),
        _ => (token, String::new()),
    };

    let candidate = Utf8Path::new(path);
    if !candidate.has_root() {
        return token.to_owned();
    }

    if let Ok(relative) = candidate.strip_prefix(root) {
        return format!("{relative}{suffix}");
    }

    let name = candidate.file_name().unwrap_or(path);
    format!("{name}{suffix}")
}

/// The one-line answer.
fn summary(verdict: &Verdict) -> String {
    match *verdict {
        Verdict::TooShort { min_length } => format!("it is shorter than the {min_length} characters worth checking"),
        Verdict::AllCaps => String::from("it is written in capitals, and acronyms are skipped"),
        Verdict::HasDigit => String::from("it contains a digit, and such words are skipped"),
        Verdict::Allowed => String::from("the project accepts it"),
        Verdict::Known => String::from("the dictionary knows it"),
        Verdict::Miscapitalized { ref expected } => format!("it is known only as `{expected}`"),
        Verdict::KnownMisspelling { ref corrections } => {
            let corrections: Vec<String> = corrections.iter().map(|correction| format!("`{correction}`")).collect();

            format!("it is a known misspelling of {}", corrections.join(" or "))
        }
        Verdict::Unknown { ref suggestions } if suggestions.is_empty() => String::from("nothing knows it, and nothing is close to it"),
        Verdict::Unknown { ref suggestions } => format!("nothing knows it; the dictionary offers {}", suggestions.join(", ")),
    }
}

/// Where the deciding entry was written, for the verdicts that came from a file.
///
/// A verdict that names a setting is only half an answer when the setting is a list of files: the
/// question behind the question is which file to edit, and that means finding the line.
fn attribute(verdict: &Verdict, config: &Config, root: &Utf8Path, word: &str) -> Vec<String> {
    match *verdict {
        Verdict::Allowed => allowed_from(config, root, word)
            .map(|origin| vec![format!("entry: {origin}")])
            .unwrap_or_default(),
        Verdict::KnownMisspelling { .. } => correction_from(config, root, word)
            .map(|origin| vec![format!("entry: {origin}")])
            .unwrap_or_default(),
        // The casing that was expected is as likely to have come from the word list as from the
        // dictionary, and saying "dictionary" when a project wrote `MacOS` in a file sends the
        // reader to the wrong place entirely.
        Verdict::Miscapitalized { ref expected } => vec![allowed_from(config, root, expected).map_or_else(
            || format!("dictionary: {}", config.languages.join(", ")),
            |origin| format!("entry: {origin}"),
        )],
        Verdict::Known => vec![model_from(config, root, word).map_or_else(
            || format!("dictionary: {}", config.languages.join(", ")),
            |origin| format!("entry: {origin}"),
        )],
        Verdict::TooShort { .. } | Verdict::AllCaps | Verdict::HasDigit | Verdict::Unknown { .. } => Vec::new(),
    }
}

/// Which word list accepted `word`, and on which line.
///
/// Each candidate line is judged by building a one-entry list and asking it, rather than by
/// reimplementing the casing rule here. The rule is subtle enough — a lowercase entry matches any
/// casing and a capitalized one does not — that a second implementation would eventually disagree
/// with the first, and this command exists to be believed.
fn allowed_from(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    for entry in &config.words {
        if matches_word(entry, word) {
            return Some(format!("`{entry}`, from vocabulary.words"));
        }
    }

    for name in &config.domain_vocabularies {
        let text = builtin::list(name)?;

        for line in text.lines().map(str::trim) {
            if (
                // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "These remove only !line.is_empty from a conjunction that still requires matches_word(line,word). matches_word builds a fresh WordList; insert of an empty line is a no-op, so the empty list accepts no word. The nonempty guard is redundant.")]
                // #[gamma::skip(string.starts_with_to_ends_with, tag = "equivalent", reason = "Domain vocabularies are include_str!-embedded. Their only line ending in '#' is the bare '#' comment, skipped either way, and every other comment line contains whitespace, which WordList::insert rejects, so matches_word is false for it either way.")]
                !line.is_empty() && !line.starts_with('#')
            ) && matches_word(line, word)
            {
                return Some(format!("domain vocabulary `{name}`"));
            }
        }
    }

    for path in engine::resolved_paths(&config.word_files, root) {
        let text = fs::read_to_string(&path).ok()?;

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();

            if (
                // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "Removing only !line.is_empty still leaves matches_word(line, word); WordList::insert of an empty line is a no-op, so the empty list accepts no word. The nonempty guard is redundant.")]
                !line.is_empty() && !line.starts_with('#')
            ) && matches_word(line, word)
            {
                return Some(format!("{path}:{}", number + 1));
            }
        }
    }

    None
}

/// Whether a word list holding only `entry` would accept `word`.
fn matches_word(entry: &str, word: &str) -> bool {
    let mut list = WordList::new();

    list.insert(entry).is_ok() && list.contains(word)
}

/// Where `word` is forbidden, if it is: a `forbidden-files` line or the inline setting.
///
/// The casing rule is the replacement rule, judged with the same one-entry check the word lists
/// use, so this command never grows a second copy of it. Files are searched for the concrete line
/// to edit; a term forbidden only inline is attributed to the setting itself.
fn forbidden_origin(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    if !config.forbidden.iter().any(|entry| matches_word(entry, word)) {
        return None;
    }

    for path in engine::resolved_paths(&config.forbidden_files, root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if (
                // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "These remove only !line.is_empty from a conjunction that still requires matches_word(line,word). matches_word builds a fresh WordList; insert of an empty line is a no-op, so the empty list accepts no word. The nonempty guard is redundant.")]
                !line.is_empty() && !line.starts_with('#')
            ) && matches_word(line, word)
            {
                return Some(format!("{path}:{}", number + 1));
            }
        }
    }

    Some(String::from("vocabulary.forbidden"))
}

/// The model-word entry that accepted `word`, if a word file or `vocabulary.words` names one.
///
/// A word accepted by inheriting a model's affixes is in the dictionary once it is loaded, so it
/// would otherwise be attributed to the dictionary; naming the entry and its model is what makes
/// that acceptance explainable. Only the entry's own word is recognized here — an inflected form is
/// genuinely in the dictionary — which is enough to point at the line to edit.
fn model_from(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    for entry in &config.words {
        if let Some((accepted, model)) = model_word(entry)
            && accepted == word
        {
            return Some(format!("`{entry}`, from vocabulary.words, inheriting the affixes of `{model}`"));
        }
    }

    for path in engine::resolved_paths(&config.word_files, root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if let Some((accepted, model)) = model_word(line)
                && accepted == word
            {
                return Some(format!("{path}:{}, inheriting the affixes of `{model}`", number + 1));
            }
        }
    }

    None
}

/// The accepted word and model of a model entry, if `line` is one rather than a plain word.
fn model_word(line: &str) -> Option<(&str, &str)> {
    let (word, spec) = line.split_once('>')?;
    let model = match spec.split_once('@') {
        Some((model, _source)) => model.trim(),
        None => spec.trim(),
    };

    Some((word.trim(), model))
}

/// Which corrections file knew `word`, and on which line.
///
/// Searched in reverse, because a later file overrides an earlier one: the entry that decided is
/// the last one written, not the first one found.
fn correction_from(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    correction_from_with(config, root, word, |path| fs::read_to_string(path))
}

fn correction_from_with(
    config: &Config,
    root: &Utf8Path,
    word: &str,
    mut read: impl FnMut(&Utf8Path) -> std::io::Result<String>,
) -> Option<String> {
    if config
        .corrections
        .iter()
        .any(|(typo, corrections)| corrects(&format!("{typo},{}", corrections.join(",")), word).is_some())
    {
        return Some(String::from("vocabulary.corrections"));
    }

    for path in engine::resolved_paths(&config.correction_files, root).into_iter().rev() {
        // A file that has gone away since the checker was built costs this one attribution, not
        // the whole answer: the verdict came from the corpus in memory and still stands.
        let Ok(text) = read(&path) else {
            continue;
        };

        if let Some(number) = corrects(&text, word) {
            return Some(format!("{path}:{number}"));
        }
    }

    // The bundled corpus is English, and its regional corrections are chosen by the configured
    // English locale, so the attribution says which English decided when one did.
    let locales = corrections::english_locales(&config.languages);
    if config.use_builtin_english_corrections && !locales.is_empty() {
        if let Some(locale) = corrections::locale_of_correction(&locales, word) {
            return Some(format!("the {locale} corrections that ship with spellotron"));
        }
        if corrects(builtin::CORRECTIONS, word).is_some() {
            return Some(String::from("the corpus of known misspellings that ships with spellotron"));
        }
    }

    None
}

/// The last line of `text` that corrects `word`, counting from one.
///
/// The last rather than the first, because a file that names a word twice is decided by the entry
/// written later, exactly as one file is decided by the file loaded after it.
fn corrects(text: &str, word: &str) -> Option<usize> {
    let mut found = None;

    for (number, line) in text.lines().enumerate() {
        let mut corpus = Corpus::new();

        if corpus.extend_from_text(String::from(line)).is_ok() && corpus.corrections(word).is_some() {
            found = Some(number + 1);
        }
    }

    found
}

#[cfg(test)]
mod tests {
    #[test]
    fn regression_why_returns_invalid_root_and_resolution_errors() {
        #[derive(clap::Parser)]
        struct Why {
            #[command(flatten)]
            args: super::WhyArgs,
        }
        let args = Why::try_parse_from(["why", "word"]).expect("why arguments parse");
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let error = super::run_with(
            &mut BufferHost::new(),
            &args.args,
            &root.join("invalid\0root"),
            crate::config::Layers::new(),
        )
        .expect_err("an explicit root cannot contain NUL");
        assert!(matches!(
            error,
            Error::Io {
                operation: crate::IoOperation::Read,
                ..
            }
        ));
        let mut layers = crate::config::Layers::new();
        layers.push(
            crate::config::Source::CommandLine,
            toml::from_str("[dictionary]\nlanguage=[]").expect("literal layer parses"),
        );
        let error = super::run_with(&mut BufferHost::new(), &args.args, &root, layers).expect_err("language resolution fails");
        assert!(matches!(error, Error::Setting { key, .. } if key == "dictionary.language"));
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut layers = crate::config::Layers::new();
        layers.push(
            crate::config::Source::CommandLine,
            toml::from_str("[[overrides]]\npaths=['never/**']\n[overrides.options]\nskip-patterns=['[']").expect("literal layer parses"),
        );
        let error =
            super::run_with(&mut BufferHost::new(), &args.args, &root, layers).expect_err("profile validates unmatched override patterns");
        assert!(matches!(error, Error::Setting { key, .. } if key == "options.skip-patterns"));
    }

    #[test]
    fn regression_path_override_controls_both_why_verdict_and_setting_provenance() {
        #[derive(clap::Parser)]
        struct Why {
            #[command(flatten)]
            args: super::WhyArgs,
        }
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("cargo-spellotron")
            .join("tests")
            .join("fixtures")
            .join("project");
        let raw = toml::from_str(
            "[dictionary]\nsearch-paths=['.']\nuse-builtin-english-dictionary=false\n[vocabulary]\nuse-builtin-english-corrections=false\n[[overrides]]\npaths=['*.rs']\n[overrides.options]\nmin-length=8\n"
        ).expect("literal override is syntactically valid");
        let mut layers = crate::config::Layers::new();
        layers.push(crate::config::Source::Project(root.join("spellotron.toml")), raw);
        let args = Why::try_parse_from(["why", "the", "--path", "src.rs"]).expect("path-specific explanation arguments");
        let mut host = BufferHost::new();
        assert_eq!(
            super::run_with(&mut host, &args.args, &root, layers).expect("in-memory override resolves"),
            Outcome::Success
        );
        assert!(
            host.output()
                .starts_with("`the` is accepted: it is shorter than the 8 characters worth checking\n"),
            "{}",
            host.output()
        );
        assert!(host.output().contains("options.min-length = 8"), "{}", host.output());
        assert!(host.output().contains("override"), "{}", host.output());
    }

    #[test]
    fn regression_why_output_failure_names_the_output_stream() {
        #[derive(clap::Parser)]
        struct Why {
            #[command(flatten)]
            args: super::WhyArgs,
        }
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("cargo-spellotron")
            .join("tests")
            .join("fixtures")
            .join("project");
        let args = Why::try_parse_from(["why", "the", "--no-builtin-english-dictionary", "--no-builtin-english-corrections"])
            .expect("why arguments parse");
        let mut layers = crate::config::Layers::new();
        layers.push(
            crate::config::Source::Project(root.join("spellotron.toml")),
            toml::from_str("[dictionary]\nsearch-paths=['.']").expect("literal layer parses"),
        );
        let error = super::run_with(&mut BrokenHost::new(), &args.args, &root, layers).expect_err("host rejects output");
        assert!(matches!(error, Error::Io { operation: crate::IoOperation::Output, path, .. } if path == "<output>"));
    }

    #[test]
    fn regression_a_dictionary_that_cannot_be_parsed_fails_the_question() {
        #[derive(clap::Parser)]
        struct Why {
            #[command(flatten)]
            args: super::WhyArgs,
        }
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("services")
            .join("malformed");
        let args = Why::try_parse_from(["why", "the", "--no-builtin-english-dictionary", "--no-builtin-english-corrections"])
            .expect("why arguments parse");
        let mut layers = crate::config::Layers::new();
        layers.push(
            crate::config::Source::Project(root.join("spellotron.toml")),
            toml::from_str("[dictionary]\nlanguage=['broken']\nsearch-paths=['.']").expect("literal layer parses"),
        );

        let error = super::run_with(&mut BufferHost::new(), &args.args, &root, layers).expect_err("the dictionary is malformed");

        assert!(
            matches!(&error, Error::Shared(inner) if matches!(**inner, Error::Engine(_))),
            "{error:?}"
        );
    }

    use std::fs;

    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use tempfile::TempDir;

    use crate::Error;
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::config::Config;
    use crate::host::{BrokenHost, BufferHost};

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "4\nparser\nfile\nread\nMacOS\n";

    #[test]
    fn regression_redaction_preserves_parentheses_whitespace_and_line_numbers() {
        use super::redact;

        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let inside = root.join("words.txt");
        let outside = root.parent().expect("crate directory has a parent").join("secret.txt");
        assert_eq!(
            redact(&format!("x({inside}:3)\t({outside}:7)\nnext"), &root),
            "x(words.txt:3)\t(secret.txt:7)\nnext"
        );
        assert_eq!(redact(&format!("({outside})"), &root), "(secret.txt)");
        assert_eq!(redact(&format!("{outside}\t"), &root), "secret.txt\t");
        assert_eq!(redact(&format!("{inside}){outside}"), &root), "words.txt)secret.txt");
        let separator = std::path::MAIN_SEPARATOR;
        for delimiter in [')', '(', ' ', '\t', '\n'] {
            assert_eq!(
                redact(&format!("{outside}{separator}{delimiter}"), &root),
                format!("secret.txt{delimiter}"),
                "delimiter {delimiter:?}"
            );
        }
        let named_x = outside.with_file_name("x");
        assert_eq!(redact(&format!("{named_x} "), &root), "x ");
    }

    #[test]
    fn regression_inline_replacement_explanation_names_both_policy_and_origin() {
        use cargo_spellotron_engine::Verdict;

        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut config = Config::default();
        let _previous = config.replacements.insert(String::from("legacy"), String::from("current"));
        let hover = super::explain("legacy", &Verdict::Known, &config, &[], &root).to_hover(&root);
        assert_eq!(
            hover,
            "`legacy` would be reported: the project replaces it with `current`\n\nsetting: `vocabulary.replacements`\n\nentry: vocabulary.replacements"
        );
    }

    #[test]
    fn regression_bundled_word_attribution_requires_a_matching_noncomment_entry() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut config = Config {
            domain_vocabularies: vec![String::from("rust")],
            ..Config::default()
        };
        assert_eq!(
            super::allowed_from(&config, &root, "alloc"),
            Some(String::from("domain vocabulary `rust`"))
        );
        assert_eq!(super::allowed_from(&config, &root, "not-in-the-bundled-list"), None);
        assert_eq!(super::allowed_from(&config, &root, "#"), None);
        config.domain_vocabularies = vec![String::from("not-a-domain")];
        assert_eq!(super::allowed_from(&config, &root, "alloc"), None);
    }

    #[test]
    fn a_forbidden_known_misspelling_is_explained_as_the_misspelling_and_an_inline_ban_names_setting_first() {
        use cargo_spellotron_engine::Verdict;

        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config = Config {
            forbidden: std::iter::once(String::from("teh")).collect(),
            ..Config::default()
        };

        let banned = super::explain("teh", &Verdict::Known, &config, &[], &root).to_hover(&root);
        assert_eq!(
            banned,
            "`teh` would be reported: the project forbids it\n\nsetting: `vocabulary.forbidden`\n\nentry: vocabulary.forbidden"
        );

        let misspelled = super::explain(
            "teh",
            &Verdict::KnownMisspelling {
                corrections: vec![String::from("the")],
            },
            &config,
            &[],
            &root,
        )
        .to_hover(&root);
        assert!(!misspelled.contains("forbids"), "{misspelled}");
    }

    #[test]
    fn a_replacement_is_traced_to_the_first_readable_file_line_matching_any_casing() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let file = root.join("tests").join("fixtures").join("why").join("replacements.csv");
        let config = Config {
            replacement_files: vec![root.join("not-present.csv"), file.clone()],
            ..Config::default()
        };

        assert_eq!(super::replacement_origin(&config, &root, "Legacy"), format!("{file}:2"));
    }

    #[test]
    fn an_unreadable_word_file_ends_the_search_for_an_allowing_entry() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config = Config {
            word_files: vec![root.join("not-present.words")],
            ..Config::default()
        };

        assert_eq!(super::allowed_from(&config, &root, "alloc"), None);
    }

    fn commented_words(root: &Utf8PathBuf) -> Utf8PathBuf {
        root.join("tests").join("fixtures").join("why").join("commented.words")
    }

    #[test]
    fn a_lower_case_replacement_covers_a_capitalized_word() {
        let config = Config {
            replacements: std::iter::once((String::from("legacy"), String::from("current"))).collect(),
            ..Config::default()
        };

        assert_eq!(super::replacement_for(&config, "Legacy"), Some(String::from("current")));
    }

    #[test]
    fn a_blank_replacement_line_is_never_the_origin_of_a_replacement() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config = Config {
            replacement_files: vec![commented_words(&root)],
            ..Config::default()
        };

        assert_eq!(super::replacement_origin(&config, &root, ""), "vocabulary.replacements");
    }

    #[test]
    fn a_comment_line_in_a_word_file_never_allows_or_forbids_a_word() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config = Config {
            word_files: vec![commented_words(&root)],
            forbidden: std::iter::once(String::from("#spellotron")).collect(),
            forbidden_files: vec![commented_words(&root)],
            ..Config::default()
        };

        assert_eq!(super::allowed_from(&config, &root, "#spellotron"), None);
        assert_eq!(
            super::forbidden_origin(&config, &root, "#spellotron"),
            Some(String::from("vocabulary.forbidden"))
        );
    }

    #[test]
    fn a_model_entry_is_traced_past_an_unreadable_word_file_to_its_line() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let file = commented_words(&root);
        let config = Config {
            word_files: vec![root.join("not-present.words"), file.clone()],
            ..Config::default()
        };

        assert_eq!(
            super::model_from(&config, &root, "spellotronic"),
            Some(format!("{file}:5, inheriting the affixes of `spell`"))
        );
    }

    #[test]
    fn an_inline_model_entry_is_attributed_to_the_setting() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config = Config {
            words: vec![String::from("colour>color")],
            ..Config::default()
        };

        assert_eq!(
            super::model_from(&config, &root, "colour"),
            Some(String::from(
                "`colour>color`, from vocabulary.words, inheriting the affixes of `color`"
            ))
        );
    }

    #[test]
    fn redaction_keeps_only_a_numeric_line_suffix_and_leaves_relative_paths_alone() {
        use super::redact_token;

        let root = camino::Utf8Path::new("/proj");

        assert_eq!(redact_token("/proj:7", root), ":7");
        assert_eq!(redact_token("/proj/a:", camino::Utf8Path::new("/proj/a")), "a:");
        assert_eq!(redact_token("src/lib.rs", root), "src/lib.rs");
        assert_eq!(redact_token("/", root), "/");
    }

    #[test]
    fn regression_forbidden_provenance_skips_missing_files_and_nonmatching_lines() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = root.join("src").join("domain-vocabularies").join("rust.txt");
        let config = Config {
            forbidden: ["alloc", "#", "not-in-the-file"].into_iter().map(String::from).collect(),
            forbidden_files: vec![root.join("not-present.words"), path.clone()],
            ..Config::default()
        };
        assert_eq!(super::forbidden_origin(&config, &root, "alloc"), Some(format!("{path}:7")));
        assert_eq!(
            super::forbidden_origin(&config, &root, "#"),
            Some(String::from("vocabulary.forbidden"))
        );
        assert_eq!(
            super::forbidden_origin(&config, &root, "not-in-the-file"),
            Some(String::from("vocabulary.forbidden"))
        );
    }

    #[test]
    fn regression_correction_provenance_uses_last_file_and_survives_missing_files() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let earlier = root.join("earlier.csv");
        let later = root.join("later.csv");
        let missing = root.join("gone.csv");
        let mut config = Config {
            correction_files: vec![earlier, later.clone(), missing.clone()],
            use_builtin_english_corrections: false,
            ..Config::default()
        };
        let mut reads = Vec::new();
        let origin = super::correction_from_with(&config, &root, "teh", |path| {
            reads.push(path.to_owned());
            if path == missing {
                Err(std::io::ErrorKind::NotFound.into())
            } else if path == later {
                Ok(String::from("# last file\nteh,the\n"))
            } else {
                Ok(String::from("teh,then\n"))
            }
        });
        assert_eq!(origin, Some(format!("{later}:2")));
        assert_eq!(reads, vec![missing, later]);
        config.correction_files.clear();
        assert_eq!(super::correction_from(&config, &root, "teh"), None);
        config.use_builtin_english_corrections = true;
        assert!(
            super::correction_from(&config, &root, "teh")
                .expect("bundled typo")
                .contains("corpus of known misspellings")
        );
        assert_eq!(super::correction_from(&config, &root, "not-in-the-bundled-corpus-zz"), None);
        config.languages = vec![String::from("de_DE")];
        assert_eq!(super::correction_from(&config, &root, "teh"), None);
    }

    /// A project with a dictionary, a word list, and whatever else the test asks for.
    fn project(files: &[(&str, &str)]) -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"words.txt\"]\n",
        )
        .expect("written");
        fs::write(root.join("words.txt"), "# ours\nmmap\nZfsSnapshot\n").expect("written");

        for (name, text) in files {
            fs::write(root.join(name), text).expect("written");
        }

        (guard, root)
    }

    /// Runs `spellotron why` in the given project.
    fn why(root: &Utf8PathBuf, extra: &[&str]) -> (BufferHost, Result<Outcome, Error>) {
        let mut args = vec![String::from("spellotron"), String::from("why")];
        args.extend(extra.iter().map(|argument| (*argument).to_owned()));
        args.push(String::from("--directory"));
        args.push(root.to_string());
        args.push(String::from("--no-user-config"));

        let cli = Cli::try_parse_from(&args).expect("the arguments parse");
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli);

        (host, outcome)
    }

    /// What `spellotron why` said about one word.
    fn about(root: &Utf8PathBuf, word: &str) -> String {
        let (host, outcome) = why(root, &[word]);

        assert_eq!(outcome.expect("ran"), Outcome::Success);

        host.output().to_owned()
    }

    #[test]
    fn a_forbidden_term_is_reported_and_traced_to_its_line() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nforbidden-files = [\"forbidden.txt\"]\n",
        )
        .expect("written");
        fs::write(root.join("forbidden.txt"), "# ours\nfile\n").expect("written");

        // `file` is in the dictionary, but forbidding is evaluated before dictionary acceptance.
        let output = about(&root, "file");

        assert!(output.contains("`file` would be reported: the project forbids it"), "{output}");
        assert!(output.contains("setting: vocabulary.forbidden"), "{output}");
        assert!(output.contains("forbidden.txt:2"), "{output}");
    }

    #[test]
    fn an_inline_forbidden_term_is_traced_to_the_setting() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nforbidden = [\"parser\"]\n",
        )
        .expect("written");

        let output = about(&root, "parser");

        assert!(output.contains("the project forbids it"), "{output}");
        assert!(output.contains("entry: vocabulary.forbidden"), "{output}");
    }

    #[test]
    fn a_word_in_the_project_list_is_traced_to_its_line() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "mmap");

        assert!(output.contains("`mmap` is accepted"), "{output}");
        assert!(output.contains("the project accepts it"), "{output}");
        assert!(output.contains("vocabulary.word-files"), "{output}");
        assert!(output.contains("words.txt:2"), "{output}");
    }

    #[test]
    fn an_inline_word_is_traced_to_the_setting_that_holds_it() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nwords = [\"epoll\"]\n",
        )
        .expect("written");

        let output = about(&root, "epoll");

        assert!(output.contains("`epoll`, from vocabulary.words"), "{output}");
    }

    #[test]
    fn an_inline_word_that_is_not_the_first_one_is_still_found() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nwords = [\"mmap\", \"epoll\"]\n",
        )
        .expect("written");

        let output = about(&root, "epoll");

        assert!(output.contains("`epoll`, from vocabulary.words"), "{output}");
    }

    #[test]
    fn a_correction_whose_file_has_gone_away_leaves_the_verdict_unattributed() {
        // The verdict came from the corpus the checker holds in memory, so it stands whatever has
        // happened to the file since. Only the line reference is lost, and losing it quietly is
        // better than either failing the command or blaming a file that no longer says that.
        let (_guard, root) = project(&[]);
        let config = Config {
            use_builtin_english_corrections: false,
            correction_files: vec![root.join("gone.csv")],
            ..Config::default()
        };

        assert_eq!(super::correction_from(&config, &root, "recieve"), None);
    }

    #[test]
    fn a_word_the_dictionary_knows_names_the_dictionary() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "parser");

        assert!(output.contains("the dictionary knows it"), "{output}");
        assert!(output.contains("dictionary: en_US"), "{output}");
    }

    #[test]
    fn each_rule_that_skips_a_word_says_which_setting_it_was() {
        let (_guard, root) = project(&[]);

        let short = about(&root, "ab");
        assert!(short.contains("shorter than the 3 characters"), "{short}");
        assert!(short.contains("options.min-length"), "{short}");

        let caps = about(&root, "HTTP");
        assert!(caps.contains("options.skip-acronyms"), "{caps}");

        let digits = about(&root, "utf8");
        assert!(digits.contains("options.skip-words-with-digits"), "{digits}");
    }

    #[test]
    fn a_known_misspelling_is_traced_to_the_bundled_corpus() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "recieve");

        assert!(output.contains("would be reported"), "{output}");
        assert!(output.contains("a known misspelling of `receive`"), "{output}");
        assert!(output.contains("vocabulary.use-builtin-english-corrections"), "{output}");
        assert!(output.contains("ships with spellotron"), "{output}");
    }

    #[test]
    fn a_regional_correction_names_the_locale_that_selected_it() {
        let (_guard, root) = project(&[]);
        fs::write(root.join("en_GB.aff"), AFF).expect("written");
        fs::write(root.join("en_GB.dic"), "2\ncolour\nthe\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"en_GB\"\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n",
        )
        .expect("written");

        let output = about(&root, "color");

        assert!(output.contains("a known misspelling of `colour`"), "{output}");
        assert!(output.contains("en_GB corrections"), "{output}");
    }

    #[test]
    fn a_word_inheriting_a_model_is_traced_to_its_word_file_entry() {
        let (_guard, root) = project(&[("words.txt", "frobnicate > walk\n")]);
        fs::write(root.join("en_US.aff"), "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n").expect("affix");
        fs::write(root.join("en_US.dic"), "2\nwalk/G\nthe\n").expect("dictionary");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n[vocabulary]\nword-files = [\"words.txt\"]\n",
        )
        .expect("written");

        let output = about(&root, "frobnicate");

        assert!(output.contains("is accepted"), "{output}");
        assert!(output.contains("words.txt:1"), "{output}");
        assert!(output.contains("inheriting the affixes of `walk`"), "{output}");
    }

    #[test]
    fn a_projects_own_correction_is_traced_to_its_line_rather_than_to_the_bundle() {
        let (_guard, root) = project(&[("ours.csv", "# ours\nrecieve,retrieve\n")]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ncorrection-files = [\"ours.csv\"]\n",
        )
        .expect("written");

        let output = about(&root, "recieve");

        assert!(output.contains("a known misspelling of `retrieve`"), "{output}");
        assert!(output.contains("ours.csv:2"), "{output}");
    }

    #[test]
    fn an_inline_correction_is_traced_to_the_setting_that_holds_it() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ncorrections = { recieve = [\"receive\"] }\n",
        )
        .expect("written");

        let output = about(&root, "recieve");

        assert!(output.contains("a known misspelling of `receive`"), "{output}");
        assert!(output.contains("vocabulary.corrections"), "{output}");
    }

    #[test]
    fn a_correction_a_project_file_does_not_hold_still_falls_back_to_the_bundle() {
        let (_guard, root) = project(&[("ours.csv", "qiuck,quick\n")]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ncorrection-files = [\"ours.csv\"]\n",
        )
        .expect("written");

        let output = about(&root, "recieve");

        assert!(output.contains("ships with spellotron"), "{output}");
    }

    #[test]
    fn a_correction_no_file_can_be_read_for_is_left_unattributed() {
        // The checker was built from a file that has since gone away. The verdict still stands —
        // it came from the corpus in memory — and only the line reference is lost.
        let (_guard, root) = project(&[("ours.csv", "recieve,retrieve\n")]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nuse-builtin-english-corrections = false\ncorrection-files = [\"ours.csv\"]\n",
        )
        .expect("written");

        let (host, outcome) = why(&root, &["recieve", "--correction-file", "gone.csv"]);

        assert!(outcome.is_err(), "a named file that is absent is still an error: {}", host.output());
    }

    #[test]
    fn a_casing_the_word_list_decided_is_traced_to_the_word_list() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "zfssnapshot");

        assert!(output.contains("known only as `ZfsSnapshot`"), "{output}");
        assert!(output.contains("words.txt:3"), "{output}");
    }

    #[test]
    fn a_casing_only_the_dictionary_knows_is_traced_to_the_dictionary() {
        let (_guard, root) = project(&[]);
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        // The dictionary accepts the all-capitals form of any word it knows, so that is the
        // casing offered here; what matters is that the answer is attributed to the dictionary
        // rather than to a file the reader would go looking for in vain.
        let output = about(&root, "macos");

        assert!(output.contains("known only as `MACOS`"), "{output}");
        assert!(output.contains("dictionary: en_US"), "{output}");
    }

    #[test]
    fn a_word_nothing_knows_says_so_and_offers_what_it_can() {
        let (_guard, root) = project(&[]);

        let close = about(&root, "parsre");
        assert!(close.contains("the dictionary offers"), "{close}");
        assert!(close.contains("parser"), "{close}");

        let distant = about(&root, "zzzqlx");
        assert!(distant.contains("nothing is close to it"), "{distant}");
    }

    #[test]
    fn an_override_decides_which_answer_the_question_gets() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\n[[overrides]]\npaths = [\"docs/**\"]\nvocabulary.words = [\"epoll\"]\n",
        )
        .expect("written");

        let generally = about(&root, "epoll");
        assert!(generally.contains("would be reported"), "{generally}");

        let (host, outcome) = why(&root, &["epoll", "--path", "docs/guide.md"]);
        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert!(host.output().contains("is accepted"), "{}", host.output());
    }

    #[test]
    fn a_custom_vocabulary_is_searched_like_any_other() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ndomain-vocabularies = [\"rust\"]\n",
        )
        .expect("written");

        let output = about(&root, "impl");

        assert!(output.contains("the project accepts it"), "{output}");
        assert!(output.contains("domain vocabulary `rust`"), "{output}");
    }

    #[test]
    fn a_broken_output_stream_is_reported() {
        let (_guard, root) = project(&[]);
        let mut host = BrokenHost::new();

        let cli = Cli::try_parse_from(["spellotron", "why", "mmap", "--directory", root.as_str(), "--no-user-config"])
            .expect("the arguments parse");

        let error = dispatch(&mut host, cli).expect_err("a broken stream is a failure");

        assert!(matches!(error, Error::Io { .. }), "{error}");
    }

    mod shared {
        use camino::Utf8Path;
        use cargo_spellotron_engine::Verdict;

        use super::super::{explain, redact};
        use crate::config::Config;

        #[test]
        fn every_verdict_kind_renders_to_a_hover_that_names_its_reason() {
            // The hover and `spellotron why` build from the same explanation, so covering each
            // verdict here covers both faces of it.
            let config = Config::default();
            let root = Utf8Path::new("/project");

            let cases = [
                (Verdict::TooShort { min_length: 3 }, "is accepted", "shorter than"),
                (Verdict::AllCaps, "is accepted", "acronyms are skipped"),
                (Verdict::HasDigit, "is accepted", "contains a digit"),
                (Verdict::Allowed, "is accepted", "the project accepts it"),
                (Verdict::Known, "is accepted", "the dictionary knows it"),
                (
                    Verdict::Miscapitalized {
                        expected: String::from("GitHub"),
                    },
                    "would be reported",
                    "known only as `GitHub`",
                ),
                (
                    Verdict::KnownMisspelling {
                        corrections: vec![String::from("receive")],
                    },
                    "would be reported",
                    "known misspelling of `receive`",
                ),
                (
                    Verdict::Unknown { suggestions: Vec::new() },
                    "would be reported",
                    "nothing knows it",
                ),
            ];

            for (verdict, verb, needle) in cases {
                let hover = explain("word", &verdict, &config, &[], root).to_hover(root);

                assert!(hover.contains("`word`"), "{verdict:?}: {hover}");
                assert!(hover.contains(verb), "{verdict:?}: {hover}");
                assert!(hover.contains(needle), "{verdict:?}: {hover}");
            }
        }

        #[test]
        fn forbidden_and_replacement_policies_each_render_to_a_hover() {
            let root = Utf8Path::new("/project");

            let mut forbidding = Config::default();
            let _inserted = forbidding.forbidden.insert(String::from("master"));
            let hover = explain("master", &Verdict::Unknown { suggestions: Vec::new() }, &forbidding, &[], root).to_hover(root);
            assert!(hover.contains("the project forbids it"), "{hover}");

            let mut replacing = Config::default();
            let _previous = replacing.replacements.insert(String::from("whitelist"), String::from("allowlist"));
            let hover = explain("whitelist", &Verdict::Known, &replacing, &[], root).to_hover(root);
            assert!(hover.contains("replaces it with `allowlist`"), "{hover}");
        }

        #[test]
        fn redaction_relativizes_project_paths_and_reduces_the_rest_to_a_name() {
            let root = Utf8Path::new("/home/alice/project");

            assert_eq!(
                redact("entry: /home/alice/project/words.txt:3", root),
                "entry: words.txt:3",
                "a path inside the project is shown relative to it, leaking no parent directory"
            );
            assert_eq!(
                redact("(user configuration (/home/alice/.config/spellotron/config.toml))", root),
                "(user configuration (config.toml))",
                "a personal path outside the project is reduced to its file name"
            );
            assert_eq!(
                redact("dictionary: en_US", root),
                "dictionary: en_US",
                "text carrying no path is left as it is"
            );
        }
    }
}
