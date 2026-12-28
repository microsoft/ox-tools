// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Checking the links a Markdown document makes to the rest of the tree.
//!
//! Only the half of link checking that the tree can answer on its own: does the file this link
//! names exist, and does the anchor it asks for exist inside that file. Both questions are settled
//! by reading the repository, so the answer is the same on every machine, in every network, and at
//! every hour — which is exactly what a live URL check is not, and why that belongs to a tool built
//! to retry, cache, and rate-limit rather than to this one.
//!
//! Anchors are resolved the way GitHub resolves them, because GitHub is where these documents are
//! read. That means the slug of a heading's rendered text, and the explicit `<a id="…">` anchors
//! that any hand-maintained table of contents ends up depending on.

use core::fmt::Write as _;
use core::{iter, str};
use std::borrow::Cow;
use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Span, edits};
use cargo_spellotron_extract::markdown_outline;
use caseless::Caseless;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::project_root::ProjectRoot;

/// A Markdown link the repository cannot resolve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum LinkFinding {
    MissingTarget {
        target: String,
        span: Span,
        suggestions: Vec<String>,
    },
    MissingAnchor {
        target: String,
        span: Span,
        suggestions: Vec<String>,
    },
}

impl LinkFinding {
    pub(crate) fn missing_target(target: &str, span: Span, suggestions: Vec<String>) -> Self {
        Self::MissingTarget {
            target: target.to_owned(),
            span,
            suggestions,
        }
    }

    pub(crate) fn missing_anchor(target: &str, span: Span, suggestions: Vec<String>) -> Self {
        Self::MissingAnchor {
            target: target.to_owned(),
            span,
            suggestions,
        }
    }

    pub(crate) fn target(&self) -> &str {
        match self {
            Self::MissingTarget { target, .. } | Self::MissingAnchor { target, .. } => target,
        }
    }

    pub(crate) const fn span(&self) -> Span {
        match self {
            Self::MissingTarget { span, .. } | Self::MissingAnchor { span, .. } => *span,
        }
    }

    pub(crate) fn suggestions(&self) -> &[String] {
        match self {
            Self::MissingTarget { suggestions, .. } | Self::MissingAnchor { suggestions, .. } => suggestions,
        }
    }

    pub(crate) const fn is_missing_anchor(&self) -> bool {
        matches!(self, Self::MissingAnchor { .. })
    }
}

/// How many near-misses a broken link is offered.
const SUGGESTIONS: usize = 3;

/// The worst edit distance a name may be from the one written and still be offered.
///
/// Proportional to the length, so that a long file name may differ by more than a short one and a
/// three-letter fragment is not "corrected" to an unrelated three-letter fragment.
fn tolerance(text: &str) -> usize {
    (text.chars().count() / 4).clamp(1, 5)
}

/// Reports the links in `source` that the tree cannot satisfy.
///
/// `path` is the document the links were written in, and is what relative targets resolve against.
/// Findings come out in the order the links appear.
pub(crate) fn check(root: &ProjectRoot, path: &Utf8Path, source: &str, out: &mut Vec<LinkFinding>) {
    check_with(root, path, source, out, markdown);
}

#[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
fn check_with(
    root: &ProjectRoot,
    path: &Utf8Path,
    source: &str,
    out: &mut Vec<LinkFinding>,
    mut read: impl FnMut(&Utf8Path) -> io::Result<Option<Vec<String>>>,
) {
    let directory = path.parent().unwrap_or(Utf8Path::new(""));
    let mut anchors = Anchors::new(path, source);

    for link in targets(source) {
        let Some(target) = Target::parse(link.text) else {
            continue;
        };

        let file = if target.path.is_empty() {
            // A link with no path is a link into this very document, which is being checked and so
            // plainly exists. Asking the file system about it would fail for an unsaved buffer and
            // for a check of text that was never a file at all.
            path.to_owned()
        } else {
            let Some(file) = root.resolve_link(target.path.as_ref(), directory) else {
                out.push(LinkFinding::missing_target(link.text, link.span, Vec::new()));
                continue;
            };
            file
        };

        if !target.path.is_empty() && !exists(&file) {
            let suggestions = nearby_files(&file)
                .into_iter()
                .map(|candidate| replace_file(link.text, &candidate))
                .collect::<Vec<_>>();
            out.push(LinkFinding::missing_target(link.text, link.span, suggestions));
            continue;
        }

        if target.fragment.is_empty() {
            continue;
        }

        let known = match anchors.of(&file, &mut read) {
            Ok(Some(known)) => known,
            Ok(None) => continue,
            Err(_error) => {
                out.push(LinkFinding::missing_target(link.text, link.span, Vec::new()));
                continue;
            }
        };

        if !known.iter().any(|anchor| *anchor == target.fragment) {
            let known: Vec<&str> = known.iter().map(String::as_str).collect();
            let suggestions = nearest(&target.fragment, &known)
                .into_iter()
                .map(|anchor| replace_fragment(link.text, &anchor))
                .collect::<Vec<_>>();

            out.push(LinkFinding::missing_anchor(link.text, link.span, suggestions));
        }
    }
}

/// Replaces only the basename of a complete target.
fn replace_file(target: &str, candidate: &str) -> String {
    let (path, fragment) = target.split_once('#').unwrap_or((target, ""));
    // A query does not say which file is named, so it is kept as written.
    let (path, query) = path.split_once('?').map_or((path, None), |(path, query)| (path, Some(query)));
    let (start, lone_backslash) = basename_start(path);
    let name = encoded(candidate);
    let mut replacement = String::from(&path[..start]);

    // Doubled, a backslash separator stays a separator rather than escaping the name after it.
    if lone_backslash && name.starts_with(|character: char| character.is_ascii_punctuation()) {
        replacement.push('\\');
    }
    replacement.push_str(&name);

    if let Some(query) = query {
        replacement.push('?');
        replacement.push_str(query);
    }

    if !fragment.is_empty() {
        replacement.push('#');
        replacement.push_str(fragment);
    }

    replacement
}

/// Where the last component of a destination starts, as written: after its last `/`, or after its
/// last backslash that separates directories rather than escaping a punctuation character. An
/// escaped backslash is a backslash, so it separates directories too.
///
/// Also says whether the separator is a lone backslash, which would escape punctuation written
/// right after it.
fn basename_start(path: &str) -> (usize, bool) {
    let mut start = (0, false);
    let mut characters = path.char_indices().peekable();
    while let Some((at, character)) = characters.next() {
        let separator_end = match character {
            '/' => Some((at + 1, false)),
            // An escaped `/` is still a separator, so it is left for the next iteration.
            '\\' => match characters.next_if(|&(_, next)| next != '/' && next.is_ascii_punctuation()) {
                None => Some((at + 1, true)),
                Some((escaped, '\\')) => Some((escaped + 1, false)),
                Some(_) => None,
            },
            _ => None,
        };
        if let Some(separator) = separator_end {
            start = separator;
        }
    }
    start
}

/// A file name written so that a link destination reads it back as itself.
///
/// A space, a control character, a parenthesis, an angle bracket, or a backslash could end the
/// destination or escape what follows, and `%`, `#`, and `?` would start an escape, a fragment, or
/// a query, so each is percent-encoded.
fn encoded(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for character in name.chars() {
        if character == ' ' || character.is_ascii_control() || matches!(character, '(' | ')' | '<' | '>' | '\\' | '%' | '#' | '?') {
            _ = write!(out, "%{:02X}", u32::from(character));
        } else {
            out.push(character);
        }
    }
    out
}

/// Replaces only the fragment of a complete target.
fn replace_fragment(target: &str, fragment: &str) -> String {
    let path = target.split_once('#').map_or(target, |(path, _)| path);
    format!("{path}#{fragment}")
}

/// Whether a link target is present in the tree.
///
/// A directory counts: a link to `docs/` is a link to a listing, which is a thing that exists.
fn exists(path: &Utf8Path) -> bool {
    classify_metadata(fs::metadata(path))
}

fn classify_metadata(result: io::Result<fs::Metadata>) -> bool {
    match result {
        Ok(_metadata) => true,
        Err(_error) => false,
    }
}

/// The names beside `path` that are close to the one that is missing.
///
/// A broken link is usually a renamed file or a mistyped name, and both have the answer sitting in
/// the same directory. A directory that cannot be read offers nothing rather than failing: the
/// finding has already been made, and the suggestions are a courtesy.
#[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
fn nearby_files(path: &Utf8Path) -> Vec<String> {
    // A target ending in `..` names a directory rather than a file and has no name to be close to.
    let Some(name) = path.file_name() else {
        return Vec::new();
    };

    let directory = path.parent().unwrap_or(Utf8Path::new(
        // #[gamma::skip(literal.str_to_xyzzy, literal.str_to_empty, tag = "equivalent", reason = "file_name returned Some, and every path with a final component has a parent, empty for a bare name, so this fallback is never used.")]
        ".",
    ));

    let Ok(entries) = fs::read_dir(directory.as_std_path()) else {
        return Vec::new();
    };

    let names: Vec<String> = entries.flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect();

    let names: Vec<&str> = names.iter().map(String::as_str).collect();

    nearest(name, &names)
}

