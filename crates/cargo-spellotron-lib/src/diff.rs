// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Restricting a run to the lines a unified diff adds or changes.

use core::ops::RangeInclusive;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;

use camino::{Utf8Path, Utf8PathBuf};

use crate::profile::{relative_path, relative_to};
use crate::{Error, IoOperation};

/// The largest caller-supplied patch accepted from either a file or standard input.
pub(crate) const MAX_DIFF_BYTES: usize = 256 * 1024 * 1024;

/// The current-file lines touched by a caller-supplied unified diff.
#[derive(Debug, Default)]
pub(crate) struct Diff {
    root: Utf8PathBuf,
    files: HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>>,
    sources: HashMap<Utf8PathBuf, Utf8PathBuf>,
    selected_lines: usize,
}

#[derive(Default)]
struct DiffParser {
    files: HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>>,
    sources: HashMap<Utf8PathBuf, Utf8PathBuf>,
    destination_prefix: Option<String>,
    file: FileState,
    line_number: usize,
    old_remaining: usize,
    new_remaining: usize,
    selected_lines: usize,
    hunk_just_finished: bool,
}

#[derive(Default)]
enum FileState {
    #[default]
    Idle,
    SourceHeader(Option<String>),
    Headers {
        current: Option<(Utf8PathBuf, Utf8PathBuf)>,
        has_hunk: bool,
    },
}

impl Diff {
    /// Reads a unified diff from `path`, or standard input when `path` is `-`.
    pub(crate) fn read(path: &Utf8Path) -> Result<Self, Error> {
        // #[gamma::skip(cond.always_false, tag = "native-boundary", reason = "Only the '-' operand differs: the original reads the process's standard input, which tests may not read, and the mutant opens a file named '-'. read_input covers the standard-input parsing with an in-memory reader.")]
        // #[gamma::skip(cond.always_true, cond.negate, relational.eq_to_ne, tag = "timeout", reason = "Routing a named diff file to standard input blocks reading the test harness's standard input.")]
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "native-boundary", reason = "Changing the '-' operand only swaps which path spelling reads the process's standard input; distinguishing the variants requires either the original or the mutant to read standard input, which tests may not do.")]
        if path == "-" {
            return Self::read_input(&mut io::stdin());
        }

        let mut file = File::open(path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.to_owned(),
            source,
        })?;
        let text = read_limited(&mut file, IoOperation::Read, path)?;

        Self::parse(&text)
    }

    fn read_input(input: &mut dyn io::Read) -> Result<Self, Error> {
        let path = Utf8Path::new("<standard input>");
        let text = read_limited(input, IoOperation::Input, path)?;

        Self::parse(&text)
    }

    /// Parses added and replacement lines from a unified diff.
    pub(crate) fn parse(text: &str) -> Result<Self, Error> {
        let mut parser = DiffParser::default();
        for (index, raw_line) in text.split_terminator('\n').enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            parser.parse_line(index + 1, line)?;
        }

        parser.finish()
    }

    /// Resolves the path spellings in the diff against the files selected for checking.
    pub(crate) fn resolve(&mut self, root: &Utf8Path, candidates: &[Utf8PathBuf]) -> Result<(), Error> {
        if self.selected_lines == 0 {
            return Err(invalid_diff(
                "the diff selects no added or replacement lines; supply a patch with current-file lines to check",
            ));
        }

        let relative: Vec<Utf8PathBuf> = candidates.iter().map(|path| relative_to(root, path)).collect();
        let known: HashSet<&Utf8Path> = relative.iter().map(Utf8PathBuf::as_path).collect();
        let parsed = core::mem::take(&mut self.files);
        let mut resolved: HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>> = HashMap::new();

        for (path, ranges) in parsed {
            let raw = self.sources.get(&path).unwrap_or(&path);
            if let Some(found) = locate(root, &path, raw, &known) {
                resolved.entry(found).or_default().extend(ranges);
            }
        }

        normalize(&mut resolved);
        self.root = root.to_owned();
        self.files = resolved;
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Each production caller (commands/check.rs, commands/baseline.rs, commands/fix.rs) reads a new Diff, resolves it once, then only queries touches/touches_line. sources is only read inside resolve; retaining it after that sole resolve changes unused allocations, not filtering or reports. Re-resolving a private Diff against a different root/candidate set is not a production path, so no artificial repeated-resolve contract is asserted.")]
        self.sources.clear();

        if self.files.is_empty() {
            return Err(invalid_diff(
                "the diff's added or replacement lines do not belong to any selected project file; check the patch paths and file selection",
            ));
        }

        Ok(())
    }

    #[must_use]
    pub(crate) fn touches(&self, path: &Utf8Path) -> bool {
        self.files.contains_key(relative_path(&self.root, path))
    }

    #[must_use]
    pub(crate) fn touches_line(&self, path: &Utf8Path, line: usize) -> bool {
        self.files.get(relative_path(&self.root, path)).is_some_and(|ranges| {
            ranges
                .binary_search_by(|range| {
                    if line < *range.start() {
                        core::cmp::Ordering::Greater
                    } else if line > *range.end() {
                        core::cmp::Ordering::Less
                    } else {
                        core::cmp::Ordering::Equal
                    }
                })
                .is_ok()
        })
    }
}

impl DiffParser {
    fn parse_line(&mut self, number: usize, line: &str) -> Result<(), Error> {
        if self.old_remaining > 0 || self.new_remaining > 0 {
            self.parse_hunk_line(number, line)
        } else {
            self.parse_header_line(number, line)
        }
    }

    fn parse_hunk_line(&mut self, number: usize, line: &str) -> Result<(), Error> {
        match line.as_bytes().first().copied() {
            Some(b'+') if self.new_remaining > 0 => {
                if let FileState::Headers {
                    current: Some((path, _raw)),
                    ..
                } = &self.file
                {
                    // Extend the last range when the line is contiguous, avoiding a
                    // per-line clone and a post-parse sort+merge pass.
                    if let Some(ranges) = self.files.get_mut(path) {
                        match ranges.last_mut() {
                            Some(last) if last.end().checked_add(1) == Some(self.line_number) => {
                                *last = *last.start()..=self.line_number;
                            }
                            _ => ranges.push(self.line_number..=self.line_number),
                        }
                    } else {
                        let _new = self
                            .files
                            .insert(path.clone(), std::iter::once(self.line_number..=self.line_number).collect());
                    }
                    self.selected_lines += 1;
                }
                self.advance_line(number)?;
                self.new_remaining -= 1;
            }
            Some(b'-') if self.old_remaining > 0 => self.old_remaining -= 1,
            Some(b' ') if self.old_remaining > 0 && self.new_remaining > 0 => {
                self.advance_line(number)?;
                self.old_remaining -= 1;
                self.new_remaining -= 1;
            }
            Some(b'\\') if line == r"\ No newline at end of file" => {}
            _ => {
                return Err(invalid_diff(format!(
                    "line {number} does not satisfy the current hunk's declared old/new line counts"
                )));
            }
        }
        // #[gamma::skip(logical.and_remove_left, logical.and_remove_right, logical.and_to_or, tag = "equivalent", reason = "The flag is read only by parse_header_line, which runs only when both remaining counts are zero, where every variant is true. While either count is nonzero the next line is a hunk line that recomputes the flag, and finish never reads it.")]
        self.hunk_just_finished = self.old_remaining == 0 && self.new_remaining == 0;
        Ok(())
    }

    fn advance_line(&mut self, number: usize) -> Result<(), Error> {
        self.line_number = self
            .line_number
            .checked_add(1)
            .ok_or_else(|| invalid_diff(format!("line {number} overflows the current-file line number")))?;
        Ok(())
    }

