// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_spellotron_text::Span;
use memchr::{memchr, memchr2, memchr3};

use crate::outline::MarkdownLink;
use crate::segment::{Segment, SegmentKind};
use crate::syntax::{StringSyntax, Syntax};

/// Finds every run of checkable text in `source` in a single linear pass.
pub(crate) fn scan(syntax: &Syntax, source: &str, out: &mut Vec<Segment>) {
    let first = out.len();

    scan_syntax(syntax, source, out);
    drop_fenced_comments(syntax, source, out, first);
}

/// Finds every run of checkable text, before fenced code blocks are taken back out.
fn scan_syntax(syntax: &Syntax, source: &str, out: &mut Vec<Segment>) {
    if syntax.markdown {
        scan_markdown(source, out, &mut Vec::new(), &mut Vec::new());
        return;
    }

    if syntax.prose {
        push_trimmed(source, 0, source.len(), SegmentKind::Prose, out);
        return;
    }

    // Precompute marker-starting bytes for fast skipping.
    let marker_bytes = marker_start_bytes(syntax);
    let source_bytes = source.as_bytes();

    let mut at = 0usize;

    while
    // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "Changing < to <= adds only an at==source.len() iteration. source.get(at..) returns an empty str and the existing !r.is_empty() guard breaks without recording anything.")]
    at < source_bytes.len() {
        let rest = match source.get(at..) {
            Some(r) if
            // #[gamma::skip(match_guard.always_true, tag = "equivalent", reason = "The enclosing at < source_bytes.len() loop means any successful source.get(at..) is nonempty; an invalid boundary yields None, not Some(empty). The nonempty condition is always true when evaluated.")]
            !r.is_empty() => r,
            _ =>
            // #[gamma::skip(loop.break_to_continue, tag = "equivalent", reason = "The break arm is unreachable for supported scan inputs: offsets start at zero and comment/string/declaration endpoints and UTF-8 character advancement preserve boundaries; marker candidates are ASCII bytes, never UTF-8 continuation bytes. at<len then guarantees Some(nonempty). Changing the unreachable break cannot be tested by valid source strings.")]
            break,
        };

        // Longest marker wins so a prefix marker doesn't shadow a longer one.
        let block = first_pair_match(rest, syntax.doc_block, SegmentKind::DocComment)
            .map_or_else(|| first_pair_match(rest, syntax.block, SegmentKind::Comment), Some);
        let block_length = block.as_ref().map_or(0, |(open, _, _)| open.len());

        let consumed = if block_length >
        // #[gamma::skip(call.replace_with_default, call_result.default, tag = "equivalent", reason = "line_marker/longest is used only to compare block_length > line_length. With all supported tables, a matching block opener either has no matching line prefix, or is Lua --[[ (length 4) extending -- (length 2). Every block opener has length >=2. Returning 0/1, taking a shortest prefix, or adding 1 cannot change that comparison for these tables: a matched block still wins and a missing block has length 0 and cannot win against any nonnegative result.")]
        line_marker(syntax, rest)
        {
            let (open, close, kind) = block.expect("a positive block marker length has a matching delimiter");
            Some(scan_block_comment(syntax, source, at, open, close, kind, out))
        } else {
            scan_line_comment(syntax, source, at, rest, out)
        };

        let consumed = consumed.or_else(|| {
            syntax
                .char_literals
                .then(|| char_literal_length(rest))
                .flatten()
                .map(|length| at + length)
        });
        let consumed = consumed.or_else(|| scan_string(syntax, source, at, rest, out));
        let consumed = consumed.or_else(|| scan_declaration(syntax, source, at, rest, out));

        // #[gamma::skip(stmt.delete_assign, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        at = match consumed {
            Some(next) if
            // #[gamma::skip(match_guard.always_true, relational.gt_to_ge, tag = "equivalent", reason = "Every successful consumer advances beyond at: markers are nonempty, terminated constructs resume after the delimiter, unterminated strings resume after a nonempty opener, and declarations finish after a nonempty name. Thus next>at, next>=at, and true are identical on every reachable Some(next).")]
            next > at => next,
            // Nothing matched; skip to the next possible marker byte.
            _ => {
                let next = at.saturating_add(
                // #[gamma::skip(fallback.map_or_to_default, tag = "equivalent", reason = "The outer scanner already obtained nonempty rest. rest.chars().next() is Some, so all mutations change only the unreachable map_or fallback, not the actual UTF-8 width.")]
                rest.chars().next().map_or(
                // #[gamma::skip(literal.int_decrement, literal.int_increment, tag = "equivalent", reason = "The outer scanner already obtained nonempty rest. rest.chars().next() is Some, so all mutations change only the unreachable map_or fallback, not the actual UTF-8 width.")]
                1, char::len_utf8));
                // #[gamma::skip(call.replace_with_default, call_result.default, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
                skip_to_marker(source_bytes, next, &marker_bytes)
            }
        };
    }
}

/// Builds a 256-byte lookup table whose entries are `true` for every byte that can be the
/// first byte of a comment, string, or declaration marker in this syntax.
fn marker_start_bytes(syntax: &Syntax) -> [bool; 256] {
    let mut table = [
    // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Initializing the marker table to true merely disables fast skipping. The scanner then visits every character boundary and invokes the same consumers; extra candidate bytes do not create segments.")]
    false; 256];
    for &(open, _) in syntax.doc_block.iter().chain(syntax.block) {
        if let Some(&b) = open.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    for &marker in syntax.doc_line.iter().chain(syntax.line) {
        // #[gamma::skip(iter.first_to_last, tag = "equivalent", reason = "For all supported tables, ordinary line markers have identical first/last bytes (//, #, --, or the one-byte Vim quote). Each longer doc-line marker shares its first byte with an ordinary marker. Using last() therefore retains every actual marker-start byte and can only add harmless candidate bytes such as !, |, ^, or apostrophe. It changes scanning work, not extraction.")]
        if let Some(&b) = marker.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    for form in syntax.strings {
        if let Some(&b) = form.open.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    for &keyword in syntax.declarations {
        if let Some(&b) = keyword.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "Marking the quote byte merely stops fast skipping there. The scanner then tries the same consumers at that byte, and the character-literal consumer is gated on char_literals separately, so no extra segment can be created.")]
    if syntax.char_literals {
        table[usize::from(b'\'')] = true;
    }
    table
}

/// The longest escape tail after the escaped character, as in the `{10FFFF}` of `'\u{10FFFF}'`.
const ESCAPE_TAIL_LIMIT: usize = 8;

/// The length of the character literal `rest` starts with, if it starts with one.
///
/// A literal is one character, or one escape, between single quotes, all on one line.
fn char_literal_length(rest: &str) -> Option<usize> {
    let body = rest.strip_prefix('\'')?;
    let mut characters = body.chars();

    match characters.next()? {
        '\'' | '\n' => None,
        '\\' => {
            let escaped = characters.next().filter(|&character| character != '\n')?;
            let tail_start = 1 + escaped.len_utf8();
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "body starts with the one-byte backslash followed by escaped, both decoded from body, so tail_start <= body.len() and get(tail_start..) is always Some.")]
            let tail = body.as_bytes().get(tail_start..)?;
            let close = tail
                .iter()
                .take(ESCAPE_TAIL_LIMIT + 1)
                .position(|&byte| byte == b'\'' || byte == b'\n')?;
            (tail[close] == b'\'').then_some(1 + tail_start + close + 1)
        }
        character => (characters.next() == Some('\'')).then_some(1 + character.len_utf8() + 1),
    }
}