/// The `limit` closest of `candidates` to `text`, best first, and none that is not close.
fn nearest(text: &str, candidates: &[&str]) -> Vec<String> {
    let allowed = tolerance(text);
    let lowered = text.to_lowercase();

    let mut scored: Vec<(usize, &str)> = candidates
        .iter()
        .filter_map(|&candidate| {
            let distance = edits(&lowered, &candidate.to_lowercase(), allowed)?;

            Some((distance, candidate))
        })
        .collect();

    // By distance first and then by name, so that two candidates the same distance away come out
    // in an order that does not depend on how the directory happened to be laid out on disk.
    scored.sort_unstable_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    scored.truncate(SUGGESTIONS);

    scored.into_iter().map(|(_distance, name)| name.to_owned()).collect()
}

/// The anchors of the documents this file links into.
///
/// Kept for the length of one document's check, because a table of contents links into the same
/// file thirty times and reading and slugging it thirty times would be thirty times the work for
/// the same answer. The document being checked is seeded from the source in hand, so a link into
/// its own headings never reads it back off disk and never disagrees with an editor's buffer.
struct Anchors {
    known: FxHashMap<Utf8PathBuf, Option<Vec<String>>>,
}

impl Anchors {
    /// Starts a cache holding the anchors of the document being checked.
    fn new(path: &Utf8Path, source: &str) -> Self {
        let mut known = FxHashMap::default();
        let _ignored = known.insert(path.to_owned(), Some(anchors(source)));

        Self { known }
    }

    /// The anchors of `path`, or `None` if it is not a document whose anchors can be known.
    ///
    /// A file that is not Markdown, or that cannot be read, has no anchors this tool can enumerate,
    /// and answering `None` is what makes a link into it pass rather than fail. Reporting every
    /// fragment on a link into a source file as broken would be a wall of noise about a question
    /// nobody asked.
    fn of(
        &mut self,
        path: &Utf8Path,
        read: &mut impl FnMut(&Utf8Path) -> io::Result<Option<Vec<String>>>,
    ) -> io::Result<Option<&Vec<String>>> {
        if !self.known.contains_key(path) {
            let found = read(path)?;
            let _ignored = self.known.insert(path.to_owned(), found);
        }

        Ok(self.known.get(path).and_then(Option::as_ref))
    }
}

/// The anchors of the Markdown file at `path`, or `None` if it is not Markdown.
fn markdown(path: &Utf8Path) -> io::Result<Option<Vec<String>>> {
    read_markdown(path, |path| fs::read_to_string(path))
}

fn read_markdown<R>(path: &Utf8Path, read: R) -> io::Result<Option<Vec<String>>>
where
    R: FnOnce(&Utf8Path) -> io::Result<String>,
{
    if !path.extension().is_some_and(|extension| {
        let extension = extension.to_lowercase();
        extension == "md" || extension == "markdown"
    }) {
        return Ok(None);
    }

    read(path).map(|source| Some(anchors(&source)))
}

/// Every anchor a Markdown document offers: its headings, slugged, and its explicit HTML anchors.
fn anchors(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: FxHashMap<String, usize> = FxHashMap::default();
    let mut fence = None;

    for line in source.lines() {
        let trimmed = line.trim_start();

        if let Some((delimiter, length)) = fence {
            // Only a run of the opening's delimiter at least as long as it, with nothing after,
            // closes a fence, so a shorter or different run inside is part of the code it shows.
            let run = delimiter_run(trimmed, delimiter);
            if run >= length && trimmed.get(run..).is_some_and(|tail| tail.trim().is_empty()) {
                fence = None;
            }
            continue;
        }

        if let Some(delimiter) = trimmed.bytes().next().filter(|&byte| byte == b'`' || byte == b'~')
            && let length @ 3.. = delimiter_run(trimmed, delimiter)
        {
            fence = Some((delimiter, length));
            continue;
        }

        found.extend(explicit(line));

        let Some(text) = heading(trimmed) else {
            continue;
        };

        // Duplicate headings are suffixed in the order they appear, which is what GitHub does and
        // what makes the second "## Options" in a document reachable at all.
        let slug = slug(text);
        let count = seen.entry(slug.clone()).or_insert(0);

        if *count == 0 {
            found.push(slug);
        } else {
            found.push(format!("{slug}-{count}"));
        }

        *count += 1;
    }

    found
}

/// The length of the run of `delimiter` that opens `line`.
fn delimiter_run(line: &str, delimiter: u8) -> usize {
    line.bytes().take_while(|&byte| byte == delimiter).count()
}

/// The text of an ATX heading, if this line is one.
///
/// A heading written as a line underlined with `===` or `---` is not read, because the underline is
/// indistinguishable from a thematic break or a front-matter fence without tracking what came
/// before it, and every document in this tree uses the `#` form.
fn heading(line: &str) -> Option<&str> {
    let hashes = line.len() - line.trim_start_matches('#').len();

    if !(1..=6).contains(&hashes) {
        return None;
    }

    let rest =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "hashes counts a prefix of one-byte ASCII # characters. It is at most line.len() and is a UTF-8 boundary, so line.get(hashes..) cannot fail.")]
    line.get(hashes..)?;

    if !rest.starts_with(' ') {
        return None;
    }

    Some(rest.trim().trim_end_matches('#').trim_end())
}

/// The identifiers of any explicit HTML anchors on this line.
///
/// Both spellings are read: `id` is what a modern anchor carries, and `name` is what documents
/// written years ago carry, and a link does not care which one it lands on.
fn explicit(line: &str) -> Vec<String> {
    let mut found: Vec<(usize, String)> = Vec::new();

    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "found is fully sorted by (position, anchor) before use, and equal tuples are indistinguishable, so the order in which attribute spellings are searched cannot change the result.")]
    for attribute in [
        // #[gamma::skip(literal.str_to_empty, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        "id=\"",
        // #[gamma::skip(literal.str_to_empty, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        "id='",
        // #[gamma::skip(literal.str_to_empty, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        "name=\"",
        // #[gamma::skip(literal.str_to_empty, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        "name='",
    ] {
        let quote =
        // #[gamma::skip(fallback.unwrap_or_to_default, tag = "equivalent", reason = "Every attribute in the fixed four-element list is nonempty and ends in its quote character. chars().last() is always Some; both fallback quote changes and unwrap_or_default preserve the actual last character.")]
        attribute.chars().last().unwrap_or(
        // #[gamma::skip(literal.char_to_distinct, literal.char_to_nul, tag = "equivalent", reason = "Every attribute in the fixed four-element list is nonempty and ends in its quote character. chars().last() is always Some; both fallback quote changes and unwrap_or_default preserve the actual last character.")]
        '"');
        let mut at = 0;

        while let Some(found_at) = line.get(at..).and_then(|rest| rest.find(attribute)) {
            let opens = at + found_at + attribute.len();

            // `data-id="x"` and `aria-name='y'` are other attributes that merely end in the name,
            // and an anchor read from them would pass a link that goes nowhere. A line may start
            // with the attribute, since a tag may be written across lines.
            if !line
                .get(..at + found_at)
                .is_some_and(|before| before.is_empty() || before.ends_with(|character: char| character.is_ascii_whitespace()))
            {
                // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Not stepping past an attribute that merely ends in the name finds it again forever.")]
                at = opens;
                continue;
            }

            // An attribute whose quote is never closed is not an anchor: it is a line of prose
            // that happens to hold `id="`, and reading to the end of it would invent one.
            let Some((anchor, _rest)) = line.get(opens..).and_then(|rest| rest.split_once(quote)) else {
                // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "An unclosed attribute leaves the search offset unchanged, so continuing finds the same attribute again forever.")]
                break;
            };

            found.push((opens, anchor.to_owned()));
            // #[gamma::skip(stmt.delete_assign, arith.add_to_sub, tag = "outofmem", reason = "Not advancing past the anchor rescans the same attribute forever, pushing one anchor per iteration until memory is exhausted.")]
            at = opens + anchor.len();
        }
    }

    // Sorted by position, because a line may carry several anchors and they are reachable in the
    // order they are written rather than in the order the attribute spellings were searched for.
    found.sort_unstable();

    found.into_iter().map(|(_at, anchor)| anchor).collect()
}

/// The anchor a heading is reachable at, by GitHub's rules.
///
/// Lower-cased, with the inline markup that renders to nothing removed, everything that is not a
/// letter, a digit, a hyphen, or an underscore dropped, and the spaces that are left turned into
/// hyphens. Getting this wrong in either direction is worse than not checking: a slug computed
/// loosely passes links that are broken, and one computed strictly fails links that work.
fn slug(heading: &str) -> String {
    let text = rendered(heading);
    let mut slug = String::with_capacity(text.len());

    for character in text.chars() {
        if character.is_alphanumeric() || character == '-' || character == '_' {
            slug.extend(character.to_lowercase());
        } else if character == ' ' {
            slug.push('-');
        }
    }

    slug
}