    fn parse_header_line(&mut self, number: usize, line: &str) -> Result<(), Error> {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            self.start_file(number, rest)?;
        } else if let Some(rest) = line.strip_prefix("--- ") {
            self.start_headers(number, rest)?;
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            self.complete_headers(number, rest)?;
        } else if let Some(rest) = line.strip_prefix("@@") {
            self.start_hunk(number, rest)?;
        } else if
        // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "When the flag is false the mutant's body assigns false to it, a no-op, while the original falls through to the next branch, which also requires the flag and so accepts the line; both return Ok with the flag still false.")]
        self.hunk_just_finished && line == "-- " {
            // The signature separator `git format-patch` writes after the last hunk.
            self.hunk_just_finished = false;
        } else if self.hunk_just_finished
            && (
                // #[gamma::skip(logical.and_remove_right, tag = "equivalent", reason = "The marker begins with a backslash, so any line whose first byte is '+', '-' or ' ' already differs from it; the inequality is always true when the left operand is.")]
                // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "The inequality is evaluated only for lines whose first byte is '+', '-' or ' ', which are never empty and never equal 'xyzzy', so comparing against either replacement is always true, like comparing against the marker.")]
                matches!(line.as_bytes().first(), Some(b'+' | b'-' | b' ')) && line != r"\ No newline at end of file"
            )
        {
            return Err(invalid_diff(format!(
                "line {number} continues a hunk after its declared old/new line counts were consumed"
            )));
        }
        Ok(())
    }

    fn start_file(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        if matches!(self.file, FileState::SourceHeader(_)) {
            return Err(invalid_diff(format!(
                "line {number} starts a new file before the previous `---` header has a matching `+++` header"
            )));
        }
        if matches!(self.file, FileState::Headers { has_hunk: false, .. }) {
            return Err(invalid_diff(format!(
                "line {number} starts a new file before the previous file headers have a hunk"
            )));
        }
        self.destination_prefix = git_destination_prefix(rest);
        self.file = FileState::Idle;
        self.hunk_just_finished = false;
        Ok(())
    }

    fn start_headers(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        if matches!(self.file, FileState::SourceHeader(_)) {
            return Err(invalid_diff(format!("line {number} repeats a `---` file header")));
        }
        if matches!(self.file, FileState::Headers { has_hunk: false, .. }) {
            return Err(invalid_diff(format!(
                "line {number} starts new file headers before the previous file headers have a hunk"
            )));
        }
        self.file = FileState::SourceHeader(header_path(rest).map(Cow::into_owned));
        self.hunk_just_finished = false;
        Ok(())
    }

    fn complete_headers(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        let FileState::SourceHeader(source_path) = &self.file else {
            return Err(invalid_diff(format!(
                "line {number} has a `+++` file header without a preceding `---` header"
            )));
        };
        let current = destination_path(rest, self.destination_prefix.as_deref(), source_path.as_deref());
        if let Some((path, raw)) = &current {
            let _replaced = self.sources.insert(path.clone(), raw.clone());
        }
        self.file = FileState::Headers { current, has_hunk: false };
        // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "The SourceHeader state is set only by start_headers, which clears the flag, and every line between it and this header either errors or leaves the flag untouched, so the flag is already false here.")]
        self.hunk_just_finished = false;
        Ok(())
    }

    fn start_hunk(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        let FileState::Headers { has_hunk, .. } = &mut self.file else {
            return Err(invalid_diff(format!("line {number} starts a hunk before complete file headers")));
        };
        let (start, old_count, new_count) =
            hunk_header(rest).ok_or_else(|| invalid_diff(format!("line {number} has a malformed hunk header")))?;
        self.line_number = start;
        self.old_remaining = old_count;
        self.new_remaining = new_count;
        *has_hunk = true;
        // #[gamma::skip(logical.and_remove_left, logical.and_remove_right, logical.and_to_or, tag = "equivalent", reason = "The variants differ only when exactly one count is zero; the other count then keeps the parser in hunk mode, whose next line recomputes the flag, and finish never reads it.")]
        self.hunk_just_finished = old_count == 0 && new_count == 0;
        Ok(())
    }

    fn finish(mut self) -> Result<Diff, Error> {
        if self.old_remaining > 0 || self.new_remaining > 0 {
            return Err(invalid_diff(format!(
                "the diff ends before a hunk consumes its declared old/new line counts ({} old, {} new remain)",
                self.old_remaining, self.new_remaining
            )));
        }
        if matches!(self.file, FileState::SourceHeader(_)) {
            return Err(invalid_diff("the diff ends after a `---` header without a matching `+++` header"));
        }
        if matches!(self.file, FileState::Headers { has_hunk: false, .. }) {
            return Err(invalid_diff("the diff ends after file headers without a hunk"));
        }

        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "finish retains only source paths with additions, but resolve only looks up sources for paths already present in files. Context/deletion-only source entries are never iterated or reported; removing retain only keeps unused map allocations.")]
        self.sources.retain(|path, _raw| self.files.contains_key(path));

        // Contiguous lines are coalesced while parsing, but a file named by several sections may
        // still hold ranges out of order or overlapping until `resolve` sorts and merges them.

        Ok(Diff {
            root: Utf8PathBuf::new(),
            files: self.files,
            sources: self.sources,
            selected_lines: self.selected_lines,
        })
    }
}

pub(crate) fn restrict(files: &mut Vec<Utf8PathBuf>, diff: &Diff) {
    files.retain(|path| diff.touches(path));
}

fn normalize(files: &mut HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>>) {
    for ranges in files.values_mut() {
        ranges.sort_unstable_by_key(|range| *range.start());
        let mut merged: Vec<RangeInclusive<usize>> = Vec::with_capacity(ranges.len());

        for range in ranges.drain(..) {
            if let Some(previous) = merged.last_mut()
                && (*range.start() <= *previous.end() || previous.end().checked_add(1) == Some(*range.start()))
            {
                let end = (*previous.end()).max(*range.end());
                *previous = *previous.start()..=end;
            } else {
                merged.push(range);
            }
        }

        *ranges = merged;
    }
}

fn read_limited(input: &mut dyn io::Read, operation: IoOperation, path: &Utf8Path) -> Result<String, Error> {
    // #[gamma::skip(expr.decrement, expr.increment, tag = "resource-boundary", reason = "A one-byte shift of the 256 MiB limit is observable only by buffering an input of exactly that size; read_limited_to's boundary is tested with small limits.")]
    read_limited_to(input, operation, path, MAX_DIFF_BYTES)
}

fn read_limited_to(input: &mut dyn io::Read, operation: IoOperation, path: &Utf8Path, limit: usize) -> Result<String, Error> {
    let mut bytes = Vec::new();
    let mut buffer = [
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "The input read overwrites every byte in buffer[..read] before that slice is appended. Initialized bytes after read are never observed, including EOF and error paths.")]
    0u8; 8192];

    while bytes.len() <= limit {
        let remaining = limit.saturating_add(1).saturating_sub(bytes.len());
        let capacity = buffer.len().min(remaining);
        let read = input.read(&mut buffer[..capacity]).map_err(|source| Error::Io {
            operation,
            path: path.to_owned(),
            source,
        })?;
        if
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        read ==
        // #[gamma::skip(literal.int_increment, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        0
        {
            // #[gamma::skip(loop.break_to_continue, loop.delete_break, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }

    if bytes.len() > limit {
        return Err(invalid_diff(format!(
            "{path} exceeds the {} MiB unified-diff input limit; narrow or split the patch",
            limit / (1024 * 1024)
        )));
    }

    String::from_utf8(bytes).map_err(|source| Error::Io {
        operation,
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })
}

fn invalid_diff(detail: impl Into<String>) -> Error {
    Error::Setting {
        key: String::from("--in-diff"),
        detail: detail.into(),
    }
}

fn header_path(rest: &str) -> Option<Cow<'_, str>> {
    let path = if rest.starts_with('"') {
        let (path, _after) = unquoted(rest)?;
        Cow::Owned(path)
    } else {
        Cow::Borrowed(rest.split('\t').next().unwrap_or(rest).trim())
    };
    // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "An empty header path yields no destination because destination_path rejects an empty stripped path, and as a source it derives no prefix because split_first_segment finds no '/', exactly as when it is None.")]
    (!path.is_empty() && path != "/dev/null").then_some(path)
}