/// Advances `from` to the first byte in `source_bytes` that appears in `table`, or to the end.
// #[gamma::skip(fn_value.one, fn_value.zero, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
// #[gamma::skip(parameter.default_shadow, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
fn skip_to_marker(source_bytes: &[u8], from: usize, table: &[bool; 256]) -> usize {
    if
    // #[gamma::skip(cond.always_false, relational.ge_to_gt, tag = "equivalent", reason = "Reachable skip_to_marker calls have from<=len because from advances by the width of one character within source. At from==len, dropping/relaxing the early guard just scans an empty suffix and returns len. from>len is not a scanner input.")]
    from >= source_bytes.len() {
        return
        // #[gamma::skip(return_value.default, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        // #[gamma::skip(expr.decrement, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        // #[gamma::skip(expr.increment, tag = "equivalent", reason = "The early return is reached only when the next character ended at EOF. Returning len+1 instead of len still exits the outer at<len loop immediately; the returned value is not a recorded source span.")]
        source_bytes.len();
    }
    let next = source_bytes[from..].iter().position(|b| table[*b as usize]).map_or(
        // #[gamma::skip(expr.decrement, expr.increment, tag = "equivalent", reason = "The changed default is used only when there are no marker candidates left. len+1 exits immediately; len-1 either splits the final multibyte character (the outer guard stops), or revisits a final non-marker ASCII byte and then exits at len. Neither can record any additional text, since no marker exists in that suffix.")]
        source_bytes.len(),
        |p|
        // #[gamma::skip(arith.add_to_mul, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
        from + p,
    );
    // #[gamma::skip(expr.decrement, tag = "timeout", reason = "Returning the byte before the next marker makes the caller step back onto bytes it already scanned, so it reaches the same marker search again and never advances.")]
    next
}

/// The length of the longest line comment marker `rest` starts with, or zero.
// #[gamma::skip(fn_value.one, fn_value.zero, tag = "equivalent", reason = "line_marker/longest is used only to compare block_length > line_length. With all supported tables, a matching block opener either has no matching line prefix, or is Lua --[[ (length 4) extending -- (length 2). Every block opener has length >=2. Returning 0/1, taking a shortest prefix, or adding 1 cannot change that comparison for these tables: a matched block still wins and a missing block has length 0 and cannot win against any nonnegative result.")]
fn line_marker(syntax: &Syntax, rest: &str) -> usize {
    // #[gamma::skip(call.replace_with_default, call_result.default, expr.increment, tag = "equivalent", reason = "line_marker/longest is used only to compare block_length > line_length. With all supported tables, a matching block opener either has no matching line prefix, or is Lua --[[ (length 4) extending -- (length 2). Every block opener has length >=2. Returning 0/1, taking a shortest prefix, or adding 1 cannot change that comparison for these tables: a matched block still wins and a missing block has length 0 and cannot win against any nonnegative result.")]
    longest(rest, syntax.doc_line.iter().chain(syntax.line).copied())
}

/// The length of the longest of `markers` that `rest` starts with, or zero for none.
// #[gamma::skip(fn_value.one, fn_value.zero, tag = "equivalent", reason = "line_marker/longest is used only to compare block_length > line_length. With all supported tables, a matching block opener either has no matching line prefix, or is Lua --[[ (length 4) extending -- (length 2). Every block opener has length >=2. Returning 0/1, taking a shortest prefix, or adding 1 cannot change that comparison for these tables: a matched block still wins and a missing block has length 0 and cannot win against any nonnegative result.")]
fn longest(rest: &str, markers: impl Iterator<Item = &'static str>) -> usize {
    // #[gamma::skip(expr.increment, iter.max_to_min, tag = "equivalent", reason = "line_marker/longest is used only to compare block_length > line_length. With all supported tables, a matching block opener either has no matching line prefix, or is Lua --[[ (length 4) extending -- (length 2). Every block opener has length >=2. Returning 0/1, taking a shortest prefix, or adding 1 cannot change that comparison for these tables: a matched block still wins and a missing block has length 0 and cannot win against any nonnegative result.")]
    markers
        .filter(|marker| rest.starts_with(marker))
        .map(str::len)
        .max()
        .unwrap_or_default()
}

/// Consumes a line comment starting at `at`, if one does.
fn scan_line_comment(syntax: &Syntax, source: &str, at: usize, rest: &str, out: &mut Vec<Segment>) -> Option<usize> {
    let (marker, kind) =
        first_match(rest, syntax.doc_line, SegmentKind::DocComment).or_else(|| first_match(rest, syntax.line, SegmentKind::Comment))?;

    let start = at.saturating_add(marker.len());
    let end = source.get(start..).map_or(
        // #[gamma::skip(expr.decrement, expr.increment, tag = "equivalent", reason = "The changed source.len() is the fallback of source.get(start..).map_or, not the newline-search fallback inside the closure. A successful marker match establishes that start=at+marker.len() is an in-bounds UTF-8 boundary. The outer map_or fallback is never used.")]
        source.len(),
        |tail| tail.find('\n').map_or(source.len(), |offset| start.saturating_add(offset)),
    );

    push_trimmed(source, start, end, kind, out);

    Some(end)
}

/// Consumes a block comment starting at `at`, if one does.
fn scan_block_comment(
    syntax: &Syntax,
    source: &str,
    at: usize,
    open: &str,
    close: &str,
    kind: SegmentKind,
    out: &mut Vec<Segment>,
) -> usize {
    let start = at.saturating_add(open.len());
    let (end, after) = find_block_end(source, start, open, close, syntax.nested_blocks);

    push_trimmed(source, start, end, kind, out);

    after
}

/// Finds where a block comment's text ends and where scanning resumes; unterminated blocks run to EOF.
///
/// Only a byte that starts a delimiter can begin one, so the search jumps between those bytes
/// rather than stepping through every character of the comment.
fn find_block_end(source: &str, start: usize, open: &str, close: &str, nested: bool) -> (usize, usize) {
    let unterminated = (source.len(), source.len());
    let (Some(text), Some(&close_byte), Some(&open_byte)) = (source.get(start..), close.as_bytes().first(), open.as_bytes().first()) else {
        return unterminated;
    };
    let mut depth = 1usize;
    let mut at = 0usize;

    while let Some(haystack) = text.as_bytes().get(at..) {
        // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "For a non-nested block memchr2 also stops at bytes equal to the opener's first byte. Such a stop either starts the closer, which memchr would have found at the same offset, or falls to the last branch, which steps over one whole character that cannot start the closer. The closer found is the same.")]
        let Some(offset) = (if nested {
            memchr2(close_byte, open_byte, haystack)
        } else {
            memchr(close_byte, haystack)
        }) else {
            // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "Continuing when no delimiter remains searches the same text again forever.")]
            break;
        };
        // #[gamma::skip(arith.add_to_mul, tag = "timeout", reason = "Multiplying the cursor by the offset misplaces the delimiter, so the cursor can stop advancing and the block search loops forever.")]
        let found = at + offset;
        let rest = text
            .get(found..)
            .expect("a delimiter's first byte is never a UTF-8 continuation byte, so it starts a character");

        if rest.starts_with(close) {
            depth -= 1;

            if depth == 0 {
                return (start + found, start + found + close.len());
            }

            at = found + close.len();
        } else if nested && rest.starts_with(open) {
            depth += 1;
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Not stepping past a nested opener finds it again forever.")]
            at = found + open.len();
        } else {
            // #[gamma::skip(stmt.delete_assign, arith.add_to_mul, tag = "timeout", reason = "Not stepping past a non-matching delimiter byte finds it again forever.")]
            // #[gamma::skip(fallback.map_or_to_default, literal.int_decrement, literal.int_increment, tag = "equivalent", reason = "found is the offset of a byte memchr found in text, so rest is non-empty, chars().next() is always Some, and the fallback is never used.")]
            at = found + rest.chars().next().map_or(1, char::len_utf8);
        }
    }

    unterminated
}