/// A heading with the markup that does not survive rendering removed.
///
/// Backticks, emphasis, and the bracket-and-target of a link all disappear from the text GitHub
/// slugs, while the link's own text stays. `### The `--in-diff` flag` is reachable at `#the---in-diff-flag`,
/// which is only right if the backticks are gone before the slug is computed.
fn rendered(heading: &str) -> String {
    let mut text = String::with_capacity(heading.len());
    let mut rest = heading;

    while let Some(at) = rest.find('[') {
        let (before, from) = rest.split_at(at);

        let Some((inside, after)) = from.get(1..).and_then(|rest| rest.split_once(']')) else {
            // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            break;
        };

        text.push_str(before);
        text.push_str(inside);
        // #[gamma::skip(stmt.delete_assign, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        rest = after;

        // The target of the link renders to nothing, so it is skipped rather than slugged. Both
        // spellings of a target: the inline `(…)` and the `[…]` label of a reference link.
        rest = match rest.strip_prefix('(').and_then(|target| target.split_once(')')) {
            Some((_target, after)) => after,
            None => match rest.strip_prefix('[').and_then(|label| label.split_once(']')) {
                Some((_label, after)) => after,
                None => rest,
            },
        };
    }

    text.push_str(rest);
    let mut text = without_emphasis_underscores(&text);
    text.retain(|character| !matches!(character, '`' | '*' | '~'));
    text
}

/// `text` without the underscores that delimit emphasis.
///
/// An underscore between two letters or digits is part of a name such as `my_function`, never a
/// delimiter, and one inside a code span is shown as written. The rest pair up as Markdown pairs
/// them: a run that can open waits for the next run that can close, and a run left unpaired is
/// literal text.
fn without_emphasis_underscores(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut delimiter = vec![false; characters.len()];
    let mut openers: Vec<core::ops::Range<usize>> = Vec::new();
    let mut code = false;
    let mut index = 0;

    while let Some(&character) = characters.get(index) {
        if character == '`' {
            code = !code;
        }

        // #[gamma::skip(cond.always_false, cond.negate, logical.or_remove_left, logical.or_to_and, relational.ne_to_eq, literal.char_to_distinct, tag = "outofmem", reason = "Sending ordinary characters to the underscore-run branch, which consumes nothing when no underscore is present, records an empty run without advancing, so openers accumulate until memory runs out.")]
        // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing past an ordinary character examines it again forever.")]
        if character != '_' || code {
            index += 1;
            continue;
        }

        let start = index;
        // #[gamma::skip(cond.negate, relational.eq_to_ne, option.some_to_none, assign.add_to_sub, stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Measuring the underscore run without stepping over it, or stepping over a character that is not an underscore, either spins in place or moves the scan backwards, so it never finishes.")]
        while characters.get(index) == Some(&'_') {
            index += 1;
        }

        let before = start.checked_sub(1).and_then(|at| characters.get(at)).copied();
        let after = characters.get(index).copied();
        let opens = after.is_some_and(|after| !after.is_whitespace()) && !before.is_some_and(char::is_alphanumeric);
        let closes = before.is_some_and(|before| !before.is_whitespace()) && !after.is_some_and(char::is_alphanumeric);

        if closes && let Some(opener) = openers.pop() {
            for at in opener.chain(start..index) {
                if let Some(flag) = delimiter.get_mut(at) {
                    *flag = true;
                }
            }
        } else if opens {
            openers.push(start..index);
        }
    }

    characters
        .into_iter()
        .zip(delimiter)
        .filter_map(|(character, delimiter)| (!delimiter).then_some(character))
        .collect()
}

/// A link found in a document: what it points at, and where that text sits in the file.
struct Link<'a> {
    text: &'a str,
    span: Span,
}

/// A link target split into the file it names and the anchor it asks for.
struct Target<'a> {
    path: Cow<'a, str>,
    fragment: Cow<'a, str>,
}

impl<'a> Target<'a> {
    /// Splits `text`, or `None` if it is not a link into this tree.
    ///
    /// Absolute URLs, protocol-relative URLs, and anything holding a template placeholder are all
    /// declined: the first two are somebody else's to answer, and the third is not a path yet.
    fn parse(text: &'a str) -> Option<Self> {
        if text.is_empty() || text.contains("{{") || text.contains('$') {
            return None;
        }

        let (raw_path, fragment) = text.split_once('#').unwrap_or((text, ""));
        // A query selects how the file is served, not which file it is.
        let raw_path = raw_path.split_once('?').map_or(raw_path, |(path, _query)| path);
        let path = interpreted(raw_path);

        if path.contains("://") || raw_path.starts_with("//") || raw_path.starts_with(r"\\") {
            return None;
        }

        // A scheme, which is a name followed by a colon before any slash: `mailto:`, `tel:`, and
        // the `C:` of a Windows path this tool has no business resolving.
        if let Some((scheme, _rest)) = path.split_once(':')
            && scheme
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.'))
        {
            return None;
        }

        Some(Self {
            path,
            fragment: interpreted(fragment),
        })
    }
}

/// A destination as written in Markdown, turned into the path it names.
///
/// Its backslash escapes are resolved first and then its percent-escapes, as a renderer does.
fn interpreted(text: &str) -> Cow<'_, str> {
    match unescaped(text) {
        Cow::Borrowed(text) => decoded(text),
        Cow::Owned(text) => Cow::Owned(decoded(&text).into_owned()),
    }
}

/// A destination with its backslash escapes resolved.
///
/// Markdown lets a backslash make any ASCII punctuation character literal, so `a\(b.md` names
/// `a(b.md`. A backslash before anything else, as in a Windows path, is kept.
fn unescaped(text: &str) -> Cow<'_, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match characters.next_if(|&next| character == '\\' && next.is_ascii_punctuation()) {
            Some(escaped) => out.push(escaped),
            None => out.push(character),
        }
    }

    Cow::Owned(out)
}

/// A path with the percent-escapes a link may carry turned back into the bytes they stand for.
///
/// A space in a file name is written `%20` in a link and is a space on disk, so a path compared
/// without decoding would report a file that is plainly there as missing. An escape that does not
/// decode to UTF-8 is left as written rather than guessed at.
fn decoded(path: &str) -> Cow<'_, str> {
    if !path.contains('%') {
        return Cow::Borrowed(path);
    }

    let bytes = path.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        let escape = bytes
            .get(index + 1..index + 3)
            .filter(|_| bytes[index] == b'%')
            .and_then(|digits| str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());

        if let Some(byte) = escape {
            out.push(byte);
            // #[gamma::skip(stmt.delete_assign, literal.int_to_zero, tag = "timeout", reason = "Not advancing past a percent escape decodes the same escape forever.")]
            index += 3;
        } else {
            out.push(bytes[index]);
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing past a plain byte copies the same byte forever.")]
            index += 1;
        }
    }

    String::from_utf8(out).map_or(Cow::Borrowed(path), Cow::Owned)
}

/// Every link target in a Markdown document, in the order they are written.
///
/// Inline links and reference definitions both, since a table of contents may be written either
/// way. A definition counts only when a label written in the document could name it; see
/// [`References`] for which labels count. One that is never used renders nothing, so its target
/// cannot mislead a reader — and generators such as cargo-doc2readme store data that is not a path
/// in exactly such a definition. Code is skipped — fenced and indented blocks and inline spans —
/// because a link inside code is a link being shown rather than made, and reporting the example in
/// a manual as broken would be exactly backwards.
///
/// The links, the prose, and where its blocks start all come from the one scan the extractor makes
/// of the document, so the spelling and link checks agree on what is a link and what is prose.
fn targets(source: &str) -> Vec<Link<'_>> {
    let outline = markdown_outline(source);
    let mut references = References::default();
    let mut previous_end =
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Only the gap before the first segment changes, and the first segment always starts a block, so that gap is never carried.")]
        0;
    let mut seen =
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "The first segment always starts the first block, so starting the count at one only trades an end_block for a carry, and with no label open both do nothing.")]
        0;

    for segment in &outline.prose {
        let span = segment.span();
        let blocks = outline.blocks.partition_point(|&start| start <= span.start);

        if blocks > seen {
            references.end_block();
        } else {
            references.carry(source.get(previous_end..span.start).unwrap_or_default());
        }
        seen = blocks;
        references.read(segment.text(source).unwrap_or_default());
        previous_end = span.end;
    }
    references.end_block();

    // Only the first definition of a label is ever rendered, even when its destination is empty.
    let mut defined = FxHashSet::default();
    outline
        .links
        .iter()
        .filter_map(|link| {
            let used = link.label.is_none_or(|label| {
                label.slice(source).is_some_and(|label| {
                    let label = normalized_label(label);
                    references.used.contains(&label) && defined.insert(label)
                })
            });
            let text = link.destination.slice(source).filter(|text| !text.is_empty())?;

            used.then_some(Link {
                text,
                span: link.destination,
            })
        })
        .collect()
}

/// Files and directory listings whose state can change this document's link findings.
#[expect(clippy::or_fun_call, reason = "constructing a borrowed empty path is allocation-free")]
pub(crate) fn cache_inputs(root: &ProjectRoot, path: &Utf8Path, source: &str) -> Vec<Utf8PathBuf> {
    let directory = path.parent().unwrap_or(Utf8Path::new(""));
    let mut inputs = Vec::new();

    for link in targets(source) {
        let Some(target) = Target::parse(link.text) else {
            continue;
        };
        if target.path.is_empty() {
            continue;
        }

        let Some(file) = root.resolve_link(target.path.as_ref(), directory) else {
            continue;
        };
        inputs.push(file.parent().unwrap_or(directory).to_owned());
        inputs.push(file);
    }

    inputs.sort_unstable();
    inputs.dedup();
    inputs
}