/// The path git wrote as a C-quoted string at the start of `text`, and the text after its closing
/// quote.
///
/// git quotes a name holding a byte outside printable ASCII, a `"`, or a `\`, writing each such byte
/// as an escape and a non-ASCII character as the octal escapes of its UTF-8 bytes. `None` when the
/// quote never closes or the bytes are not UTF-8, since no selected file could have that name.
fn unquoted(text: &str) -> Option<(String, &str)> {
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Every caller passes text that starts with a quote: header_path and quoted_destination_prefix check for a leading quote first, and the matched space-quote pair leaves the quote at index + 1, so strip_prefix always returns Some.")]
    let mut bytes = text.strip_prefix('"')?.bytes().enumerate();
    let mut path = Vec::new();

    while let Some((at, byte)) = bytes.next() {
        match byte {
            b'"' => {
                // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "at indexes the text after the opening quote, so the closing ASCII quote sits at at + 1 in text; at + 2 is then a char boundary no greater than the length and get always returns Some.")]
                let after = text.get(at + 2..)?;
                return String::from_utf8(path).ok().map(|path| (path, after));
            }
            b'\\' => {
                let (_at, escape) = bytes.next()?;
                let decoded = match escape {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'0'..=b'3' => {
                        let (_at, second) = bytes.next()?;
                        let (_at, third) = bytes.next()?;
                        let digits = [escape, second, third];
                        if !digits.iter().all(|digit| matches!(digit, b'0'..=b'7')) {
                            return None;
                        }
                        digits.iter().fold(0, |value, digit| value * 8 + (digit - b'0'))
                    }
                    other => other,
                };
                path.push(decoded);
            }
            other => path.push(other),
        }
    }

    None
}

fn destination_path(rest: &str, destination_prefix: Option<&str>, source_path: Option<&str>) -> Option<(Utf8PathBuf, Utf8PathBuf)> {
    let raw = header_path(rest)?;
    let raw = raw.as_ref();
    let prefix = destination_prefix
        .or_else(|| {
            let source = source_path?;
            derived_prefix(source, raw)
        })
        .unwrap_or("b/");
    let path = raw.strip_prefix(prefix).unwrap_or(raw);
    (!path.is_empty()).then(|| (Utf8PathBuf::from(path), Utf8PathBuf::from(raw)))
}

fn git_destination_prefix(rest: &str) -> Option<String> {
    if rest.starts_with('"') || rest.ends_with('"') {
        return quoted_destination_prefix(rest);
    }

    rest.match_indices(' ').find_map(|(index, _space)| {
        // #[gamma::skip(try.propagate_to_unwrap, range.exclusive_to_inclusive, tag = "equivalent", reason = "index is the position of an ASCII space, so both index and index + 1 are char boundaries and get always returns Some; including the space changes nothing after trim.")]
        let source = rest.get(..index)?.trim();
        // #[gamma::skip(try.propagate_to_unwrap, literal.int_decrement, tag = "equivalent", reason = "index is the position of an ASCII space within rest, so index + 1 cannot overflow and is a char boundary, making both Options Some; starting at the space instead changes nothing after trim.")]
        let destination = rest.get(index.checked_add(1)?..)?.trim();
        derived_prefix(source, destination).map(str::to_owned)
    })
}

/// The destination prefix of a `diff --git` line on which git quoted either name.
///
/// A quoted name ends at its closing quote, so the two names split there rather than at a space.
/// When only the second is quoted, its opening quote is the first ` "` from which the rest of the
/// line reads as exactly one quoted name, since a `"` inside it is always escaped.
fn quoted_destination_prefix(rest: &str) -> Option<String> {
    let (source, destination) = if rest.starts_with('"') {
        let (source, after) = unquoted(rest)?;
        let after = after.strip_prefix(' ')?;
        let destination = if after.starts_with('"') {
            let (destination, tail) = unquoted(after)?;
            tail.is_empty().then_some(destination)?
        } else {
            after.to_owned()
        };
        (source, destination)
    } else {
        rest.match_indices(" \"").find_map(|(index, _quote)| {
            let (destination, tail) = unquoted(
                // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "index is the position of the ASCII space in a matched space-quote pair, so index + 1 is the quote's position, a char boundary below the length, and get always returns Some.")]
                rest.get(index + 1..)?,
            )?;
            tail.is_empty()
                .then(|| (rest.get(..index).unwrap_or_default().to_owned(), destination))
        })?
    };

    derived_prefix(&source, &destination).map(str::to_owned)
}

fn derived_prefix<'a>(source: &str, destination: &'a str) -> Option<&'a str> {
    if source == destination {
        return Some("");
    }
    let (_source_prefix, source_tail) = split_first_segment(source)?;
    let (destination_prefix, destination_tail) = split_first_segment(destination)?;
    (source_tail == destination_tail && !destination_tail.is_empty()).then_some(destination_prefix)
}

fn split_first_segment(path: &str) -> Option<(&str, &str)> {
    let slash = path.find('/')?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "find returns the index of a byte inside path, which is below usize::MAX, so adding one cannot overflow.")]
    let split = slash.checked_add(1)?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "split directly follows an ASCII '/' inside path, so it is a char boundary no greater than the length and get returns Some.")]
    let prefix = path.get(..split)?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "prefix ends at and includes the '/' found above, so stripping that suffix always succeeds.")]
    let segment = prefix.strip_suffix('/')?;
    if segment.is_empty() || segment == "." || segment == ".." {
        return None;
    }
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "split directly follows an ASCII '/' inside path, so it is a char boundary no greater than the length and get returns Some.")]
    Some((prefix, path.get(split..)?))
}

fn locate(root: &Utf8Path, path: &Utf8Path, raw: &Utf8Path, known: &HashSet<&Utf8Path>) -> Option<Utf8PathBuf> {
    for candidate in [path, raw] {
        let candidate = normalize_diff_path(candidate)?;
        if known.contains(candidate.as_path()) {
            return Some(candidate);
        }

        let project = root.file_name()?;
        if candidate.components().next().is_some_and(|component| component.as_str() == project) {
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "The enclosing condition requires the first component to equal project, so strip_prefix(project) always succeeds.")]
            let relative = candidate.strip_prefix(project).ok()?;
            if known.contains(relative) {
                return Some(relative.to_owned());
            }
        }
    }

    None
}

fn normalize_diff_path(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut normalized = Utf8PathBuf::new();

    for component in path.components() {
        match component {
            camino::Utf8Component::CurDir => {}
            camino::Utf8Component::Normal(part) => normalized.push(part),
            camino::Utf8Component::ParentDir | camino::Utf8Component::RootDir | camino::Utf8Component::Prefix(_) => {
                return None;
            }
        }
    }

    Some(normalized)
}
fn hunk_header(rest: &str) -> Option<(usize, usize, usize)> {
    let mut fields = rest.split_whitespace();
    let old = fields.next()?.strip_prefix('-')?;
    let new = fields.next()?.strip_prefix('+')?;
    if fields.next()? != "@@" {
        return None;
    }
    let (_old_start, old_count) = parse_range(old)?;
    let (new_start, new_count) = parse_range(new)?;
    Some((new_start, old_count, new_count))
}