/// Consumes a string literal starting at `at`, if one does.
fn scan_string(syntax: &Syntax, source: &str, at: usize, rest: &str, out: &mut Vec<Segment>) -> Option<usize> {
    let form = syntax.strings.iter().find(|form| rest.starts_with(form.open))?;

    let start = at.saturating_add(form.open.len());
    let Some((end, after)) = find_string_end(source, start, form) else {
        // Unterminated: resume after the opener to avoid skipping the rest of the file.
        return Some(start);
    };

    let kind = if form.documentation {
        SegmentKind::DocComment
    } else {
        SegmentKind::StringLiteral
    };

    push_trimmed(source, start, end, kind, out);

    Some(after)
}

/// Finds where a string literal's text ends and where scanning resumes, or `None` if it never ends.
fn find_string_end(source: &str, start: usize, form: &StringSyntax) -> Option<(usize, usize)> {
    let mut at = start;

    while
    // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "At at==len the added string-search iteration returns None, either from the ASCII sentinel search on an empty slice or from chars().next(). The original falls out of the loop and returns the same None.")]
    at < source.len() {
        let mut rest = source.get(at..)?;

        if
        // #[gamma::skip(cond.always_false, cond.always_true, cond.negate, logical.and_remove_left, logical.and_remove_right, logical.and_to_or, relational.eq_to_ne, tag = "equivalent", reason = "All currently supported string forms have nonempty ASCII closing delimiters and absent/ASCII escapes. This condition only chooses an optimization. Disabling it uses equivalent character stepping. Enabling it for a multi-byte ASCII delimiter remains correct: memchr locates its first byte, then starts_with(form.close) verifies the entire delimiter before accepting it; mismatched prefixes advance normally.")]
        form.close.len() ==
        // #[gamma::skip(literal.int_decrement, literal.int_increment, tag = "equivalent", reason = "All currently supported string forms have nonempty ASCII closing delimiters and absent/ASCII escapes. This condition only chooses an optimization. Disabling it uses equivalent character stepping. Enabling it for a multi-byte ASCII delimiter remains correct: memchr locates its first byte, then starts_with(form.close) verifies the entire delimiter before accepting it; mismatched prefixes advance normally.")]
        1 && form.close.is_ascii()
            && form.escape.is_none_or(|escape| escape.is_ascii())
        {
            let close = form.close.as_bytes()[0];
            let escape = form
                .escape
                .map(|escape| u8::try_from(escape).expect("an ASCII escape fits in one byte"));
            let found = match (escape, form.multiline) {
                (Some(escape), true) => memchr2(close, escape, rest.as_bytes()),
                (Some(escape), false) => memchr3(close, escape, b'\n', rest.as_bytes()),
                (None, true) => memchr(close, rest.as_bytes()),
                (None, false) => memchr2(close, b'\n', rest.as_bytes()),
            }?;
            // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "Removing at+=found disables the sentinel jump but still checks and advances the current character each iteration. A future sentinel is eventually reached; absence of any sentinel still proves no possible closer. The answer is unchanged (potentially quadratic work instead of linear).")]
            at = at.saturating_add(found);
            rest =
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "at was valid before the ASCII sentinel search, and found points at an ASCII byte in the remaining valid string. Adding it yields another in-bounds character boundary. source.get(at..) cannot return None here.")]
            source.get(at..)?;
        }

        if rest.starts_with(form.close) {
            return Some((at, at.saturating_add(form.close.len())));
        }

        let c =
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "The enclosing at<len guard supplies a nonempty valid slice; if the ASCII jump runs, a found sentinel is itself a byte in that slice. Consequently rest.chars().next() cannot be None.")]
        rest.chars().next()?;

        if !form.multiline && c == '\n' {
            return None;
        }

        let width = if form.escape == Some(c) {
            // Skip the escape and whatever it quotes, so that `\"` does not end the literal.
            let escaped = rest.chars().nth(1).map_or(
                // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "The changed map_or fallback is used only for a final escape with no following character. Adding one extra byte then overshoots EOF instead of landing on EOF. Both routes return None for the unterminated string; no segment is produced.")]
                0,
                char::len_utf8,
            );
            c.len_utf8().saturating_add(escaped)
        } else {
            c.len_utf8()
        };

        // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        at = at.saturating_add(width);
    }

    None
}

/// Consumes a declaration keyword and the name it introduces, if one starts at `at`.
fn scan_declaration(syntax: &Syntax, source: &str, at: usize, rest: &str, out: &mut Vec<Segment>) -> Option<usize> {
    if !at_word_start(source, at) {
        return
        // #[gamma::skip(option.none_to_some, tag = "equivalent", reason = "Changing the early declaration rejection from None to Some(0) is observationally rejected by the caller next>at guard for every usize at. Declaration scanning is the last consumer, so both results take the identical marker-skip fallback.")]
        None;
    }

    let mut cursor = at.saturating_add(keyword_at(syntax.declarations, rest)?);

    // A declaration may be several words before its name: `let mut count` in Rust, `typedef
    // struct Node` in C. Each of those words is either another declaration keyword or a listed
    // modifier, and the first word that is neither is the name.
    loop {
        let (start, word) = next_word(source, cursor)?;

        if syntax.declarations.contains(&word) || syntax.declaration_modifiers.contains(&word) {
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            cursor = start.saturating_add(word.len());
            continue;
        }

        let end = start.saturating_add(word.len());

        // Skip placeholders like `_` or `_1`.
        if word.chars().any(char::is_alphabetic) {
            out.push(Segment::new(SegmentKind::Identifier, Span::new(start, end)));
        }

        return Some(end);
    }
}

/// Whether `at` is the start of a word (not the middle of a name).
fn at_word_start(source: &str, at: usize) -> bool {
    source
        .get(..at)
        .and_then(|head| head.chars().next_back())
        .is_none_or(|c| !continues_a_name(c))
}

/// The length of the declaration keyword `rest` begins with, if it begins with one.
fn keyword_at(keywords: &[&str], rest: &str) -> Option<usize> {
    keywords
        .iter()
        .find(|keyword| {
            rest.strip_prefix(**keyword)
                .is_some_and(|tail| tail.chars().next().is_none_or(|c| !continues_a_name(c)))
        })
        .map(|keyword| keyword.len())
}

/// The next name-shaped word at or after `from`, separated only by whitespace.
fn next_word(source: &str, from: usize) -> Option<(usize, &str)> {
    let rest = source.get(from..)?;
    let start = from.saturating_add(rest.len().saturating_sub(rest.trim_start().len()));

    let tail =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "next_word first slices rest at from, so from is valid. trim_start removes a valid UTF-8 prefix no longer than rest; start=from+removed is in-bounds and on a boundary. This second get(start..) cannot fail.")]
    source.get(start..)?;
    let word =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "tail.find on a char predicate yields a valid character boundary; its None fallback tail.len() is also valid. Taking tail.get(..that_boundary) cannot fail.")]
    tail.get(..tail.find(|c: char| !continues_a_name(c)).unwrap_or(tail.len()))?;

    word.chars().next().is_some_and(starts_a_name).then_some((start, word))
}