/// The labels a document's prose uses, which a reference definition could be named by.
///
/// Read from the prose the extractor finds, so code, link destinations, and titles never count.
/// Collected generously: any `[text]` may be a shortcut reference, so counting a label that is not
/// really a reference only means a definition is checked anyway. Two forms are exact, though. In a
/// full reference, `[text][label]`, only `label` names a definition, and the text of an inline
/// link, `[text](destination)`, names none. A label may continue onto the next line of its block,
/// and a backslash-escaped bracket is part of a label rather than one of its delimiters.
#[derive(Default)]
struct References {
    /// The labels used, each as [`normalized_label`] gives it.
    used: FxHashSet<String>,

    /// The text of a label still open at the end of the previous run of prose.
    pending: Option<String>,

    /// The label closed most recently, held until the next `[` shows whether it is the text of a
    /// full reference. It counts as used unless a label opened right after it closes.
    pending_text: Option<String>,
}

impl References {
    /// Ends the current block, so no label continues past it.
    fn end_block(&mut self) {
        self.pending = None;
        let text = self.pending_text.take();
        self.settle(text);
    }

    /// Adds the source between two runs of prose in one block to any label still open.
    fn carry(&mut self, gap: &str) {
        let Some(pending) = &mut self.pending else {
            return;
        };

        if gap.trim_start().starts_with("](") {
            // An inline link closes the open label, which was the link's text instead.
            self.pending = None;
            let text = self.pending_text.take();
            self.settle(text);
        } else {
            pending.push_str(gap);
        }
    }

    /// Collects the labels in the next run of prose in the current block.
    fn read(&mut self, prose: &str) {
        let mut carried = self.pending.take();
        let mut text = self.pending_text.take();
        let mut open = carried.is_some().then_some(0);
        let mut text_end = None;
        let mut bytes = prose.bytes().enumerate();

        while let Some((at, byte)) = bytes.next() {
            match byte {
                b'\\' => {
                    _ = bytes.next();
                }
                b'[' => {
                    if text_end != Some(at) {
                        self.settle(text.take());
                    }
                    open = Some(at + 1);
                    carried = None;
                }
                b']' => {
                    if let Some(start) = open.take() {
                        let mut label = carried.take().unwrap_or_default();
                        label.push_str(&prose[start..at]);

                        // A label that closes a full reference is not also the text of the next.
                        // Any other is held as text until the next `[` shows whether it is.
                        if text.is_none() && !prose[at + 1..].starts_with("[]") {
                            text = Some(label);
                            text_end = Some(at + 1);
                        } else {
                            text = None;
                            self.settle(Some(label));
                        }
                    }
                }
                _ => {}
            }
        }

        self.pending = open.map(|start| {
            let mut label = carried.unwrap_or_default();
            label.push_str(&prose[start..]);
            label
        });
        self.pending_text = text;
    }

    /// Counts `label`, if there is one, as used.
    fn settle(&mut self, label: Option<String>) {
        if let Some(label) = label {
            _ = self.used.insert(normalized_label(&label));
        }
    }
}

/// A label as Markdown matches it: by Unicode case folding, with runs of whitespace as one space.
///
/// The block-quote markers that open each of its continuation lines inside a quote are not part
/// of it.
fn normalized_label(label: &str) -> String {
    let mut lines = label.split('\n');
    let first = lines.next();

    first
        .into_iter()
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A char-array pattern matches any of its members, so trimming with the same characters in another order removes the same prefix.")]
        .chain(lines.map(|line| line.trim_start_matches(['>', ' ', '\t'])))
        .flat_map(str::split_whitespace)
        .flat_map(|word| iter::once(' ').chain(word.chars()))
        .skip(1)
        .default_case_fold()
        .collect()
}

#[cfg(test)]
mod tests {
    use core::fmt::Write as _;
    use std::{fs, io};

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::Span;
    use proptest::collection;
    use proptest::prelude::{Just, ProptestConfig, Strategy, any, prop_assert, prop_assert_eq, prop_oneof, proptest};
    use proptest::sample::select;
    use rustc_hash::FxHashMap;
    use tempfile::TempDir;

    use super::{
        Anchors, Target, anchors, cache_inputs, check as check_links, classify_metadata, decoded, heading, interpreted, nearby_files,
        nearest, normalized_label, read_markdown, rendered, replace_file, slug, targets,
    };
    use crate::project_root::ProjectRoot;

    /// One line of a generated document, and the link targets and anchors it contributes.
    #[derive(Debug, Clone)]
    enum Line {
        Prose(String),
        Inline(Vec<(String, String)>),
        Definition(String, String, Usage),
        Heading(usize, Vec<&'static str>),
        Explicit(&'static str),
        Fence,
        Code(String),
    }

    /// Where a generated definition's label is used, if anywhere.
    #[derive(Debug, Clone, Copy)]
    enum Usage {
        Before,
        After,
        Unused,
    }

    fn prose() -> impl Strategy<Value = String> {
        collection::vec(select(&["see", "café", "日本", "(aside)", "[note]", "a_b", "x: y"][..]), 0..4).prop_map(|words| words.join(" "))
    }

    /// A target and how it is written between the parentheses or after the colon.
    fn target() -> impl Strategy<Value = (String, String)> {
        let path = collection::vec(select(&["docs", "a(1)", "café", "x.md", "日本.md", "%20"][..]), 1..4).prop_map(|parts| parts.join("/"));
        let suffix = select(&["", "#intro", "?raw=1", "?raw=1#intro"][..]);
        (path, suffix).prop_flat_map(|(path, suffix)| {
            let target = format!("{path}{suffix}");
            prop_oneof![
                Just((target.clone(), target.clone())),
                Just((target.clone(), format!("{target} \"a title\""))),
                Just((target.clone(), format!("<{target}>"))),
            ]
        })
    }

    fn line() -> impl Strategy<Value = Line> {
        prop_oneof![
            prose().prop_map(Line::Prose),
            collection::vec(target(), 1..3).prop_map(Line::Inline),
            (target(), select(&[Usage::Before, Usage::After, Usage::Unused][..]))
                .prop_map(|((target, written), usage)| Line::Definition(target, written, usage)),
            (1..=6_usize, collection::vec(select(&["Intro", "set up", "café", "a1"][..]), 1..3))
                .prop_map(|(level, words)| Line::Heading(level, words)),
            select(&["top", "x-y", "über"][..]).prop_map(Line::Explicit),
            Just(Line::Fence),
            target().prop_map(|(_target, written)| Line::Code(written)),
        ]
    }

    /// The document `lines` make, the targets it links to, and the anchors it offers.
    fn document(lines: &[Line]) -> (String, Vec<String>, Vec<String>) {
        let (mut text, mut linked, mut offered) = (String::new(), Vec::new(), Vec::new());
        let mut seen: FxHashMap<String, usize> = FxHashMap::default();
        let mut fenced = false;
        for line in lines {
            match line {
                Line::Prose(words) => text.push_str(words),
                Line::Inline(inline) => {
                    for (target, written) in inline {
                        write!(text, "see [the page]({written}) ").expect("writing to a String cannot fail");
                        if !fenced {
                            linked.push(target.clone());
                        }
                    }
                }
                Line::Definition(target, written, usage) => {
                    // Each definition has a label of its own, so only its own use can select it.
                    let label = format!("label{}", text.len());
                    let definition = format!("[{label}]: {written}");
                    match usage {
                        Usage::Before => write!(text, "see [{label}]\n\n{definition}"),
                        Usage::After => write!(text, "\n{definition}\n\nsee [{label}]"),
                        Usage::Unused => write!(text, "\n{definition}"),
                    }
                    .expect("writing to a String cannot fail");
                    if !fenced && !matches!(usage, Usage::Unused) {
                        linked.push(target.clone());
                    }
                }
                Line::Heading(level, words) => {
                    write!(text, "{} {}", "#".repeat(*level), words.join(" ")).expect("writing to a String cannot fail");
                    if !fenced {
                        let slug = words.join(" ").to_lowercase().replace(' ', "-");
                        let count = seen.entry(slug.clone()).or_insert(0);
                        offered.push(if *count == 0 { slug } else { format!("{slug}-{count}") });
                        *count += 1;
                    }
                }
                Line::Explicit(name) => {
                    write!(text, "<a id=\"{name}\"></a>").expect("writing to a String cannot fail");
                    if !fenced {
                        offered.push((*name).to_owned());
                    }
                }
                Line::Fence => {
                    text.push_str("```");
                    fenced = !fenced;
                }
                Line::Code(written) => write!(text, "a `[shown]({written})` link").expect("writing to a String cannot fail"),
            }
            text.push('\n');
        }
        (text, linked, offered)
    }

    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

        #[test]
        fn a_document_yields_exactly_the_targets_and_anchors_it_writes(lines in collection::vec(line(), 0..12)) {
            let (text, linked, offered) = document(&lines);
            let found = targets(&text);

            for link in &found {
                prop_assert_eq!(text.get(link.span.start..link.span.end), Some(link.text), "{:?} in {:?}", link.span, text);
            }
            prop_assert_eq!(found.iter().map(|link| link.text).collect::<Vec<_>>(), linked, "{}", text);
            prop_assert_eq!(anchors(&text), offered, "{}", text);
        }

        #[test]
        fn every_target_span_slices_to_its_text_in_any_document(
            pieces in collection::vec(prop_oneof![
                select(&["](", ")", "(", "[", "]: ", "`", "```", "\n", " ", "<", ">", "#", "café", "x.md"][..]).prop_map(str::to_owned),
                any::<String>(),
            ], 0..24),
        ) {
            let text = pieces.concat();
            for link in targets(&text) {
                prop_assert!(link.span.start <= link.span.end && link.span.end <= text.len(), "{:?} in {:?}", link.span, text);
                prop_assert_eq!(text.get(link.span.start..link.span.end), Some(link.text), "{:?} in {:?}", link.span, text);
            }
            let _offered = anchors(&text);
        }
    }