fn parse_range(field: &str) -> Option<(usize, usize)> {
    let (start, count) = field.split_once(',').unwrap_or((field, "1"));
    let start: usize = start.parse().ok()?;
    let count: usize = count.parse().ok()?;
    if start == 0 && count != 0 {
        return None;
    }
    if count != 0 {
        let _end = start.checked_add(
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "count.checked_sub(1) executes only inside if count != 0, so its Option is always Some.")]
            count.checked_sub(1)?,
        )?;
    }
    Some((start, count))
}

#[cfg(test)]
mod tests {
    use core::fmt::Write as _;
    use core::slice::from_ref;
    use std::collections::BTreeSet;
    use std::io::{self, Cursor};

    use camino::{Utf8Path, Utf8PathBuf};
    use proptest::collection;
    use proptest::prelude::{Just, Strategy, any, prop_assert, prop_assert_eq, prop_oneof, proptest};
    use proptest::sample::subsequence;

    use super::{Diff, IoOperation, read_limited_to, restrict};

    /// File names, including the ones `git diff` writes C-quoted.
    const NAMES: [&str; 6] = ["x.md", "src/lib.rs", "with space.md", "café.md", "tab\there.md", "quote\"d\\.md"];

    /// Line contents, including ones that look like the headers and markers around a hunk.
    const CONTENTS: [&str; 6] = ["line", "", "-- a/x.md", "++ b/x.md", "@@ -1 +1 @@", "naïve"];

    /// One line of a hunk body.
    #[derive(Debug, Clone, Copy)]
    enum Change {
        Context(&'static str),
        Added(&'static str),
        Removed(&'static str),
    }

    fn change() -> impl Strategy<Value = Change> {
        let content = || proptest::sample::select(&CONTENTS[..]);
        prop_oneof![
            content().prop_map(Change::Context),
            content().prop_map(Change::Added),
            content().prop_map(Change::Removed),
        ]
    }

    /// Hunks of one file, each with how many unchanged lines precede it.
    type Hunks = Vec<(usize, Vec<Change>)>;

    fn hunks() -> impl Strategy<Value = Hunks> {
        collection::vec((0..4_usize, collection::vec(change(), 1..6)), 1..4)
    }

    /// How `git diff` spells `name` under `prefix` in its headers.
    fn spelled(prefix: &str, name: &str) -> String {
        let full = format!("{prefix}{name}");
        if !full.bytes().any(|byte| byte >= 0x80 || matches!(byte, b'\t' | b'"' | b'\\')) {
            return full;
        }

        let mut quoted = String::from("\"");
        for byte in full.bytes() {
            match byte {
                b'\t' => quoted.push_str("\\t"),
                b'"' => quoted.push_str("\\\""),
                b'\\' => quoted.push_str("\\\\"),
                0x80.. => write!(quoted, "\\{byte:03o}").expect("writing to a String cannot fail"),
                _ => quoted.push(char::from(byte)),
            }
        }
        quoted.push('"');
        quoted
    }

    /// The text of a patch changing `files`, and the current-file lines each one adds.
    fn patch(files: &[(&str, Hunks)]) -> (String, Vec<BTreeSet<usize>>) {
        let mut text = String::new();
        let mut added = Vec::new();
        for (name, hunks) in files {
            let (old, new) = (spelled("a/", name), spelled("b/", name));
            write!(text, "diff --git {old} {new}\n--- {old}\n+++ {new}\n").expect("writing to a String cannot fail");
            let (mut old_line, mut new_line, mut lines) = (1, 1, BTreeSet::new());
            for (gap, changes) in hunks {
                old_line += gap;
                new_line += gap;
                let count = |side: fn(&Change) -> bool| changes.iter().filter(|change| side(change)).count();
                let old_count = count(|change| !matches!(change, Change::Added(_)));
                let new_count = count(|change| !matches!(change, Change::Removed(_)));
                let start = |line: usize, count: usize| if count == 0 { line - 1 } else { line };
                writeln!(
                    text,
                    "@@ -{},{old_count} +{},{new_count} @@",
                    start(old_line, old_count),
                    start(new_line, new_count)
                )
                .expect("writing to a String cannot fail");
                for change in changes {
                    match change {
                        Change::Context(content) => {
                            writeln!(text, " {content}").expect("writing to a String cannot fail");
                            old_line += 1;
                            new_line += 1;
                        }
                        Change::Added(content) => {
                            writeln!(text, "+{content}").expect("writing to a String cannot fail");
                            let _new = lines.insert(new_line);
                            new_line += 1;
                        }
                        Change::Removed(content) => {
                            writeln!(text, "-{content}").expect("writing to a String cannot fail");
                            old_line += 1;
                        }
                    }
                }
            }
            added.push(lines);
        }
        (text, added)
    }

    fn files() -> impl Strategy<Value = Vec<(&'static str, Hunks)>> {
        subsequence(&NAMES[..], 1..=3).prop_flat_map(|names| {
            let count = names.len();
            (Just(names), collection::vec(hunks(), count)).prop_map(|(names, hunks)| names.into_iter().zip(hunks).collect())
        })
    }

    /// Lines a patch is made of, and lines that break one.
    fn patch_line() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(String::from("diff --git a/x b/x")),
            Just(String::from("--- a/x")),
            Just(String::from("+++ b/x")),
            Just(String::from("+++ \"b/caf\\303\\251")),
            Just(String::from("@@ -1,2 +1,3 @@")),
            Just(String::from("@@ -18446744073709551615 +18446744073709551615,2 @@")),
            Just(String::from("\\ No newline at end of file")),
            Just(String::from("-- ")),
            "[ +-]{0,1}[a-z]{0,3}\r?".prop_map(String::from),
            any::<String>(),
        ]
    }

    proptest! {
        #[test]
        fn a_patch_selects_exactly_the_lines_it_adds(files in files()) {
            let (text, added) = patch(&files);
            let root = Utf8Path::new("/project");
            let paths: Vec<Utf8PathBuf> = files.iter().map(|(name, _hunks)| root.join(name)).collect();
            let mut diff = Diff::parse(&text).expect("a well-formed patch parses");

            prop_assert_eq!(diff.selected_lines, added.iter().map(BTreeSet::len).sum::<usize>());
            if diff.selected_lines == 0 {
                prop_assert!(diff.resolve(root, &paths).is_err());
                return Ok(());
            }
            diff.resolve(root, &paths).expect("every changed file is a candidate");
            for (path, lines) in paths.iter().zip(&added) {
                prop_assert_eq!(diff.touches(path), !lines.is_empty(), "{}", path);
                for line in 0..=lines.last().map_or(2, |last| last + 2) {
                    prop_assert_eq!(diff.touches_line(path, line), lines.contains(&line), "{} line {}\n{}", path, line, text);
                }
            }
        }

        #[test]
        fn any_text_is_parsed_or_refused_without_panicking(lines in collection::vec(patch_line(), 0..16)) {
            let text = lines.join("\n");
            if let Ok(mut diff) = Diff::parse(&text) {
                let _resolved = diff.resolve(Utf8Path::new("/project"), &[Utf8PathBuf::from("/project/x")]);
            }
        }
    }

    const SAMPLE: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 one
-old
+new
+added
 three
";