/// Whether `character` may appear inside a name.
fn continues_a_name(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Whether `character` may begin a name.
fn starts_a_name(character: char) -> bool {
    character.is_alphabetic() || character == '_'
}

/// The first marker in `markers` that `rest` starts with, paired with `kind`.
fn first_match<'a>(rest: &str, markers: &'a [&'a str], kind: SegmentKind) -> Option<(&'a str, SegmentKind)> {
    markers
        .iter()
        .find(|marker| rest.starts_with(*marker))
        .map(|marker| (*marker, kind))
}

/// The first delimiter pair in `pairs` whose opener `rest` starts with, paired with `kind`.
fn first_pair_match<'a>(rest: &str, pairs: &'a [(&'a str, &'a str)], kind: SegmentKind) -> Option<(&'a str, &'a str, SegmentKind)> {
    pairs
        .iter()
        .find(|&&(open, _)| rest.starts_with(open))
        .map(|&(open, close)| (open, close, kind))
}

/// Records `source[start..end]` trimmed of surrounding whitespace, skipping empty results.
fn push_trimmed(source: &str, start: usize, end: usize, kind: SegmentKind, out: &mut Vec<Segment>) {
    let text = source.get(start..end).unwrap_or_default();

    let trimmed = text.trim();

    if trimmed.is_empty() {
        return;
    }

    let leading = text.len().saturating_sub(text.trim_start().len());
    let from = start.saturating_add(leading);

    out.push(Segment::new(kind, Span::new(from, from.saturating_add(trimmed.len()))));
}

/// Finds the prose in a Markdown document, skipping fenced blocks, indented code, inline code, HTML
/// tags, link destinations, and link reference definitions, and records where its blocks of prose
/// start and where its links lead.
pub(crate) fn scan_markdown(source: &str, prose: &mut Vec<Segment>, blocks: &mut Vec<usize>, links: &mut Vec<MarkdownLink>) {
    let mut state = MarkdownLines::default();
    let mut at = 0usize;

    for line in source.split_inclusive('\n') {
        match state.advance(line) {
            Line::Skipped => {}
            Line::Definition(definition) => links.push(definition.shifted(at)),
            Line::Prose { starts_block } => {
                if starts_block {
                    blocks.push(at);
                }
                scan_markdown_line(source, at, line, prose, links);
            }
        }

        at = at.saturating_add(line.len());
    }
}

/// What one line of a Markdown document holds.
enum Line {
    /// Code, a fence, or a blank line.
    Skipped,

    /// A link reference definition, with its spans relative to the line.
    Definition(MarkdownLink),

    /// Text to scan for prose, and whether it opens a new block rather than continuing a paragraph.
    Prose { starts_block: bool },
}

/// Whether `line` is a block of its own that a paragraph cannot continue past: an ATX heading, a
/// thematic break of three or more markers, a one-line HTML comment, or a block-quote line with
/// nothing after its markers. Block-quote markers before any of these are set aside.
fn stands_alone(line: &str) -> bool {
    if indent_width(line) >= INDENTED_CODE {
        return false;
    }

    let trimmed = line.trim();
    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A char-array pattern matches any of its members, so trimming with the same characters in another order removes the same prefix.")]
    let content = trimmed.trim_start_matches(['>', ' ', '\t']);

    if content.is_empty() || content.starts_with("<!--") && content.ends_with("-->") {
        return true;
    }

    let hashes = delimiter_run(content, '#');

    if (1..=6).contains(&hashes) {
        return content[hashes..].chars().next().is_none_or(char::is_whitespace);
    }

    let marker = content.chars().next();

    matches!(marker, Some('*' | '-' | '_'))
        && content
            .chars()
            .all(|character| Some(character) == marker || character == ' ' || character == '\t')
        && content.chars().filter(|&character| Some(character) == marker).count() >= 3
}

/// Whether `line` underlines the paragraph above it, making that paragraph a heading.
fn is_underline(line: &str) -> bool {
    if indent_width(line) >= INDENTED_CODE {
        return false;
    }

    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A char-array pattern matches any of its members, so trimming with the same characters in another order removes the same prefix.")]
    let content = line.trim().trim_start_matches(['>', ' ', '\t']);
    let marker = content.chars().next();

    matches!(marker, Some('=' | '-')) && content.chars().all(|character| Some(character) == marker)
}

/// State the Markdown scanner carries between lines.
#[derive(Debug)]
struct Markdown {
    fenced: Option<Fence>,
    indented: bool,
    in_list: bool,

    /// Whether the previous line was blank. True at the start, so a document may open with a code
    /// block.
    after_blank: bool,
}

impl Default for Markdown {
    fn default() -> Self {
        Self {
            fenced: None,
            indented:
            // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Initial Markdown indented=true is unobservable: initially after_blank=true and in_list=false already cause any >=4-column nonblank line to enter indented code, while a narrower line clears indented and a fence resets it. Initial blank lines preserve those same facts until a nonblank line decides the state.")]
            false,
            in_list: false,
            after_blank: true,

        }
    }
}

/// The block state of a Markdown document and whether a paragraph is open.
#[derive(Debug, Default)]
struct MarkdownLines {
    blocks: Markdown,

    /// Whether the previous line left a paragraph open, which the next line may continue.
    in_paragraph: bool,
}

impl MarkdownLines {
    /// Advances over `line` and says what it holds.
    fn advance(&mut self, line: &str) -> Line {
        if !self.blocks.admits(line) {
            self.in_paragraph = false;
            return Line::Skipped;
        }

        // A definition cannot interrupt a paragraph, so a line that looks like one there is the
        // paragraph's continuation.
        if !self.in_paragraph
            && let Some(definition) = reference_definition(line)
        {
            return Line::Definition(definition);
        }

        let alone = stands_alone(line);
        let starts_block = alone || !self.in_paragraph;
        self.in_paragraph = !(alone || self.in_paragraph && is_underline(line));

        Line::Prose { starts_block }
    }
}

impl Markdown {
    /// Advances the block state over `line` and says whether it may hold prose.
    fn admits(&mut self, line: &str) -> bool {
        let trimmed = line.trim();

        if let Some(open) = self.fenced {
            if closes_fence(trimmed, open) {
                self.fenced = None;
            }

            // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "While fenced is Some, indented/after_blank are already false from the opening-fence branch and are never changed by any other path while the fence remains open. Deleting this redundant reset leaves the same state, including on the closing line.")]
            self.indented = false;
            // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "While fenced is Some, indented/after_blank are already false from the opening-fence branch and are never changed by any other path while the fence remains open. Deleting this redundant reset leaves the same state, including on the closing line.")]
            self.after_blank = false;

            return false;
        }

        if let Some(open) = fence_at(trimmed) {
            self.fenced = Some(open);
            // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "These opening-fence assignments cannot affect subsequent prose independently: the branch returns false, all further lines are handled by the fenced branch, and that branch unconditionally resets indented and after_blank to false, including when a closing fence is found. If there is no closing fence, no later prose is admitted. Deleting/changing just an opening reset is therefore unobservable.")]
            self.indented =
            // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "These opening-fence assignments cannot affect subsequent prose independently: the branch returns false, all further lines are handled by the fenced branch, and that branch unconditionally resets indented and after_blank to false, including when a closing fence is found. If there is no closing fence, no later prose is admitted. Deleting/changing just an opening reset is therefore unobservable.")]
            false;
            // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "These opening-fence assignments cannot affect subsequent prose independently: the branch returns false, all further lines are handled by the fenced branch, and that branch unconditionally resets indented and after_blank to false, including when a closing fence is found. If there is no closing fence, no later prose is admitted. Deleting/changing just an opening reset is therefore unobservable.")]
            self.after_blank =
            // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "These opening-fence assignments cannot affect subsequent prose independently: the branch returns false, all further lines are handled by the fenced branch, and that branch unconditionally resets indented and after_blank to false, including when a closing fence is found. If there is no closing fence, no later prose is admitted. Deleting/changing just an opening reset is therefore unobservable.")]
            false;

            return false;
        }

        if trimmed.is_empty() {
            // A blank line does not close an indented block — one may hold blank lines — but it
            // does open the position where the next one may start.
            self.after_blank = true;

            return
            // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "For a blank/whitespace-only Markdown line, returning true merely invokes scan_markdown_line, whose push_trimmed calls produce no segments. The state update after_blank=true remains unchanged.")]
            false;
        }

        let width = indent_width(line);

        if width >= INDENTED_CODE && (self.indented || (self.after_blank && !self.in_list)) {
            self.indented = true;
        } else {
            self.indented = false;

            if width < INDENTED_CODE {
                // A list stays open across its own indented continuation lines, and closes at the
                // next line at the left margin that is not itself a bullet.
                self.in_list = starts_a_list_item(trimmed) || (self.in_list && width > 0);
            }
        }

        self.after_blank = false;

        !self.indented
    }
}