    #[test]
    fn regression_link_check_continues_after_each_independent_target_outcome() {
        let directory = Utf8Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = ProjectRoot::new(directory).expect("checked-in crate directory");
        let path = directory.join("README.md");
        let source = concat!(
            "# Present\n",
            "[remote](https://example.test/guide)\n",
            "[outside](../../../../not-inside-the-project)\n",
            "[missing](regression-absent-target.md#fragment)\n",
            "[plain](src/links.rs)\n",
            "[unknown](src/links.rs#unknown)\n",
            "[valid](#present)\n",
            "[bad](#missing)\n",
        );
        let mut findings = Vec::new();
        check_links(&root, &path, source, &mut findings);
        assert_eq!(
            findings.iter().map(super::LinkFinding::target).collect::<Vec<_>>(),
            [
                "../../../../not-inside-the-project",
                "regression-absent-target.md#fragment",
                "#missing"
            ]
        );
        assert!(findings[2].is_missing_anchor());
        for finding in findings {
            assert_eq!(finding.span().slice(source), Some(finding.target()));
        }
    }

    #[test]
    fn regression_anchor_read_failure_does_not_hide_later_findings() {
        let directory = Utf8Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = ProjectRoot::new(directory).expect("checked-in crate directory");
        let source = "[unreadable](src/links.rs#fragment) [later](#absent)";
        let mut findings = Vec::new();
        super::check_with(&root, &directory.join("README.md"), source, &mut findings, |_path| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected anchor read denial"))
        });
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].target(), "src/links.rs#fragment");
        assert!(!findings[0].is_missing_anchor());
        assert_eq!(findings[1].target(), "#absent");
        assert!(findings[1].is_missing_anchor());
    }

    #[test]
    fn regression_empty_document_path_resolves_links_from_the_current_directory() {
        let root = ProjectRoot::new(Utf8Path::new(".")).expect("current checked-in directory");
        let mut findings = Vec::new();
        check_links(&root, Utf8Path::new(""), "[directory](.) [anchor](#absent)", &mut findings);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].target(), "#absent");
        assert!(findings[0].is_missing_anchor());
    }

    #[test]
    fn regression_fence_lines_are_not_anchors_and_indentation_does_not_change_fencing() {
        for marker in ["```", "~~~"] {
            let source = format!(
                "  {marker}markdown <a id=\"also-hidden\"></a>\n<a id=\"hidden\"></a>\n# Hidden\n  {marker}\n<a name=\"legacy\"></a>\n# Visible\n"
            );
            assert_eq!(anchors(&source), ["legacy", "visible"]);
        }
        assert_eq!(
            anchors("<a name=\"first\"></a><a id='second'></a><a name='third'></a><a id=\"fourth\"></a>"),
            ["first", "second", "third", "fourth"]
        );
        assert_eq!(heading(" ordinary prose"), None);
        assert_eq!(super::explicit("name=\"at-zero\""), ["at-zero"]);
        assert_eq!(super::explicit("<a id=\"abcdefgh\"></a><a id=\"x\"></a>"), ["abcdefgh", "x"]);
    }

    #[test]
    fn regression_target_classification_and_unescaped_borrowing_cover_nonlocal_spellings() {
        for remote in [
            "",
            "${root}/file",
            "{{site}}/file",
            "other/path://host",
            r"\\server\share",
            "a+b:target",
            "a-b:target",
            "a.b:target",
        ] {
            assert!(Target::parse(remote).is_none(), "{remote:?}");
        }
        let local = Target::parse(r"docs\trailing\\").expect("trailing separators do not make a local path a UNC path");
        assert_eq!(local.path, r"docs\trailing\");
        assert!(matches!(decoded("ordinary.md"), std::borrow::Cow::Borrowed("ordinary.md")));
        assert!(matches!(interpreted("ordinary.md"), std::borrow::Cow::Borrowed("ordinary.md")));
        assert_eq!(slug("under_score - café"), "under_score---café");
        assert_eq!(slug("A\0B"), "ab");
    }

    #[test]
    fn regression_fenced_targets_resume_with_exact_utf8_byte_spans() {
        for marker in ["```", "~~~"] {
            let source = format!("é before\n  {marker}markdown\n[hidden](hidden.md)\n  {marker}\n[visible](<café file.md> \"title\")\n");
            let found = targets(&source);
            assert_eq!(found.len(), 1, "{source:?}");
            assert_eq!(found[0].text, "café file.md");
            let start = source.find("café file.md").expect("target literal");
            assert_eq!(found[0].span, Span::new(start, start + "café file.md".len()));
        }
    }

    #[test]
    fn regression_reference_target_trimming_preserves_span_and_requires_a_line_start_label() {
        let source = "prose [not-a-definition]: nope.md [label]\n\n[label]:    <café file.md> \"title\"   \n";
        let found = targets(source);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "café file.md");
        let start = source.find("café file.md").expect("target");
        assert_eq!(found[0].span, Span::new(start, start + "café file.md".len()));
    }

    #[test]
    fn regression_inline_target_scanning_handles_matches_at_the_slice_edges() {
        let source = "](first.md)](second.md)";
        let found = targets(source);
        assert_eq!(found.iter().map(|link| link.text).collect::<Vec<_>>(), ["first.md", "second.md"]);
        for link in found {
            assert_eq!(link.span.slice(source), Some(link.text));
        }
        let found = targets("[](café) [](next.md)");
        assert_eq!(found.iter().map(|link| link.text).collect::<Vec<_>>(), ["café", "next.md"]);
    }

    fn tree() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        (guard, root)
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn write(root: &Utf8Path, name: &str, text: &str) -> Utf8PathBuf {
        let path = root.join(name);

        fs::create_dir_all(path.parent().expect("a joined path has a parent")).expect("a directory");

        fs::write(&path, text).expect("a written file");

        path
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn check(path: &Utf8Path, source: &str, out: &mut Vec<super::LinkFinding>) -> io::Result<()> {
        let root =
            ProjectRoot::new(path.parent().expect("a checked path has a parent")).map_err(|error| io::Error::other(error.to_string()))?;
        check_links(&root, path, source, out);
        Ok(())
    }

    #[test]
    fn a_link_to_a_file_that_is_not_there_is_reported() {
        let (_guard, root) = tree();
        let source = "See [the manual](docs/MANUAL.md) for more.\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "docs/MANUAL.md");
        assert_eq!(source.get(found[0].span().start..found[0].span().end), Some("docs/MANUAL.md"));
    }

    #[test]
    fn a_link_to_a_file_that_is_there_is_not_reported() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/MANUAL.md", "# Manual\n");
        let source = "See [the manual](docs/MANUAL.md), and [the directory](docs).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_missing_file_is_offered_the_names_beside_it() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/CONFIG.md", "# Config\n");
        let source = "See [config](docs/CONFG.md).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].suggestions().iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["docs/CONFIG.md"]
        );
    }

    #[test]
    fn an_anchor_that_the_target_does_not_have_is_reported() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/CONFIG.md", "# Config\n\n## Word lists\n");
        let source = "See [word lists](docs/CONFIG.md#word-list).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "docs/CONFIG.md#word-list");
        assert_eq!(
            found[0].suggestions().iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["docs/CONFIG.md#word-lists"]
        );
    }

    #[test]
    fn an_anchor_the_target_does_have_is_not_reported() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/CONFIG.md", "# Config\n\n## Word lists\n\n<a id=\"lists\"></a>\n");
        let source = "See [a](docs/CONFIG.md#word-lists) and [b](docs/CONFIG.md#lists).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn an_anchor_in_the_document_itself_is_resolved_against_the_text_in_hand() {
        let (_guard, root) = tree();
        let source = "# Title\n\n[here](#title) and [there](#nowhere).\n";
        let path = root.join("README.md");

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "#nowhere");
    }

    #[test]
    fn a_fragment_on_a_file_that_is_not_markdown_is_left_alone() {
        let (_guard, root) = tree();
        let _target = write(&root, "src/main.rs", "fn main() {}\n");
        let source = "See [main](src/main.rs#L1).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn an_absolute_url_is_never_looked_at() {
        let (_guard, root) = tree();
        let source = "[a](https://example.com/x.md) [b](//example.com/x) [c](mailto:a@example.com) [d](#) [e]({{ site.url }}/x)\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_link_shown_in_code_is_not_a_link_being_made() {
        let (_guard, root) = tree();
        let source = "Write `[text](missing.md)` like this.\n\n```md\n[text](also-missing.md)\n```\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_reference_definition_is_a_link_like_any_other() {
        let (_guard, root) = tree();
        let source = "See [the manual][manual].\n\n[manual]: docs/MANUAL.md \"The manual\"\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "docs/MANUAL.md");
        assert_eq!(source.get(found[0].span().start..found[0].span().end), Some("docs/MANUAL.md"));
    }

    #[test]
    fn a_title_and_angle_brackets_are_not_part_of_the_target() {
        let (_guard, root) = tree();
        let _target = write(&root, "a b.md", "# A\n");
        let source = "[a](<a b.md>) [b](a%20b.md) [c](a%20b.md \"title\")\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_headings_anchor_follows_the_rules_the_reader_will_be_using() {
        assert_eq!(slug("Word lists"), "word-lists");
        assert_eq!(slug("The `--in-diff` flag"), "the---in-diff-flag");
        assert_eq!(slug("What's new?"), "whats-new");
        assert_eq!(slug("SEC1 — Rotate the key"), "sec1--rotate-the-key");
        assert_eq!(slug("[A link](to.md) in a heading"), "a-link-in-a-heading");
    }

    #[test]
    fn a_repeated_heading_is_reachable_by_its_position() {
        let found = anchors("## Options\n\n## Options\n\n## Options\n");

        assert_eq!(found, vec!["options", "options-1", "options-2"]);
    }

    #[test]
    fn a_heading_inside_a_fence_is_not_a_heading() {
        let found = anchors("```\n# Not a heading\n```\n\n# A heading\n");

        assert_eq!(found, vec!["a-heading"]);
    }

    #[test]
    fn a_fence_closes_only_at_a_bare_run_of_its_own_delimiter_at_least_as_long() {
        assert_eq!(anchors("````\n```\n# Inner\n````\n# Visible\n"), ["visible"]);
        assert_eq!(anchors("```\n~~~\n# Inner\n```\n# Visible\n"), ["visible"]);
        assert_eq!(anchors("~~~\n```\n# Inner\n~~~\n# Visible\n"), ["visible"]);
        assert_eq!(anchors("```\n``` rust\n# Inner\n```\n# Visible\n"), ["visible"]);
        assert_eq!(anchors("```\n````  \n# Visible\n"), ["visible"]);
        assert_eq!(anchors("`` not a fence\n# Visible\n"), ["visible"]);
    }

    #[test]
    fn a_heading_is_recognized_by_its_hashes_and_its_space() {
        assert_eq!(heading("# Title"), Some("Title"));
        assert_eq!(heading("###### Deep"), Some("Deep"));
        assert_eq!(heading("## Closed ##"), Some("Closed"));
        assert_eq!(heading("####### Too deep"), None);
        assert_eq!(heading("#NoSpace"), None);
        assert_eq!(heading("Ordinary prose"), None);
    }

    #[test]
    fn both_spellings_of_an_explicit_anchor_are_read() {
        let found = anchors("<a id=\"one\"></a>\n<a name='two'></a>\n<a id='three'></a><a id=\"four\"></a>\n");

        assert_eq!(found, vec!["one", "two", "three", "four"]);
    }

    #[test]
    fn an_explicit_anchor_inside_a_backtick_fence_is_ignored() {
        let found = anchors("```\n<a id=\"x\"></a>\n```\n\n# Real\n");

        assert_eq!(found, vec!["real"]);
    }

    #[test]
    fn an_explicit_anchor_inside_a_tilde_fence_is_ignored() {
        let found = anchors("~~~\n<a id=\"x\"></a>\n~~~\n\n# Real\n");

        assert_eq!(found, vec!["real"]);
    }

    #[test]
    fn an_explicit_anchor_outside_a_fence_is_still_found() {
        let found = anchors("```\n<a id=\"hidden\"></a>\n```\n\n<a id=\"visible\"></a>\n");

        assert_eq!(found, vec!["visible"]);
    }

    #[test]
    fn a_fenced_only_anchor_creates_a_missing_anchor_finding() {
        let (_guard, root) = tree();
        let target_source = "# Title\n\n```\n<a id=\"x\"></a>\n```\n";
        let _target = write(&root, "target.md", target_source);
        let source = "See [here](target.md#x).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "anchor inside fence must not resolve: {found:?}");
        assert_eq!(found[0].target(), "target.md#x");
    }

    #[test]
    fn the_same_anchor_outside_a_fence_resolves() {
        let (_guard, root) = tree();
        let target_source = "# Title\n\n<a id=\"x\"></a>\n";
        let _target = write(&root, "target.md", target_source);
        let source = "See [here](target.md#x).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "anchor outside fence must resolve: {found:?}");
    }

    #[test]
    fn only_underscores_that_delimit_emphasis_leave_a_headings_anchor() {
        assert_eq!(
            anchors("## my_function\n## _emphasis_\n## __init__ and _x_y_\n## _private\n## `_raw_`\n"),
            ["my_function", "emphasis", "init-and-x_y", "_private", "_raw_"]
        );
    }

    #[test]
    fn an_attribute_that_merely_ends_in_id_or_name_is_not_an_anchor() {
        assert_eq!(anchors("<div data-id=\"x\" aria-name='y'></div>\n<a\tid=\"z\"></a>\n"), ["z"]);
    }

    #[test]
    fn an_anchor_after_an_attribute_that_merely_ends_in_its_name_is_still_found() {
        assert_eq!(super::explicit("<a data-id=\"x\" id=\"y\"></a>"), ["y"]);
    }

    #[test]
    fn an_underscore_run_beside_whitespace_neither_opens_nor_closes_emphasis() {
        assert_eq!(slug("a _ b_"), "a-_-b_");
        assert_eq!(slug("_a _"), "_a-_");
    }

    #[test]
    fn a_fragment_is_compared_after_percent_decoding() {
        let (_guard, root) = tree();
        let source = "## Café\n\n[a](#caf%C3%A9) [b](#caf%C3%A8)\n";
        let path = root.join("README.md");

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.iter().map(super::LinkFinding::target).collect::<Vec<_>>(), ["#caf%C3%A8"]);
    }

    #[test]
    fn parentheses_and_a_query_in_a_target_resolve_as_they_are_served() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/a(1).md", "# A\n");
        let _guide = write(&root, "guide.md", "# Guide\n");
        let source = "[a](docs/a(1).md) [b](guide.md?plain=1) [c](guide.md?plain=1#guide) [d](docs/b(1).md) \
            [e](docs/a\\(1\\).md) [f](docs\\a(1).md)\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.iter().map(super::LinkFinding::target).collect::<Vec<_>>(), ["docs/b(1).md"]);
    }

    #[test]
    fn a_heading_is_slugged_from_what_it_renders_to() {
        assert_eq!(rendered("The `--in-diff` flag"), "The --in-diff flag");
        assert_eq!(rendered("[A link](to.md) here"), "A link here");
        assert_eq!(rendered("An [unclosed link"), "An [unclosed link");
        assert_eq!(rendered("A [ref][label] link"), "A ref link");
    }

    #[test]
    fn a_target_that_cannot_be_read_offers_no_anchors_rather_than_failing() {
        let (_guard, root) = tree();
        let missing = root.join("gone.md");
        let mut cache = Anchors::new(&root.join("README.md"), "# Here\n");

        assert_eq!(
            cache
                .of(&missing, &mut super::markdown)
                .expect_err("a missing Markdown file cannot be read")
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            cache.of(&root.join("README.md"), &mut super::markdown).expect("cached"),
            Some(&vec![String::from("here")])
        );
    }

    #[test]
    fn a_lexically_normalized_link_to_the_current_directory_is_valid() {
        let (_guard, root) = tree();
        let source = "See [up](nope/..).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn escaping_and_non_local_targets_are_refused_without_suggestions() {
        let (_guard, root) = tree();
        let source = concat!(
            "[absolute](/outside/secret.md)\n",
            "[parent](../secret.md)\n",
            "[encoded](%2e%2e%2fsecret.md)\n",
            "[unc](%5c%5cserver%5cshare%5csecret.md)\n",
        );
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found.iter().all(|finding| finding.suggestions().is_empty()));
        assert!(found.iter().all(|finding| !finding.target().contains("sentinel")));
    }

    #[test]
    fn an_absolute_target_inside_the_project_remains_valid() {
        let (_guard, root) = tree();
        let target = write(&root, "docs/manual.md", "# Manual\n");
        let source = format!("[manual]({target})\n");
        let path = write(&root, "README.md", &source);

        let mut found = Vec::new();
        check(&path, &source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn target_specific_metadata_and_markdown_read_errors_are_local() {
        let (_guard, root) = tree();
        fs::create_dir(root.join("directory.md")).expect("Markdown-named directory");
        let source = "[nul](bad\0name.md) [directory](directory.md#heading)\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("the document check continues");

        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].target(), "bad\0name.md");
        assert_eq!(found[1].target(), "directory.md#heading");
    }

    #[test]
    fn a_link_through_an_escaping_symlink_is_refused() {
        use crate::test_links::symlink_dir;

        let (_guard, root) = tree();
        let outside = TempDir::new().expect("outside directory");
        fs::write(outside.path().join("secret.md"), "# Secret\n").expect("outside target");
        symlink_dir(outside.path(), root.join("escape"));
        let source = "[secret](escape/secret.md)\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].suggestions(), [] as [String; 0]);
    }

    #[test]
    fn an_attribute_whose_quote_never_closes_is_not_an_anchor() {
        assert_eq!(anchors("<a id=\"unclosed\n").len(), 0);
        assert_eq!(anchors("<a name='unclosed\n").len(), 0);
    }

    #[test]
    fn metadata_failures_are_not_reported_as_missing_targets() {
        assert!(!classify_metadata(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected denial"
        ))));
    }

    #[test]
    fn markdown_read_failures_are_not_treated_as_unknown_anchors() {
        let error = read_markdown(Utf8Path::new("manual.md"), |_path| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected denial"))
        })
        .expect_err("permission denial is not a non-Markdown target");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let read = |path: &Utf8Path| fs::read_to_string(path);
        let _error = read(Utf8Path::new("missing-markdown.md")).expect_err("the file is absent");
        assert_eq!(read_markdown(Utf8Path::new("source.rs"), read).expect("classified"), None);
    }

    #[test]
    fn a_bracketed_phrase_that_is_not_a_link_keeps_its_text() {
        assert_eq!(rendered("A [ref] alone"), "A ref alone");
    }

    #[test]
    fn a_name_far_from_everything_is_offered_nothing() {
        assert_eq!(nearest("zzzzzzzz", &["alpha", "beta"]).len(), 0);
        assert_eq!(nearest("alpah", &["alpha", "beta"]), vec!["alpha"]);
        assert_eq!(nearest("cat", &["hat", "bat"]), vec!["bat", "hat"]);
    }

    #[test]
    fn an_escape_that_is_not_one_is_left_as_written() {
        assert_eq!(decoded("a%20b.md"), "a b.md");
        assert_eq!(decoded("100%.md"), "100%.md");
        assert_eq!(decoded("plain.md"), "plain.md");
        assert_eq!(decoded("%FF.md"), "%FF.md");
    }

    #[test]
    fn a_line_with_an_unclosed_link_does_not_swallow_the_rest_of_the_file() {
        let found = targets("[a](one.md) and [b](two.md\nand [c](three.md)\n");

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].text, "one.md");
        assert_eq!(found[1].text, "three.md");
    }

    #[test]
    fn cache_inputs_ignores_links_that_are_not_into_this_tree_and_pure_anchors() {
        // An external URL is not `Target::parse`-able at all, and a bare `#section` parses to an
        // empty path: neither names a file this document's cache entry should depend on.
        let source = "[external](https://example.com/page)\n[anchor](#section)\n[local](guide.md)\n";

        let (_guard, root) = tree();
        let docs = root.join("docs");
        fs::create_dir(&docs).expect("docs directory");
        let confined = ProjectRoot::new(&root).expect("project root");
        let inputs = cache_inputs(&confined, &docs.join("README.md"), source);

        assert_eq!(inputs, [docs, root.join("docs/guide.md")]);
    }

    #[test]
    fn root_level_replacements_and_cache_inputs_need_no_parent_directory() {
        assert_eq!(replace_file("guide.md", "manual.md"), "manual.md");

        let (_guard, root) = tree();
        let confined = ProjectRoot::new(&root).expect("project root");
        let inputs = cache_inputs(&confined, &root.join("README.md"), "[guide](manual.md)");
        assert!(inputs.contains(&root.join("manual.md")));
    }

    #[test]
    fn a_label_is_matched_by_its_case_folded_words_without_quote_markers() {
        assert_eq!(normalized_label("The  Stra\u{df}e\n > big\n>\t> Guide"), "the strasse big guide");
    }

    #[test]
    fn a_suggested_file_name_reads_back_as_itself() {
        assert_eq!(replace_file("guid\\(1.md", "guide(1.md"), "guide%281.md");
        assert_eq!(replace_file("docs\\guid.md", "guide.md"), "docs\\guide.md");
        assert_eq!(replace_file("docs\\/guid.md", "guide.md"), "docs\\/guide.md");
        assert_eq!(replace_file("docs\\\\guid.md", "guide.md"), "docs\\\\guide.md");
        assert_eq!(replace_file("docs\\\\\\(.md", "guide.md"), "docs\\\\guide.md");
        assert_eq!(replace_file("docs\\guid.md", "_guid.md"), "docs\\\\_guid.md");
        assert_eq!(Target::parse("docs\\\\_guid.md").expect("a local target").path, "docs\\_guid.md");
        assert_eq!(replace_file("docs\\\\guid.md", "_guid.md"), "docs\\\\_guid.md");
        assert_eq!(replace_file("docs/guid.md", "_guid.md"), "docs/_guid.md");
        assert_eq!(replace_file("guid.md", "_guid.md"), "_guid.md");
        assert_eq!(
            replace_file("guid.md?next=docs/file#intro", "guide.md"),
            "guide.md?next=docs/file#intro"
        );
        assert_eq!(replace_file("guid.md?", "guide.md"), "guide.md?");
        assert_eq!(Target::parse("docs\\/guide.md").expect("a local target").path, "docs/guide.md");

        let name = "a b(c)<d>\\e%f#g?h\ti\u{e9}.md";
        let replacement = replace_file("docs/gu\\(id.md#intro", name);
        assert_eq!(replacement, "docs/a%20b%28c%29%3Cd%3E%5Ce%25f%23g%3Fh%09i\u{e9}.md#intro");

        let source = format!("[x]({replacement})\n");
        let found = found_in(&source);
        assert_eq!(found, [replacement.as_str()]);
        let target = Target::parse(found[0]).expect("a local target");
        assert_eq!(target.path, format!("docs/{name}"));
        assert_eq!(target.fragment, "intro");
    }

    #[test]
    fn a_directory_target_has_no_nearby_file_suggestions() {
        assert_eq!(nearby_files(Utf8Path::new("..")).len(), 0);
    }

    /// The link targets [`targets`] finds in `source`, in order.
    fn found_in(source: &str) -> Vec<&str> {
        targets(source).iter().map(|link| link.text).collect()
    }

    #[test]
    fn an_empty_or_code_indented_reference_definition_names_nothing() {
        for source in [
            "[docs]\n\n[docs]: \n",
            "[docs]\n\n[docs]: <>\n",
            "[docs]\n\n    [docs]: missing.md\n",
        ] {
            assert_eq!(found_in(source), [] as [&str; 0], "{source:?}");
        }
    }

    #[test]
    fn a_reference_definition_may_be_indented_up_to_three_spaces_and_omit_the_space() {
        for line in ["   [docs]: missing.md\n", "[docs]:missing.md\n"] {
            let source = format!("[docs]\n\n{line}");
            let start = source.find("missing.md").expect("every line names the target");
            assert_eq!(
                targets(&source).iter().map(|link| (link.text, link.span)).collect::<Vec<_>>(),
                [("missing.md", Span::new(start, start + "missing.md".len()))],
                "{line:?}"
            );
        }
    }

    #[test]
    fn only_a_referenced_definition_that_is_not_a_footnote_is_a_link() {
        let source = concat!(
            "Read [the Guide] and [it][Other  LABEL].\n",
            "\n",
            " [__cargo_doc2readme_dependencies_info]: ggGmYW0CYXZl\n",
            "[the guide]: guide.md\n",
            "[other label]: other.md\n",
            "[unused]: unused.md\n",
            "See [^note].\n",
            "\n",
            "  [^note]: Read [docs] and [lab\\]el].\n",
            "\n",
            "[docs]: docs.md\n",
            "[lab\\]el]: escaped.md\n",
        );

        assert_eq!(found_in(source), ["guide.md", "other.md", "docs.md", "escaped.md"]);
    }

    #[test]
    fn a_label_may_continue_onto_the_next_line_of_its_paragraph_only() {
        assert_eq!(found_in("See [the\n other].\n\n[the other]: multi.md\n"), ["multi.md"]);
        assert_eq!(found_in("> See [the\n> other].\n\n[the other]: quoted.md\n"), ["quoted.md"]);
        assert_eq!(found_in("[the\n\nother]\n\n[the other]: a.md\n"), [] as [&str; 0]);
        assert_eq!(found_in("[the\n```\nx\n```\nother]\n\n[the other]: a.md\n"), [] as [&str; 0]);
        assert_eq!(found_in("[the `x` [other]\n\n[other]: other.md\n"), ["other.md"]);
    }

    #[test]
    fn inline_link_text_code_and_titles_name_no_definition() {
        assert_eq!(
            found_in(concat!(
                "See [it](real.md), not `[metadata]`.\n",
                "\n",
                "[text](https://example.com \"[title]\")\n",
                "\n",
                "[it]: text.md\n",
                "[metadata]: unused.md\n",
                "[title]: unused.md\n",
            )),
            ["real.md", "https://example.com"]
        );
    }

    #[test]
    fn a_line_that_is_no_definition_is_prose_whose_labels_count() {
        assert_eq!(
            found_in(concat!(
                "[Note]: See [guide].\n",
                "\n",
                "Text\n",
                "[Other]: [docs] and [lab\\]:el].\n",
                "\n",
                "    [metadata]\n",
                "\n",
                "[guide]: guide.md\n",
                "[docs]: docs.md\n",
                "[metadata]: unused.md\n",
                "[lab\\]:el]: escaped.md\n",
            )),
            ["guide.md", "docs.md", "escaped.md"]
        );
    }

    #[test]
    fn a_definition_title_holds_no_link() {
        for source in [
            "[unused]: https://example.com \"See [a](missing.md)\"\n",
            "[unused]: <> \"See [a](missing.md)\"\n",
        ] {
            assert_eq!(found_in(source), [] as [&str; 0], "{source:?}");
        }
    }

    #[test]
    fn a_definition_may_follow_a_quoted_heading_or_a_comment() {
        for opener in ["> # Quoted heading", "<!-- spellotron:ignore-next-line -->"] {
            let source = format!("{opener}\n[docs]: missing.md\n\nSee [docs].\n");
            assert_eq!(found_in(&source), ["missing.md"], "{source:?}");
        }
    }

    #[test]
    fn only_the_label_of_a_full_reference_names_a_definition() {
        assert_eq!(
            found_in("[Install][setup]\n\n  [Install]: missing.md\n[setup]: https://example.com\n"),
            ["https://example.com"]
        );
        assert_eq!(found_in("[a][b][c]\n\n[a]: a.md\n[b]: b.md\n[c]: c.md\n"), ["b.md", "c.md"]);
        assert_eq!(found_in("[docs][]\n\n[docs]: docs.md\n"), ["docs.md"]);
        assert_eq!(found_in("[docs][] here\n\n[docs]: docs.md\n"), ["docs.md"]);
        assert_eq!(
            found_in("[guide][docs ](recommended) c]\n\n[guide]: guide.md\n[docsc]: dc.md\n"),
            ["recommended", "guide.md"]
        );
        assert_eq!(
            found_in("See [docs].\n\n[docs]: first.md\n[docs]: second.md\n[DOCS]: third.md\n"),
            ["first.md"]
        );
        assert_eq!(found_in("See [docs].\n\n[docs]: <>\n[docs]: second.md\n"), [] as [&str; 0]);
    }

    #[test]
    fn the_text_before_a_label_that_never_closes_is_a_shortcut_reference() {
        // The inline link closes `docs`, which is its text, so `guide` alone is a reference.
        assert_eq!(
            found_in("[guide][docs](recommended) here.\n\n[guide]: guide.md\n[docs]: docs.md\n"),
            ["recommended", "guide.md"]
        );
        assert_eq!(found_in("[guide][docs\n\nMore.\n\n[guide]: guide.md\n"), ["guide.md"]);
        assert_eq!(found_in("[guide]: guide.md\n\n[guide][docs"), ["guide.md"]);
        assert_eq!(
            found_in("[guide][docs [other]\n\n[guide]: guide.md\n[other]: other.md\n"),
            ["guide.md", "other.md"]
        );
    }

    #[test]
    fn labels_match_by_unicode_case_folding() {
        assert_eq!(found_in("[STRASSE]\n\n[Straße]: z.md\n"), ["z.md"]);
        assert_eq!(
            found_in("[Street names][STRASSE]\n\n[Straße]: streets.md\n[street names]: unused.md\n"),
            ["streets.md"]
        );
    }

    #[test]
    fn a_malformed_inline_link_leaves_the_links_after_it_intact() {
        assert_eq!(found_in("[a](x.md \"Version (\") and [b](y.md)\n"), ["x.md", "y.md"]);
        assert_eq!(found_in("[a](x 't' y) and [b](y.md)\n"), ["y.md"]);
    }

    #[test]
    fn a_backslash_escapes_only_punctuation_in_a_destination() {
        assert_eq!(found_in("[a](docs/my\\ file.md)\n"), [] as [&str; 0]);
        assert_eq!(found_in("[a](docs/a\\)b.md)\n"), ["docs/a\\)b.md"]);
        assert_eq!(found_in("[a](README.md\u{a0}qiuck)\n"), ["README.md\u{a0}qiuck"]);
    }

    #[test]
    fn only_a_closed_backtick_run_opens_a_code_span() {
        assert_eq!(
            found_in(concat!(
                "Use a ` character, [docs], and [a](qiuck.md).\n",
                "\n",
                "See ``[code` ``.\n",
                "\n",
                "[docs]: https://example.com \"[metadata]\"\n",
                "[metadata]: unused.md\n",
                "[code`]: unused.md\n",
            )),
            ["qiuck.md", "https://example.com"]
        );
    }

    #[test]
    fn code_blocks_hide_links_only_until_they_close() {
        assert_eq!(found_in("````\n```\n````\n[docs]\n\n[docs]: qiuck.md\n"), ["qiuck.md"]);
        assert_eq!(found_in("~~~\n~~~\u{a0}\n[guide](missing.md)\n"), ["missing.md"]);
        assert_eq!(found_in("Text\n\n    [a](qiuck.md)\n"), [] as [&str; 0]);
    }

    #[test]
    fn fences_blocks_empty_targets_and_escaped_angle_brackets_match_the_extractor() {
        for source in [
            "[docs\n\nfoo]\n\n[docsfoo]: qiuck.md\n",
            "[docs\n \t\nfoo]\n\n[docs foo]: qiuck.md\n",
            "```\n```rust\n[a](qiuck.md)\n```\n",
            "```\n```x\n[a](qiuck.md)\n```\n",
            "````\n```\n[a](qiuck.md)\n````\n",
            "[x]\n\n[x]: <>\n",
            "[ab] [axyzzyb]\n\n[a b]: qiuck.md\n",
        ] {
            assert!(targets(source).is_empty(), "{source:?}");
        }
        assert_eq!(
            targets("``\n[a](qiuck.md)\n").iter().map(|link| link.text).collect::<Vec<_>>(),
            ["qiuck.md"]
        );
        assert_eq!(
            targets("[the\n`guide`\nother]\n\n[the `guide` other]: missing.md\n")
                .iter()
                .map(|link| link.text)
                .collect::<Vec<_>>(),
            ["missing.md"]
        );
        let source = "[docs]\n\n[docs]: <docs/a\\>b.md>\n[a](<c\\>d.md> \"t\") [b](<e\\\\>)\n";
        let found = targets(source);
        assert_eq!(
            found.iter().map(|link| link.text).collect::<Vec<_>>(),
            ["docs/a\\>b.md", "c\\>d.md", "e\\\\"]
        );
        assert!(found.iter().all(|link| &source[link.span.start..link.span.end] == link.text));
    }

    #[test]
    fn a_colon_after_a_non_scheme_character_remains_a_local_path() {
        assert!(Target::parse("not_a_scheme:file.md").is_some());
    }

    #[test]
    fn tolerance_grows_by_one_edit_per_four_characters_between_one_and_five() {
        assert_eq!(
            [0, 3, 4, 7, 8, 12, 16, 20, 24, 100].map(|count| super::tolerance(&"é".repeat(count))),
            [1, 1, 1, 1, 2, 3, 4, 5, 5, 5]
        );
    }

    #[test]
    fn nearest_excludes_names_beyond_tolerance_and_keeps_the_best_three() {
        assert_eq!(nearest("abcd", &["abxy", "abcx"]), ["abcx"]);
        assert_eq!(nearest("cat", &["vat", "rat", "mat", "hat", "bat"]), ["bat", "hat", "mat"]);
    }

    #[test]
    fn the_long_markdown_extension_is_read_for_anchors() {
        let read = |_path: &Utf8Path| Ok(String::from("# Title\n"));
        assert_eq!(
            read_markdown(Utf8Path::new("guide.MARKDOWN"), read).expect("injected read"),
            Some(vec![String::from("title")])
        );
    }

    #[test]
    fn cache_inputs_of_an_unparented_document_resolve_from_the_current_directory() {
        let root = ProjectRoot::new(Utf8Path::new(".")).expect("current checked-in directory");
        let current = Utf8PathBuf::from_path_buf(std::env::current_dir().expect("readable current directory")).expect("UTF-8 path");
        assert_eq!(
            cache_inputs(&root, Utf8Path::new(""), "[guide](manual.md)"),
            [current.clone(), current.join("manual.md")]
        );
    }

    #[test]
    fn cache_inputs_skip_escaping_links_and_are_sorted_without_duplicates() {
        let (_guard, root) = tree();
        let confined = ProjectRoot::new(&root).expect("project root");
        let source = "[outside](../outside.md)\n[b](b.md)\n[a](a.md)\n[again](a.md)\n";
        assert_eq!(
            cache_inputs(&confined, &root.join("README.md"), source),
            [root.clone(), root.join("a.md"), root.join("b.md")]
        );
    }
}