    #[test]
    fn regression_resolved_aliases_merge_ranges_and_search_both_sides_of_gaps() {
        let text = concat!(
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1,3 @@\n one\n+two\n+three\n",
            "--- a/project/lib.rs\n+++ b/project/lib.rs\n@@ -3 +3,2 @@\n-old\n+three\n+four\n",
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -10 +10 @@\n-old\n+ten\n",
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -20 +20 @@\n-old\n+twenty\n",
        );
        let root = Utf8Path::new("/project");
        let file = root.join("lib.rs");
        let mut diff = Diff::parse(text).expect("complete patch");
        assert_eq!(diff.selected_lines, 6);
        diff.resolve(root, from_ref(&file)).expect("aliases resolve");
        assert_eq!(diff.files[Utf8Path::new("lib.rs")], vec![2..=4, 10..=10, 20..=20]);
        for line in 0..=22 {
            assert_eq!(diff.touches_line(&file, line), matches!(line, 2..=4 | 10 | 20), "line {line}");
        }
    }

    #[test]
    fn a_name_git_quoted_selects_the_file_it_names() {
        // What `git diff` writes for `café.md` with the default `core.quotePath`.
        let text = concat!(
            "diff --git \"a/caf\\303\\251.md\" \"b/caf\\303\\251.md\"\n",
            "index 0000000..1111111 100644\n",
            "--- \"a/caf\\303\\251.md\"\n",
            "+++ \"b/caf\\303\\251.md\"\n",
            "@@ -1 +1,2 @@\n one\n+two\n",
            "diff --git a/plain.md \"b/tab\\tand\\\"quote\\\\.md\"\n",
            "--- a/plain.md\n",
            "+++ \"b/tab\\tand\\\"quote\\\\.md\"\n",
            "@@ -1 +1 @@\n-old\n+new\n",
        );
        let root = Utf8Path::new("/project");
        let cafe = root.join("café.md");
        let odd = root.join("tab\tand\"quote\\.md");
        let mut diff = Diff::parse(text).expect("complete patch");

        diff.resolve(root, &[cafe.clone(), odd.clone()]).expect("both quoted names resolve");

        assert!(diff.touches_line(&cafe, 2));
        assert!(!diff.touches_line(&cafe, 1));
        assert!(diff.touches_line(&odd, 1));
    }

    #[test]
    fn a_quoted_name_that_never_closes_or_is_not_utf8_selects_nothing() {
        for header in ["\"b/open.md", "\"b/\\377.md\"", "\"b/\\39.md\"", "\"b/x\\", "\"b/\\3", "\"b/\\30"] {
            let text = format!("--- a/x\n+++ {header}\n@@ -1 +1 @@\n-old\n+new\n");
            let mut diff = Diff::parse(&text).expect("complete patch");

            assert!(
                diff.resolve(Utf8Path::new("/project"), &[Utf8PathBuf::from("/project/x")]).is_err(),
                "{header}"
            );
        }
    }

    #[test]
    fn a_format_patch_signature_and_a_file_named_twice_are_accepted() {
        let text = concat!(
            "From 1234 Mon Sep 17 00:00:00 2001\n",
            "Subject: [PATCH] change\n",
            "---\n",
            " x | 2 +-\n",
            "\n",
            "diff --git a/x b/x\n",
            "--- a/x\n",
            "+++ b/x\n",
            "@@ -9 +9,2 @@\n-old\n+nine\n+ten\n",
            "diff --git a/x b/x\n",
            "--- a/x\n",
            "+++ b/x\n",
            "@@ -2 +2 @@\n-old\n+two\n",
            "@@ -10 +10 @@\n-old\n+ten\n",
            "-- \n",
            "2.43.0\n",
            "\n",
        );
        let root = Utf8Path::new("/project");
        let file = root.join("x");
        let mut diff = Diff::parse(text).expect("a format-patch file parses");

        diff.resolve(root, from_ref(&file)).expect("selected file");

        assert_eq!(diff.files[Utf8Path::new("x")], vec![2..=2, 9..=10]);
    }

    #[test]
    fn a_message_after_a_format_patch_signature_is_not_a_hunk_continuation() {
        let text = concat!(
            "Subject: [PATCH 1/2] one\n",
            "---\n",
            "diff --git a/x b/x\n",
            "--- a/x\n",
            "+++ b/x\n",
            "@@ -1 +1 @@\n-old\n+one\n",
            "-- \n",
            "2.43.0\n",
            "\n",
            "Subject: [PATCH 2/2] two\n",
            "---\n",
            " x | 2 +-\n",
            "diff --git a/x b/x\n",
            "--- a/x\n",
            "+++ b/x\n",
            "@@ -5 +5 @@\n-old\n+five\n",
        );

        let diff = Diff::parse(text).expect("concatenated format-patch output parses");

        assert_eq!(diff.files[Utf8Path::new("x")], vec![1..=1, 5..=5]);
    }

    #[test]
    fn regression_disjoint_additions_keep_context_unselected() {
        let text = "--- a/x\n+++ b/x\n@@ -1,3 +1,6 @@\n one\n+a\n+b\n two\n+c\n three\n";
        let root = Utf8Path::new("/project");
        let file = root.join("x");
        let mut diff = Diff::parse(text).expect("complete patch");
        assert_eq!(diff.selected_lines, 3);
        diff.resolve(root, from_ref(&file)).expect("selected file");
        for line in 0..=7 {
            assert_eq!(diff.touches_line(&file, line), matches!(line, 2 | 3 | 5), "line {line}");
        }
    }

    #[test]
    fn regression_asymmetric_hunk_exhaustion_reports_the_actual_patch_line() {
        for (ranges, body) in [
            ("-1,1 +1,0", "+extra"),
            ("-1,0 +1,1", "-extra"),
            ("-1,1 +1,0", " context"),
            ("-1,0 +1,1", " context"),
        ] {
            let patch = format!("--- a/x\n+++ b/x\n@@ {ranges} @@\n{body}\n");
            let error = Diff::parse(&patch).expect_err("body exceeds one side's count");
            assert!(
                error
                    .to_string()
                    .contains("line 4 does not satisfy the current hunk's declared old/new line counts"),
                "{error}"
            );
        }
    }

    #[test]
    fn regression_truncated_hunks_reject_either_single_remaining_side() {
        for (ranges, body, remaining) in [("-1 +1", "-old\n", "0 old, 1 new"), ("-1 +1", "+new\n", "1 old, 0 new")] {
            let patch = format!("--- a/x\n+++ b/x\n@@ {ranges} @@\n{body}");
            let error = Diff::parse(&patch).expect_err("one declared line remains");
            assert!(error.to_string().contains(remaining), "{error}");
        }
    }

    #[test]
    fn regression_line_number_overflow_reports_the_offending_body_line() {
        let patch = format!("--- a/x\n+++ b/x\n@@ -0,0 +{} @@\n+new\n", usize::MAX);
        let error = Diff::parse(&patch).expect_err("current-file line cannot advance beyond usize::MAX");
        assert!(
            error.to_string().contains("line 4 overflows the current-file line number"),
            "{error}"
        );
    }

    #[test]
    fn regression_incomplete_file_diagnostics_preserve_state_and_line_number() {
        for (patch, detail) in [
            ("--- a/x\n", "the diff ends after a `---` header without a matching `+++` header"),
            ("--- a/x\n+++ b/x\n", "the diff ends after file headers without a hunk"),
            (
                "--- a/x\ndiff --git a/y b/y\n",
                "line 2 starts a new file before the previous `---` header has a matching `+++` header",
            ),
        ] {
            let error = Diff::parse(patch).expect_err("incomplete file");
            assert!(error.to_string().ends_with(detail), "{error}");
        }
    }