/// A Markdown fence's delimiter and the length of its opening run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fence {
    delimiter: char,
    length: usize,
}

/// A fence opening at the start of `text`.
fn fence_at(text: &str) -> Option<Fence> {
    let delimiter = text.chars().next()?;

    if delimiter != '`' && delimiter != '~' {
        return None;
    }

    let length = delimiter_run(text, delimiter);

    (length >= 3).then_some(Fence { delimiter, length })
}

/// Whether `text` closes `open`.
fn closes_fence(text: &str, open: Fence) -> bool {
    let length = delimiter_run(text, open.delimiter);

    length >= open.length && matches!(text.get(length..), Some(tail) if tail.trim_ascii().is_empty())
}

fn delimiter_run(text: &str, delimiter: char) -> usize {
    let mut length = 0;

    for character in text.chars() {
        if character != delimiter {
            break;
        }
        length += 1;
    }

    length
}

/// The indent, in columns, at which a line becomes an indented code block.
const INDENTED_CODE: usize = 4;

/// The width of a line's indent, counting a tab as a full indent of its own.
fn indent_width(line: &str) -> usize {
    let mut width = 0;

    for character in line.chars() {
        match character {
            '\t' => width += INDENTED_CODE,
            ' ' => width += 1,
            _ => break,
        }
    }

    width
}

/// Whether `trimmed` opens a list item.
fn starts_a_list_item(trimmed: &str) -> bool {
    let bulleted = matches!(
        trimmed.strip_prefix(['-', '*', '+']),
        Some(rest) if rest.is_empty() || rest.starts_with(' ')
    );

    let digits = trimmed.trim_start_matches(is_ascii_digit);

    bulleted || (digits.len() < trimmed.len() && (digits.starts_with(". ") || digits.starts_with(") ")))
}

const fn is_ascii_digit(character: char) -> bool {
    character.is_ascii_digit()
}

/// Removes fenced code blocks from comment segments, including the fence markers.
fn drop_fenced_comments(syntax: &Syntax, source: &str, out: &mut Vec<Segment>, first: usize) {
    let mut fenced = None;
    let mut previous: Option<Segment> = None;
    let mut write = first;

    for read in first..out.len() {
        let segment = out[read];
        let text = segment.text(source).unwrap_or_default();
        let one_line = segment.kind() != SegmentKind::Prose && !text.contains('\n');

        if !one_line || !adjacent(syntax, source, previous.as_ref(), &segment) {
            fenced =
            // #[gamma::skip(assign_value.default, tag = "equivalent", reason = "The mutated expression is None for an Option<Fence>. Default::default() for that exact type is also None, with no side effects.")]
            None;
        }

        previous = Some(segment);

        let remove = if !one_line {
            false
        } else if let Some(open) = fenced {
            if closes_fence(text, open) {
                fenced =
                // #[gamma::skip(assign_value.default, tag = "equivalent", reason = "The mutated expression is None for an Option<Fence>. Default::default() for that exact type is also None, with no side effects.")]
                None;
            }
            true
        } else if let Some(open) = fence_at(text) {
            fenced = Some(open);
            true
        } else {
            false
        };

        if !remove {
            out[write] = segment;
            write = write.saturating_add(1);
        }
    }

    out.truncate(write);
}

/// Whether `segment` continues the comment `previous` began, rather than starting a new one.
fn adjacent(syntax: &Syntax, source: &str, previous: Option<&Segment>, segment: &Segment) -> bool {
    let Some(previous) = previous else {
        return
        // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "previous=None occurs only on the first iteration, when fenced is also None. Whether adjacent returns false or true can only redundantly assign fenced=None or leave it None. The segment is then processed identically.")]
        false;
    };

    if previous.kind() != segment.kind() && !continues_across_kinds(syntax, previous.kind(), segment.kind()) {
        return false;
    }

    let between = source.get(previous.span().end..segment.span().start).unwrap_or_default();

    // Anything with a letter or a digit in it is code, not the leftovers of a comment marker.
    if between.chars().any(char::is_alphanumeric) {
        return false;
    }

    // A blank line between comments ends the run.
    let Some((_first, after_first)) = between.split_once('\n') else {
        return true;
    };
    let Some((interior, _last)) = after_first.rsplit_once('\n') else {
        return true;
    };

    for line in interior.split('\n') {
        if line.trim().is_empty() {
            return false;
        }
    }

    true
}

/// Whether a comment of `previous` kind and one of `next` kind can belong to the same run.
const fn continues_across_kinds(syntax: &Syntax, previous: SegmentKind, next: SegmentKind) -> bool {
    syntax.mixed_comment_runs
        && matches!(previous, SegmentKind::Comment | SegmentKind::DocComment)
        && matches!(next, SegmentKind::Comment | SegmentKind::DocComment)
}

/// Records the prose runs in one Markdown line, skipping code spans, HTML tags, and link
/// destinations, and records the destinations in `links`.
///
/// A backtick run opens a code span only if a later run of the same length closes it; otherwise
/// the whole run is literal text, as the Markdown specification has it. Each run's closer is found
/// up front, so a line of many unmatched runs is not scanned again once per run.
fn scan_markdown_line(source: &str, base: usize, line: &str, out: &mut Vec<Segment>, links: &mut Vec<MarkdownLink>) {
    let runs = backtick_runs(line);
    let closers = next_run_of_same_length(&runs);
    let mut next_run = 0usize;
    let mut run_start = 0usize;
    let mut at = 0usize;

    while let Some(offset) = line.as_bytes().get(at..).and_then(|rest| memchr3(b'`', b']', b'<', rest)) {
        // #[gamma::skip(arith.add_to_mul, tag = "timeout", reason = "Multiplying the cursor by the offset misplaces the markup byte, so the cursor can stop advancing and the line scan loops forever.")]
        let found = at + offset;

        let (skip_to, resume) = if line.as_bytes()[found] == b'`' {
            while runs[next_run].0 < found {
                // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing to the next backtick run spins on the same run forever.")]
                next_run += 1;
            }
            let (_, length) = runs[next_run];
            let end_of_closer = closers[next_run].map(|closer| runs[closer].0 + length);
            // #[gamma::skip(arith.add_to_mul, tag = "timeout", reason = "Multiplying the run start by its length can move the resume point backwards, so the line scan revisits the same run forever.")]
            (end_of_closer, found + length)
        } else {
            let markup = if line.as_bytes()[found] == b'<' {
                (!is_escaped(line.as_bytes(), found))
                    .then(|| html_tag_length(&line.as_bytes()[found..]))
                    .flatten()
            } else if let Some(rest) = line[found..].strip_prefix("](")
                && let Some((destination, close)) = inline_link(rest)
            {
                let open = base + found + "](".len();
                links.push(MarkdownLink {
                    label: None,
                    destination: destination.shifted(open),
                });
                Some(close + "]()".len())
            } else {
                None
            };
            // #[gamma::skip(arith.add_to_mul, tag = "timeout", reason = "Multiplying a markup length by a cursor of zero skips to the start of the line, so the line scan finds the same markup again forever.")]
            let skip_to = markup.map(|length| found + length);
            // #[gamma::skip(arith.add_to_mul, arith.add_to_sub, literal.int_decrement, tag = "timeout", reason = "Resuming at or before a bracket or angle bracket that starts no link destination or tag finds the same byte again forever.")]
            (skip_to, found + 1)
        };

        if let Some(skip_to) = skip_to {
            push_trimmed(source, base + run_start, base + found, SegmentKind::Prose, out);
            run_start = skip_to;
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Not jumping past a code span or link destination finds the same markup again forever.")]
            at = skip_to;
        } else {
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Not stepping past unmatched markup finds the same markup again forever.")]
            at = resume;
        }
    }

    push_trimmed(source, base + run_start, base + line.len(), SegmentKind::Prose, out);
}

/// Every maximal run of backticks in `line`, as its start and length.
fn backtick_runs(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut runs = Vec::new();
    let mut at = 0usize;

    while let Some(offset) = bytes.get(at..).and_then(|rest| memchr(b'`', rest)) {
        // #[gamma::skip(arith.add_to_mul, tag = "outofmem", reason = "Multiplying the cursor by the offset misplaces the run, so its counted length can be zero and runs are pushed without the cursor advancing until memory runs out.")]
        let start = at + offset;
        // #[gamma::skip(relational.eq_to_ne, literal.byte_to_distinct, literal.byte_to_nul, tag = "outofmem", reason = "Counting anything other than the backticks at a found backtick gives a zero-length run, so the cursor stops advancing and runs are pushed until memory runs out.")]
        let length = bytes[start..].iter().take_while(|&&byte| byte == b'`').count();
        runs.push((start, length));
        // #[gamma::skip(stmt.delete_assign, arith.add_to_mul, tag = "outofmem", reason = "Not moving the cursor past the run finds the same run again, pushing it until memory runs out.")]
        at = start + length;
    }

    runs
}

/// For each run, the index of the next later run of the same length, if any.
fn next_run_of_same_length(runs: &[(usize, usize)]) -> Vec<Option<usize>> {
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "The fallback applies only when there are no runs, and then the table is never indexed, so its size is unobservable.")]
    let longest = runs.iter().map(|&(_, length)| length).max().unwrap_or(0);
    let mut latest: Vec<Option<usize>> = vec![None; longest + 1];
    let mut closers = vec![None; runs.len()];

    for (index, &(_, length)) in runs.iter().enumerate().rev() {
        closers[index] = latest[length];
        latest[length] = Some(index);
    }

    closers
}

/// The length of the HTML open or closing tag at the start of `text`, if one is there and ends on
/// this line.
///
/// A tag is markup throughout, its attribute values included, just as an HTML file's tags are; the
/// text between two tags is still prose. A `<` that does not open a tag the way the Markdown
/// specification has it, such as `a < b` or an `<!--` comment, is left as text.
fn html_tag_length(text: &[u8]) -> Option<usize> {
    let closing = text.get(1) == Some(&b'/');
    let mut at = 1 + usize::from(closing);

    if !text.get(at).is_some_and(u8::is_ascii_alphabetic) {
        // #[gamma::skip(option.none_to_some, tag = "timeout", reason = "A zero-length tag leaves the line scan's cursor on the same angle bracket, so it finds it again forever.")]
        return None;
    }
    at += byte_run(text, at, is_tag_name_byte);

    loop {
        let spaced = byte_run(text, at, is_space_byte);
        // #[gamma::skip(assign.add_to_sub, tag = "timeout", reason = "Stepping back over the spaces returns the cursor to an attribute already read, so the tag is parsed again forever.")]
        at += spaced;

        match text.get(at) {
            Some(b'>') => return Some(at + 1),
            Some(b'/') if !closing && text.get(at + 1) == Some(&b'>') => return Some(at + 2),
            Some(&byte) if !closing && spaced > 0 && (byte.is_ascii_alphabetic() || byte == b'_' || byte == b':') => {
                at += byte_run(text, at, is_attribute_name_byte);
                at = attribute_value_end(text, at)?;
            }
            // #[gamma::skip(option.none_to_some, tag = "timeout", reason = "A zero-length tag leaves the line scan's cursor on the same angle bracket, so it finds it again forever.")]
            _ => return None,
        }
    }
}

/// Where an attribute whose name ends at `name_end` ends, past its value if it has one.
fn attribute_value_end(text: &[u8], name_end: usize) -> Option<usize> {
    let mut at = name_end + byte_run(text, name_end, is_space_byte);

    if text.get(at) != Some(&b'=') {
        // The spaces were only a look for `=`: with no value they separate the next attribute,
        // which the caller reads only after spaces.
        return Some(name_end);
    }
    at += 1;
    at += byte_run(text, at, is_space_byte);

    if let Some(&quote @ (b'"' | b'\'')) = text.get(at) {
        let value = at + 1;
        text.get(value..)
            .and_then(|rest| memchr(quote, rest))
            .map(|close| value + close + 1)
    } else {
        let length = byte_run(text, at, is_unquoted_value_byte);
        (length > 0).then_some(at + length)
    }
}

/// How many bytes from `from` onwards `accept` admits.
fn byte_run(text: &[u8], from: usize, accept: fn(u8) -> bool) -> usize {
    text.iter().skip(from).take_while(|&&byte| accept(byte)).count()
}

/// Whether the byte at `at` is escaped by an odd run of backslashes before it.
fn is_escaped(text: &[u8], at: usize) -> bool {
    text[..at].iter().rev().take_while(|&&byte| byte == b'\\').count() % 2 == 1
}

const fn is_space_byte(byte: u8) -> bool {
    byte.is_ascii_whitespace()
}

const fn is_tag_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

const fn is_attribute_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-')
}

const fn is_unquoted_value_byte(byte: u8) -> bool {
    !byte.is_ascii_whitespace() && !matches!(byte, b'"' | b'\'' | b'=' | b'<' | b'>' | b'`')
}

/// The longest link label, in characters, that Markdown recognizes.
const MAX_LABEL: usize = 999;

/// Parses `line` as a single-line link reference definition, `[label]: destination "title"`.
///
/// The spans are relative to `line`. None of the definition is prose: the label and the
/// destination are never rendered, and a title is skipped just as an inline link's is. The
/// definition must be indented by fewer than four columns, its label must be at most 999
/// characters, its destination and any title must sit on this line, an empty destination must be
/// written `<>`, and a label opening with `^` is a footnote, whose text is prose. Whether a
/// paragraph surrounds the line, which would make it a continuation instead, is for the caller to
/// decide.
fn reference_definition(line: &str) -> Option<MarkdownLink> {
    if indent_width(line) >= INDENTED_CODE {
        return None;
    }
    // A tab is at least four columns, so only spaces can lead a definition.
    let bracket = line.len() - line.trim_start_matches(' ').len();
    let label_start = bracket + "[".len();
    let rest = line[bracket..].strip_prefix('[')?;
    let label_end = label_start + closing_delimiter(rest.as_bytes(), Some(b'['), b']')?;
    let label = &line[label_start..label_end];

    if label.trim().is_empty() || label.starts_with('^') || label.chars().count() > MAX_LABEL {
        return None;
    }

    let target = line[label_end..].strip_prefix("]:")?;
    let after = target.trim_ascii_start();
    let start = line.len() - after.len();
    let (destination, end) = link_destination(line, start)?;

    if destination.is_empty() && !after.starts_with('<') {
        return None;
    }

    let title = line
        .get(end..)
        .expect("a destination ends at an ASCII delimiter or the end of the line");

    if !title.is_empty() && !title.starts_with(|character: char| character.is_ascii_whitespace()) {
        return None;
    }

    is_link_title(title.trim_ascii()).then_some(MarkdownLink {
        label: Some(Span::new(label_start, label_end)),
        destination,
    })
}