    #[test]
    fn regression_missing_hunk_fields_and_invalid_counts_return_errors_not_panics() {
        for ranges in ["", "-1", "-1 +1", "-1 not-a-plus @@", "-1,no +1 @@", "-1 +1,no @@"] {
            let patch = format!("--- old.rs\n+++ new.rs\n@@ {ranges}\n");
            let error = Diff::parse(&patch).expect_err("invalid hunk syntax");
            assert!(
                error.to_string().contains("line 3 has a malformed hunk header"),
                "{ranges:?}: {error}"
            );
        }
        let parsed = Diff::parse("--- old.rs\n+++ new.rs\n@@ -1 +1 @@\n-old\n+new\n").expect("unprefixed rename");
        assert!(parsed.touches_line(Utf8Path::new("new.rs"), 1));
    }

    #[test]
    fn regression_limited_reader_accepts_exact_limit_and_detects_one_extra_byte() {
        for limit in [0, 1, 8192, 8193] {
            let bytes = vec![b'x'; limit];
            assert_eq!(
                read_limited_to(&mut Cursor::new(&bytes), IoOperation::Input, Utf8Path::new("patch"), limit).expect("exact limit is valid"),
                "x".repeat(limit)
            );
            let oversized = vec![b'x'; limit + 1];
            read_limited_to(&mut Cursor::new(oversized), IoOperation::Input, Utf8Path::new("patch"), limit)
                .expect_err("one extra byte exceeds the input limit");
            let mut input = Cursor::new(vec![b'x'; limit + 10]);
            read_limited_to(&mut input, IoOperation::Input, Utf8Path::new("patch"), limit).expect_err("long input exceeds the input limit");
            assert_eq!(input.position(), u64::try_from(limit + 1).expect("small test input"));
        }
    }

    #[test]
    fn added_and_replacement_lines_are_selected() {
        let mut diff = Diff::parse(SAMPLE).expect("valid diff");
        let root = Utf8Path::new("/project");
        let files = vec![root.join("src/lib.rs"), root.join("other.rs")];
        diff.resolve(root, &files).expect("the path resolves");

        assert!(diff.touches_line(&files[0], 2));
        assert!(diff.touches_line(&files[0], 3));
        assert!(!diff.touches_line(&files[0], 1));
        assert!(!diff.touches(&files[1]));
    }

    #[test]
    fn custom_prefixes_and_paths_with_spaces_are_resolved() {
        let text = "diff --git old/src/my file.rs new/src/my file.rs\n\
                    --- old/src/my file.rs\n\
                    +++ new/src/my file.rs\n\
                    @@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/my file.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn only_files_with_current_changed_lines_survive() {
        let mut diff = Diff::parse(SAMPLE).expect("valid diff");
        let root = Utf8Path::new("/project");
        let mut files = vec![root.join("src/lib.rs"), root.join("other.rs")];
        diff.resolve(root, &files).expect("the path resolves");
        restrict(&mut files, &diff);

        assert_eq!(files, vec![Utf8PathBuf::from("/project/src/lib.rs")]);
    }

    #[test]
    fn malformed_hunk_headers_are_rejected() {
        for ranges in [
            "-184467440737095516150 +1",
            "-1 +184467440737095516150",
            "-0,1 +1",
            "-1 +0,1",
            "-18446744073709551615,2 +1",
            "-1 +18446744073709551615,2",
        ] {
            let text = format!("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ {ranges} @@\n+text\n");
            let error = Diff::parse(&text).expect_err("the hunk ranges are invalid");

            assert!(error.to_string().contains("malformed hunk header"), "{ranges}: {error}");
        }
    }

    #[test]
    fn current_line_progression_cannot_overflow() {
        for body in ["+text", " text"] {
            let text = format!("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -18446744073709551615 +18446744073709551615 @@\n{body}\n");
            let error = Diff::parse(&text).expect_err("the current line cannot advance past usize::MAX");

            assert!(
                error.to_string().contains("overflows the current-file line number"),
                "{body}: {error}"
            );
        }
    }

    #[test]
    fn added_lines_without_a_destination_file_are_ignored() {
        for text in ["@@ -0,0 +1 @@\n+text\n", "--- old.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"] {
            let result = Diff::parse(text);
            if text.starts_with("@@") {
                assert!(
                    result
                        .expect_err("a hunk needs file headers")
                        .to_string()
                        .contains("complete file headers")
                );
            } else {
                assert!(!result.expect("valid deletion").touches(Utf8Path::new("old.rs")));
            }
        }

        let empty = Diff::default();
        assert!(!empty.touches(Utf8Path::new("anything")));
        assert!(format!("{empty:?}").contains("Diff"));
    }

    #[test]
    fn standard_input_is_parsed_as_a_diff() {
        let mut input = Cursor::new(SAMPLE.as_bytes());
        let mut diff = Diff::read_input(&mut input).expect("standard input is readable");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn an_empty_standard_input_diff_cannot_disable_checking() {
        let mut diff = Diff::read_input(&mut io::empty()).expect("an empty standard input is syntactically valid");
        let error = diff
            .resolve(Utf8Path::new("/project"), &[Utf8PathBuf::from("/project/src/lib.rs")])
            .expect_err("an empty selection cannot disable checking");

        assert!(error.to_string().contains("selects no added or replacement lines"), "{error}");
    }

    #[test]
    fn a_standard_input_read_failure_is_reported_as_an_io_error() {
        struct AlwaysFails;

        impl io::Read for AlwaysFails {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("the pipe broke"))
            }
        }

        let error = Diff::read_input(&mut AlwaysFails).expect_err("a failing reader cannot produce a diff");

        assert!(error.to_string().contains("<standard input>"), "{error}");
    }