/// The destination of the inline link whose text `rest` follows, starting just after the link's
/// `(`, and where in `rest` the `)` that closes the link sits.
///
/// The link holds an optional destination, written bare or between `<` and `>`, then, after
/// whitespace, an optional title in double quotes, single quotes, or parentheses. `None` means
/// `rest` does not close an inline link, so the text is prose.
fn inline_link(rest: &str) -> Option<(Span, usize)> {
    let (destination, mut at) = link_destination(rest, rest.len() - rest.trim_ascii_start().len())?;

    let after = rest
        .get(at..)
        .expect("a destination ends at an ASCII delimiter or the end of the text");
    let title = after.trim_ascii_start();
    at += after.len() - title.len();

    if !title.starts_with(')') {
        if title.len() == after.len() {
            return None;
        }
        at += link_title_length(title.as_bytes())?;
        let after = rest.get(at..).expect("a title ends just past its ASCII closing delimiter");
        at += after.len() - after.trim_ascii_start().len();
    }

    rest.get(at..)
        .expect("only ASCII whitespace was skipped after the title")
        .starts_with(')')
        .then_some((destination, at))
}

/// The link destination starting at `at` in `text`, without the `<` and `>` that may surround it,
/// and where what follows it begins.
///
/// A bare destination runs up to ASCII whitespace or an unmatched `)`, and parentheses nest in it;
/// one between angle brackets may hold spaces but not an unescaped `<`.
fn link_destination(text: &str, at: usize) -> Option<(Span, usize)> {
    let body = &text.as_bytes()[at..];

    if let Some(inside) = body.strip_prefix(b"<") {
        let close = closing_delimiter(inside, Some(b'<'), b'>')?;
        let start = at + "<".len();
        return Some((Span::new(start, start + close), start + close + ">".len()));
    }

    let length = bare_destination_length(body)?;
    Some((Span::new(at, at + length), at + length))
}

/// How long the bare link destination opening `text` is: up to ASCII whitespace or an unmatched
/// `)`, or `None` if a parenthesis inside it is left open.
///
/// A backslash escapes only ASCII punctuation, as in Markdown; before anything else it is a
/// backslash like any other.
fn bare_destination_length(text: &[u8]) -> Option<usize> {
    let mut depth = 0_usize;
    let mut bytes = text.iter().enumerate().peekable();

    while let Some((at, &byte)) = bytes.next() {
        match byte {
            b'\\' => {
                _ = bytes.next_if(|(_, next)| next.is_ascii_punctuation());
            }
            b'(' => depth += 1,
            b')' => match depth.checked_sub(1) {
                Some(outer) => depth = outer,
                None => return Some(at),
            },
            _ if byte.is_ascii_whitespace() => return (depth == 0).then_some(at),
            _ => {}
        }
    }

    (depth == 0).then_some(text.len())
}

/// Where the first unescaped `close` in `text` sits, unless an unescaped `open` comes first.
fn closing_delimiter(text: &[u8], open: Option<u8>, close: u8) -> Option<usize> {
    let mut bytes = text.iter().enumerate();

    while let Some((at, &byte)) = bytes.next() {
        if byte == b'\\' {
            _ = bytes.next();
        } else if byte == close {
            return Some(at);
        } else if Some(byte) == open {
            return None;
        }
    }

    None
}

/// Whether `title` is empty or one quoted or parenthesized link title.
fn is_link_title(title: &str) -> bool {
    title.is_empty() || link_title_length(title.as_bytes()) == Some(title.len())
}

/// How long the quoted or parenthesized link title opening `text` is, delimiters included.
fn link_title_length(text: &[u8]) -> Option<usize> {
    let (open, close) = match text.first()? {
        &quote @ (b'"' | b'\'') => (None, quote),
        b'(' => (Some(b'('), b')'),
        _ => {
            return
        // #[gamma::skip(option.none_to_some, tag = "equivalent", reason = "A zero length is no title either way: is_link_title compares it with a nonempty title's length, and inline_link then finds the same non-) byte where the title would start and rejects the link.")]
        None;
        }
    };

    closing_delimiter(&text[1..], open, close).map(|end| end + "()".len())
}

#[cfg(test)]
mod tests {
    // This crate is otherwise tested through `tests/`, against the promise it makes to a caller.
    // These few live here because they are the failure modes of private guards: each guard exists
    // so that an offset a caller got wrong degrades quietly instead of panicking in the middle of
    // a file, and every public input keeps the invariant the guard defends, so nothing from
    // outside can ever ask what happens when it is broken.

    use super::{
        Fence, backtick_runs, char_literal_length, closes_fence, delimiter_run, find_block_end, find_string_end, next_run_of_same_length,
        next_word, push_trimmed, reference_definition, scan, starts_a_list_item,
    };
    use crate::segment::SegmentKind;
    use crate::syntax::{StringSyntax, Syntax};

    #[test]
    fn a_definition_indented_four_columns_is_not_one() {
        // Outside a list such a line is code or continues a paragraph before this is asked; inside
        // one, where indentation counts from the item's content, the line stays checkable prose.
        assert!(reference_definition("   [a]: b").is_some());
        assert!(reference_definition("    [a]: b").is_none());
        assert!(reference_definition("\t[a]: b").is_none());
    }

    #[test]
    fn a_definition_title_must_be_set_apart_from_its_destination() {
        assert!(reference_definition("[a]: <b.md> \"t\"\n").is_some());
        assert!(reference_definition("[a]: <b.md>\"t\"\n").is_none());
    }

    #[test]
    fn a_block_comment_searched_from_inside_a_character_is_treated_as_unterminated() {
        // The closer is right there in the source, and the search still must not find it: an
        // offset that splits a character cannot be sliced from, so the only honest answer is the
        // one given for a comment whose end never arrives.
        let source = "\u{e9}*/";

        let (end, after) = find_block_end(source, 1, "/*", "*/", false);

        assert_eq!(end, source.len());
        assert_eq!(after, source.len());
    }

    #[test]
    fn a_non_escaping_single_line_string_stops_at_its_delimiter_or_newline() {
        let form = StringSyntax {
            open: "'",
            close: "'",
            escape: None,
            multiline: false,
            documentation: false,
        };

        assert_eq!(find_string_end("'closed'\nafter", 1, &form), Some((7, 8)));
        assert_eq!(find_string_end("'unterminated\nafter", 1, &form), None);
        assert_eq!(find_string_end("\u{e9}", 1, &form), None);
        assert_eq!(find_string_end("", 0, &form), None);
    }

    #[test]
    fn a_segment_whose_bounds_cannot_be_sliced_is_dropped_rather_than_recorded() {
        let mut out = Vec::new();

        // Backwards, and then a range that splits a character. Neither names any text, so neither
        // can become a segment.
        push_trimmed("hello", 4, 1, SegmentKind::Comment, &mut out);
        push_trimmed("h\u{e9}llo", 0, 2, SegmentKind::Comment, &mut out);

        assert_eq!(out.len(), 0);
    }

    #[test]
    fn character_literals_are_one_character_or_one_escape_on_one_line() {
        for (rest, expected) in [
            ("'\"' x", Some(3)),
            ("'é'", Some(4)),
            ("'\\''", Some(4)),
            ("'\\\"'", Some(4)),
            ("'\\\\'", Some(4)),
            ("'\\x41'", Some(6)),
            ("'\\177'", Some(6)),
            ("'\\u{10FFFF}'", Some(12)),
            ("'\\u{10FFFFF}'", None),
            ("'a, 'b>", None),
            ("'outer: loop", None),
            ("'ab'", None),
            ("''", None),
            ("'\n'", None),
            ("'\\\n'", None),
            ("'\\x\n'", None),
            ("'\\", None),
            ("'", None),
            ("x'a'", None),
        ] {
            assert_eq!(char_literal_length(rest), expected, "{rest:?}");
        }
    }

    #[test]
    fn each_backtick_run_pairs_with_the_next_run_of_its_own_length() {
        let runs = backtick_runs("`a ``b `c`` d` ```");
        assert_eq!(runs, [(0, 1), (3, 2), (7, 1), (9, 2), (13, 1), (15, 3)]);
        assert_eq!(next_run_of_same_length(&runs), [Some(2), Some(3), Some(4), None, None, None]);
        assert_eq!(next_run_of_same_length(&[]), []);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fence_delimiters_require_a_long_clean_closing_run() {
        let open = Fence { delimiter: '`', length: 3 };

        assert_eq!(delimiter_run("```` trailing", '`'), 4);
        assert!(closes_fence("```   ", open));
        assert!(!closes_fence("``", open));
        assert!(!closes_fence("``` trailing", open));
    }

    #[test]
    fn invalid_word_offsets_and_parenthesized_lists_are_handled() {
        assert_eq!(next_word("text", 99), None);
        assert_eq!(next_word("  word", 0), Some((2, "word")));
        assert!(starts_a_list_item("1) item"));
    }

    #[test]
    fn the_private_scanner_entrypoint_handles_code_and_markdown_in_unit_tests() {
        let mut segments = Vec::new();

        scan(
            &Syntax::RUST,
            "/// documentation\n/** block documentation */\n/* ordinary comment */\nlet someName = \"text\";\n",
            &mut segments,
        );
        scan(
            &Syntax::MARKDOWN,
            "# Heading\n\n1) prose with `code` and [an unfinished link](destination\n",
            &mut segments,
        );

        assert_ne!(segments.len(), 0);
    }

    fn small_inputs(alphabet: &[char], maximum: usize) -> Vec<String> {
        let mut inputs = vec![String::new()];
        let mut layer = vec![String::new()];
        for _ in 0..maximum {
            layer = layer
                .iter()
                .flat_map(|prefix| alphabet.iter().map(move |character| format!("{prefix}{character}")))
                .collect();
            inputs.extend(layer.iter().cloned());
        }
        inputs
    }

    fn string_end_oracle(source: &str, start: usize, form: &StringSyntax) -> Option<(usize, usize)> {
        let mut characters = source.get(start..)?.char_indices();
        while let Some((relative, character)) = characters.next() {
            let offset = start + relative;
            if source[offset..].starts_with(form.close) {
                return Some((offset, offset + form.close.len()));
            }
            if character == '\n' && !form.multiline {
                return None;
            }
            if form.escape == Some(character) {
                let _ = characters.next();
            }
        }
        None
    }

    #[test]
    fn every_supported_string_form_matches_a_character_iterator_oracle() {
        let inputs = small_inputs(&['a', 'é', '\\', '\n', '"', '\'', '`', '#', '\0'], 4);
        for syntax in [
            Syntax::RUST,
            Syntax::C_LIKE,
            Syntax::PYTHON,
            Syntax::NIX,
            Syntax::GO,
            Syntax::JAVASCRIPT,
        ] {
            for form in syntax.strings {
                for tail in &inputs {
                    let source = format!("{}{tail}", form.open);
                    assert_eq!(
                        find_string_end(&source, form.open.len(), form),
                        string_end_oracle(&source, form.open.len(), form),
                        "{form:?}, {source:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nonescaping_single_line_strings_distinguish_newlines_from_ordinary_bytes() {
        let form = StringSyntax {
            open: "'",
            close: "'",
            escape: None,
            multiline: false,
            documentation: false,
        };
        for source in ["'x'", "'\0'", "'é'", "'x\n'", "'\0\n'", "'é\n'", "'\n'"] {
            assert_eq!(find_string_end(source, 1, &form), string_end_oracle(source, 1, &form));
        }
    }

    fn block_end_oracle(source: &str, nested: bool) -> (usize, usize) {
        let mut characters = source.char_indices().skip(2).peekable();
        let mut depth = 1;
        while let Some((offset, character)) = characters.next() {
            if character == '*' && characters.next_if(|&(_, next)| next == '/').is_some() {
                depth -= 1;
                if depth == 0 {
                    return (offset, offset + 2);
                }
            } else if nested && character == '/' && characters.next_if(|&(_, next)| next == '*').is_some() {
                depth += 1;
            }
        }
        (source.len(), source.len())
    }

    #[test]
    fn nested_and_flat_block_endings_match_a_delimiter_token_oracle() {
        for tail in small_inputs(&['/', '*', 'é', 'x'], 6) {
            let source = format!("/*{tail}");
            for nested in [false, true] {
                assert_eq!(
                    find_block_end(&source, 2, "/*", "*/", nested),
                    block_end_oracle(&source, nested),
                    "{source:?}, nested={nested}"
                );
            }
        }
    }

    fn block_end_by_stepping(source: &str, start: usize, open: &str, close: &str, nested: bool) -> (usize, usize) {
        let mut depth = 1;
        let mut at = start;
        while let Some(rest) = source.get(at..).filter(|rest| !rest.is_empty()) {
            if rest.starts_with(close) {
                depth -= 1;
                if depth == 0 {
                    return (at, at + close.len());
                }
                at += close.len();
            } else if nested && rest.starts_with(open) {
                depth += 1;
                at += open.len();
            } else {
                at += rest.chars().next().map_or(1, char::len_utf8);
            }
        }
        (source.len(), source.len())
    }

    #[test]
    fn every_block_delimiter_pair_matches_a_character_stepping_oracle() {
        for (open, close, alphabet) in [
            ("{-", "-}", &['{', '-', '}', 'é'][..]),
            ("<!--", "-->", &['<', '!', '-', '>', 'é'][..]),
            ("--[[", "]]", &['-', '[', ']', 'é'][..]),
        ] {
            for tail in small_inputs(alphabet, 5) {
                let source = format!("{open}{tail}");
                for nested in [false, true] {
                    assert_eq!(
                        find_block_end(&source, open.len(), open, close, nested),
                        block_end_by_stepping(&source, open.len(), open, close, nested),
                        "{source:?}, nested={nested}"
                    );
                }
            }
        }
    }

    #[test]
    fn appending_a_scan_never_refilters_the_existing_segments() {
        let source = "// ```\n// code\n// ```\n// tail";
        let mut segments = Vec::new();
        super::push_trimmed(source, 3, 6, SegmentKind::Comment, &mut segments);
        let existing = segments.clone();
        scan(&Syntax::RUST, source, &mut segments);
        assert_eq!(&segments[..1], existing.as_slice());
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1].text(source), Some("tail"));
    }

    #[test]
    fn next_word_recognizes_unicode_and_underscore_starts_but_not_digits_or_punctuation() {
        for (source, expected) in [
            (" _name!", Some((1, "_name"))),
            (" _1;", Some((1, "_1"))),
            (" élan,", Some((1, "élan"))),
            (" 2name", None),
            (" !name", None),
            (" \0name", None),
            ("  ", None),
        ] {
            assert_eq!(next_word(source, 0), expected, "{source:?}");
        }
    }
}