    #[test]
    fn a_no_newline_marker_inside_a_hunk_is_ignored() {
        let text = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,2 @@
 one
-old
\\ No newline at end of file
+new
";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn a_plain_unified_diff_without_a_git_header_still_derives_its_prefix() {
        // With no "diff --git" line, `destination_prefix` never gets set directly, so the prefix
        // has to be derived from the "---"/"+++" pair instead.
        let text = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1,2 @@\n one\n+two\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn plain_unified_diffs_support_verified_custom_prefixes() {
        for (source, destination) in [
            ("old/src/lib.rs", "new/src/lib.rs"),
            ("before/docs/read me.md", "after/docs/read me.md"),
        ] {
            let text = format!("--- {source}\n+++ {destination}\n@@ -1 +1,2 @@\n old\n+new\n");
            let mut diff = Diff::parse(&text).expect("valid diff");
            let root = Utf8Path::new("/project");
            let tail = source.split_once('/').expect("custom prefix").1;
            let file = root.join(tail);
            diff.resolve(root, from_ref(&file)).expect("the verified prefix is stripped");

            assert!(diff.touches_line(&file, 2));
        }
    }

    #[test]
    fn identical_source_and_destination_headers_need_no_prefix_at_all() {
        // A "--no-prefix" style diff has no "a/"/"b/" distinction, so source and destination are
        // spelled identically and the derived prefix is empty.
        let text = "diff --git src/lib.rs src/lib.rs\n--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1,2 @@\n one\n+two\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn a_diff_generated_from_the_parent_directory_is_matched_by_the_project_name() {
        let text = "diff --git a/project/src/lib.rs b/project/src/lib.rs\n\
                    --- a/project/src/lib.rs\n\
                    +++ b/project/src/lib.rs\n\
                    @@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn suffix_collisions_and_parent_paths_do_not_select_project_files() {
        let root = Utf8Path::new("/parent/project");
        let file = root.join("src/lib.rs");

        for (source, destination) in [
            ("old/project/src/lib.rs", "other-project/src/lib.rs"),
            ("old/src/lib.rs", "../src/lib.rs"),
            ("old/src/lib.rs", "nested/project/src/lib.rs"),
            ("old/src/lib.rs", "project/other.rs"),
            ("old/one/src/lib.rs", "new/two/src/lib.rs"),
        ] {
            let text = format!("--- {source}\n+++ {destination}\n@@ -1 +1,2 @@\n old\n+new\n");
            let mut diff = Diff::parse(&text).expect("valid diff");
            let error = diff
                .resolve(root, from_ref(&file))
                .expect_err("an arbitrary suffix must not select a project file");

            assert!(error.to_string().contains("do not belong"), "{source} -> {destination}: {error}");
        }
    }

    #[test]
    fn a_diff_entry_naming_no_known_file_is_an_actionable_error() {
        let text = "diff --git a/nowhere/near/here.rs b/nowhere/near/here.rs\n\
                    --- a/nowhere/near/here.rs\n\
                    +++ b/nowhere/near/here.rs\n\
                    @@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let files = vec![root.join("src/lib.rs")];
        let error = diff.resolve(root, &files).expect_err("no selected path matches");

        assert!(error.to_string().contains("do not belong to any selected project file"), "{error}");
    }

    #[test]
    fn truncated_hunks_cannot_consume_the_next_file_header() {
        let text = "\
diff --git a/one.rs b/one.rs
--- a/one.rs
+++ b/one.rs
@@ -1,3 +1,3 @@
 old
-wrong
+right
diff --git a/two.rs b/two.rs
--- a/two.rs
+++ b/two.rs
@@ -1 +1 @@
-old
+new
";
        let error = Diff::parse(text).expect_err("the first hunk is truncated");

        assert!(error.to_string().contains("declared old/new line counts"), "{error}");
    }

    #[test]
    fn asymmetric_hunk_bodies_are_rejected() {
        for text in [
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1,2 +1 @@\n-old\n",
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1,2 @@\n+new\n",
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n context\n+extra\n",
        ] {
            assert!(Diff::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn malformed_file_header_transitions_are_rejected() {
        for text in [
            "+++ b/lib.rs\n",
            "--- a/lib.rs\n",
            "--- a/lib.rs\ndiff --git a/next.rs b/next.rs\n",
            "--- a/lib.rs\n+++ b/lib.rs\ndiff --git a/next.rs b/next.rs\n",
            "--- a/lib.rs\n--- a/next.rs\n",
            "--- a/lib.rs\n+++ b/lib.rs\n--- a/next.rs\n+++ b/next.rs\n",
            "--- a/lib.rs\n+++ b/lib.rs\n",
        ] {
            assert!(Diff::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn lines_cannot_continue_after_a_hunk_or_use_invalid_utf8() {
        let continuation = "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-old\n+new\n+extra\n";
        assert!(
            Diff::parse(continuation)
                .expect_err("the hunk is complete")
                .to_string()
                .contains("continues a hunk")
        );
        let _diff = Diff::parse("--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-old\n+new\n\\ No newline at end of file\n")
            .expect("a no-newline marker may follow a completed hunk");

        let error = Diff::read_input(&mut Cursor::new([0xff])).expect_err("diff input must be UTF-8");
        assert!(error.to_string().contains("invalid utf-8 sequence"));
    }

    #[test]
    fn normalized_current_directory_paths_and_malformed_hunk_markers_are_handled() {
        let text = "--- a/src/lib.rs\n+++ b/./src/lib.rs\n@@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file))
            .expect("current directory component is normalized");
        assert!(diff.touches_line(&file, 2));

        let malformed = "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 not-a-marker\n+new\n";
        assert!(
            Diff::parse(malformed)
                .expect_err("the marker must end with @@")
                .to_string()
                .contains("malformed")
        );
    }

    #[test]
    fn adjacent_and_overlapping_selected_lines_are_coalesced() {
        let text = "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1,3 @@\n one\n+two\n+three\n";
        let diff = Diff::parse(text).expect("valid diff");

        assert_eq!(diff.files[Utf8Path::new("lib.rs")].as_slice(), std::slice::from_ref(&(2..=3)));
    }

    #[test]
    fn both_diff_sources_enforce_the_same_byte_limit() {
        const TEST_LIMIT: usize = 1024 * 1024;

        let oversized = vec![b'x'; TEST_LIMIT + 1];
        for (operation, path) in [
            (IoOperation::Input, Utf8Path::new("<standard input>")),
            (IoOperation::Read, Utf8Path::new("large.patch")),
        ] {
            let error = read_limited_to(&mut Cursor::new(&oversized), operation, path, TEST_LIMIT).expect_err("diff input is bounded");
            assert!(error.to_string().contains("1 MiB"), "{error}");
        }
    }

    #[test]
    fn crlf_patch_syntax_keeps_standard_git_line_numbers() {
        let text = "--- a/lib.rs\r\n+++ b/lib.rs\r\n@@ -1 +1,2 @@\r\n one\r\n+two\r\n";
        let mut diff = Diff::parse(text).expect("valid CRLF diff");
        let root = Utf8Path::new("/project");
        let file = root.join("lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    fn parse_detail(text: &str) -> String {
        match Diff::parse(text) {
            Err(crate::Error::Setting { key, detail }) if key == "--in-diff" => detail,
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("the diff parsed: {text}"),
        }
    }

    #[test]
    fn misplaced_file_headers_name_their_own_patch_line() {
        assert_eq!(parse_detail("--- a/lib.rs\n--- a/next.rs\n"), "line 2 repeats a `---` file header");
        assert_eq!(
            parse_detail("--- a/lib.rs\n+++ b/lib.rs\n--- a/next.rs\n"),
            "line 3 starts new file headers before the previous file headers have a hunk"
        );
        assert_eq!(
            parse_detail("context\n+++ b/lib.rs\n"),
            "line 2 has a `+++` file header without a preceding `---` header"
        );
    }

    #[test]
    fn text_around_hunks_is_only_a_continuation_right_after_a_hunk() {
        let mailed = "\
Subject: [PATCH] change

---
 src/lib.rs | 2 +-
 1 file changed

diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1 +1 @@
-old
+new

";
        let diff = Diff::parse(mailed).expect("prose and a diffstat outside any hunk are not hunk lines");
        assert_eq!(diff.files[Utf8Path::new("src/lib.rs")], vec![1..=1]);
    }

    #[test]
    fn the_stripped_destination_path_is_preferred_over_its_raw_spelling() {
        let mut diff = Diff::parse("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n").expect("valid diff");
        let root = Utf8Path::new("/project");
        let stripped = root.join("src/lib.rs");
        let raw = root.join("b/src/lib.rs");
        diff.resolve(root, &[raw.clone(), stripped.clone()])
            .expect("both spellings are candidates");

        assert!(diff.touches(&stripped));
        assert!(!diff.touches(&raw));
    }

    fn parsed_paths(text: &str) -> Vec<String> {
        let diff = Diff::parse(text).expect("the test patch is well formed");
        let mut paths: Vec<String> = diff.files.keys().map(ToString::to_string).collect();
        paths.sort();
        paths
    }

    #[test]
    fn a_non_utf8_diff_file_is_an_invalid_data_read_error() {
        let fixture = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/invalid-utf8.patch");
        match Diff::read(&fixture) {
            Err(crate::Error::Io { operation, path, source }) => {
                assert!(matches!(operation, IoOperation::Read));
                assert_eq!(path, fixture);
                assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("a non-UTF-8 diff file parsed"),
        }
    }

    #[test]
    fn a_crlf_no_newline_marker_inside_a_hunk_is_ignored() {
        let text = "--- a/lib.rs\r\n+++ b/lib.rs\r\n@@ -1 +1 @@\r\n-old\r\n\\ No newline at end of file\r\n+new\r\n";
        assert_eq!(parsed_paths(text), ["lib.rs"]);
    }

    #[test]
    fn context_line_overflow_names_its_own_patch_line() {
        for body in ["+text", " text"] {
            let text = format!("--- a/x\n+++ b/x\n@@ -18446744073709551615 +18446744073709551615 @@\n{body}\n");
            assert_eq!(parse_detail(&text), "line 4 overflows the current-file line number", "{body}");
        }
    }

    #[test]
    fn only_the_exact_no_newline_marker_may_interrupt_a_hunk() {
        assert_eq!(
            parse_detail("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-o\n\\ other\n+n\n"),
            "line 5 does not satisfy the current hunk's declared old/new line counts"
        );
    }

    #[test]
    fn a_git_header_after_hunkless_file_headers_is_rejected_with_its_line() {
        assert_eq!(
            parse_detail("--- a/x\n+++ b/x\ndiff --git a/y b/y\n"),
            "line 3 starts a new file before the previous file headers have a hunk"
        );
    }

    #[test]
    fn a_git_header_resets_the_file_state_and_custom_prefix() {
        assert_eq!(
            parse_detail("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-o\n+n\ndiff --git a/y b/y\n@@ -1 +1 @@\n-o\n+n\n"),
            "line 7 starts a hunk before complete file headers"
        );
        assert_eq!(
            parsed_paths("diff --git old/a.rs new/a.rs\n--- /dev/null\n+++ new/a.rs\n@@ -0,0 +1 @@\n+n\n"),
            ["a.rs"]
        );
    }

    #[test]
    fn context_like_text_between_file_headers_after_a_hunk_is_not_a_continuation() {
        let hunk = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-o\n+n\n";
        for next in [
            "diff --git a/y b/y\n extended\n--- a/y\n+++ b/y\n@@ -1 +1 @@\n-o\n+n\n",
            "--- a/y\n extra\n+++ b/y\n@@ -1 +1 @@\n-o\n+n\n",
            "--- a/y\n+++ b/y\n extra\n@@ -1 +1 @@\n-o\n+n\n",
        ] {
            assert_eq!(parsed_paths(&format!("{hunk}{next}")), ["x", "y"], "{next}");
        }
    }

    #[test]
    fn an_empty_hunk_is_already_finished() {
        assert_eq!(
            parse_detail("--- a/x\n+++ b/x\n@@ -0,0 +0,0 @@\n+extra\n"),
            "line 4 continues a hunk after its declared old/new line counts were consumed"
        );
    }

    #[test]
    fn adjacent_ranges_from_aliased_paths_are_merged() {
        let text = concat!(
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1,3 @@\n one\n+two\n+three\n",
            "--- a/project/lib.rs\n+++ b/project/lib.rs\n@@ -3 +4,2 @@\n-old\n+four\n+five\n",
        );
        let root = Utf8Path::new("/project");
        let mut diff = Diff::parse(text).expect("complete patch");
        diff.resolve(root, &[root.join("lib.rs")]).expect("aliases resolve");
        assert_eq!(diff.files[Utf8Path::new("lib.rs")], vec![2..=5]);
    }

    #[test]
    fn header_timestamps_after_a_tab_are_not_part_of_the_path() {
        assert_eq!(
            parsed_paths("--- a/lib.rs\t2024-01-01\n+++ b/lib.rs\t2024-01-01\n@@ -1 +1 @@\n-o\n+n\n"),
            ["lib.rs"]
        );
    }

    #[test]
    fn additions_to_a_dev_null_destination_select_nothing() {
        let diff = Diff::parse("--- a/x\n+++ /dev/null\n@@ -1 +1 @@\n-o\n+n\n").expect("well-formed patch");
        assert_eq!(diff.selected_lines, 0);
        assert!(diff.files.is_empty());
    }

    #[test]
    fn plain_new_file_diffs_use_the_default_destination_prefix() {
        assert_eq!(parsed_paths("--- /dev/null\n+++ b/a.rs\n@@ -0,0 +1 @@\n+n\n"), ["a.rs"]);
    }

    #[test]
    fn identical_headers_keep_their_whole_spelling() {
        for path in ["b/q.rs", "xyzzy.rs"] {
            assert_eq!(parsed_paths(&format!("--- {path}\n+++ {path}\n@@ -1 +1 @@\n-o\n+n\n")), [path]);
        }
    }

    #[test]
    fn a_git_header_naming_only_directories_derives_no_prefix() {
        assert_eq!(
            parsed_paths("diff --git old/ new/\n--- /dev/null\n+++ new/x\n@@ -0,0 +1 @@\n+n\n"),
            ["new/x"]
        );
    }

    #[test]
    fn empty_and_current_directory_first_segments_are_not_prefixes() {
        for destination in ["./q.rs", "/q.rs"] {
            assert_eq!(
                parsed_paths(&format!("--- a/q.rs\n+++ {destination}\n@@ -1 +1 @@\n-o\n+n\n")),
                [destination]
            );
        }
    }

    #[test]
    fn a_root_without_a_name_does_not_match_project_prefixed_paths() {
        let mut diff = Diff::parse("--- a/other.rs\n+++ b/other.rs\n@@ -1 +1 @@\n-o\n+n\n").expect("well-formed patch");
        let root = Utf8Path::new("/");
        let error = diff.resolve(root, &[root.join("src/lib.rs")]).expect_err("no candidate matches");
        assert!(error.to_string().contains("do not belong to any selected project file"), "{error}");
    }

    #[test]
    fn the_raw_spelling_is_tried_when_the_stripped_path_has_another_first_component() {
        let mut diff = Diff::parse("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n").expect("valid diff");
        let root = Utf8Path::new("/project");
        let raw = root.join("b/src/lib.rs");
        diff.resolve(root, from_ref(&raw)).expect("the raw spelling is a candidate");
        assert!(diff.touches(&raw));
    }

    #[test]
    fn quoted_header_names_decode_every_c_escape() {
        assert_eq!(
            parsed_paths("--- /dev/null\n+++ \"b/\\a\\b\\t\\n\\v\\f\\r\\\"\\\\\\101.md\"\n@@ -0,0 +1 @@\n+n\n"),
            ["\u{7}\u{8}\t\n\u{b}\u{c}\r\"\\A.md"]
        );
    }

    #[test]
    fn a_header_name_that_only_ends_with_a_quote_is_not_quoted() {
        assert_eq!(parsed_paths("--- /dev/null\n+++ b/x\"\n@@ -0,0 +1 @@\n+n\n"), ["x\""]);
    }

    #[test]
    fn quoted_git_headers_supply_the_destination_prefix() {
        for (names, destination, expected) in [
            (
                "\"old/caf\\303\\251.md\" \"new/caf\\303\\251.md\"",
                "\"new/caf\\303\\251.md\"",
                "café.md",
            ),
            ("\"old/a b.md\" new/a b.md", "new/a b.md", "a b.md"),
            ("old/a b.md \"new/a b.md\"", "\"new/a b.md\"", "a b.md"),
            ("\"old/x\\\"\" new/x\"", "new/x\"", "x\""),
            ("old/xx\"new/x\"", "new/x", "new/x"),
        ] {
            assert_eq!(
                parsed_paths(&format!(
                    "diff --git {names}\n--- /dev/null\n+++ {destination}\n@@ -0,0 +1 @@\n+n\n"
                )),
                [expected],
                "{names}"
            );
        }
    }

    #[test]
    fn malformed_quoted_git_headers_fall_back_to_the_file_headers() {
        for names in [
            "\"a/x b/x",
            "\"a/x\"b/x",
            "\"a/x\" \"b/x",
            "\"a/x\" \"b/x\" junk",
            "a/x b/x\"",
            "a/x \"\\377\"",
        ] {
            assert_eq!(
                parsed_paths(&format!("diff --git {names}\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-o\n+n\n")),
                ["x"],
                "{names}"
            );
        }
    }
}
