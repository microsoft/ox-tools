// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Reading the prose out of a commit message.
//!
//! A commit message is the one piece of writing in a repository that no linter ever sees, and it
//! outlives the code it describes: the comment beside a function is rewritten with the function,
//! and the message explaining why it was written that way is read years later by somebody with
//! nothing else to go on.
//!
//! What is checked is the message a person wrote. What is not is everything git puts in the file
//! around it — the instructions, the status summary, the diff a verbose commit appends below the
//! scissors, and the trailers, which are machine-readable fields holding names and identifiers
//! rather than sentences.

use core::iter;
use core::ops::Range;

/// The line git uses to say that nothing below it is part of the message.
///
/// Matched by its recognizable middle rather than by its exact width, which has changed between
/// versions and is translated in some of them.
const SCISSORS: &str = ">8";

/// The message with everything git added to the file blanked out.
///
/// The result is the same length as the input, with every ignored byte replaced by a space and
/// every newline kept, so that a finding's offset still points at the same character of the same
/// line of the file the hook was handed. Rewriting the message down to its prose would be simpler
/// and would report every finding at the wrong place.
#[must_use]
pub(crate) fn body(message: &str) -> String {
    let ignored = ignored(message);
    let mut body = String::with_capacity(message.len());

    for (offset, character) in message.char_indices() {
        if character == '\n' || !ignored.iter().any(|range| range.contains(&offset)) {
            body.push(character);
        } else {
            // A space per byte rather than per character, so that the offsets of everything after
            // a blanked non-ASCII word are unchanged.
            body.extend(iter::repeat_n(' ', character.len_utf8()));
        }
    }

    body
}

/// The stretches of the message that are not the message.
fn ignored(message: &str) -> Vec<Range<usize>> {
    let mut ignored = Vec::new();
    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut offset = 0;

    for line in message.split_inclusive('\n') {
        let text = line.trim_end_matches(
            // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "trim_end_matches(['\\n','\\r']) is a set-membership pattern; reversing the array to ['\\r','\\n'] changes neither membership nor trimming.")]
            ['\n', '\r'],
        );

        // Everything from the scissors down is git's, whatever it looks like: the comment telling
        // the author not to edit it, and then the diff a verbose commit appends.
        if text.starts_with('#') && text.contains(SCISSORS) {
            // #[gamma::skip(range.exclusive_to_inclusive, tag = "equivalent", reason = "The range is only queried with contains(&offset) for char offsets of message, all below message.len(), so including message.len() itself changes no membership.")]
            // #[gamma::skip(expr.increment, tag = "equivalent", reason = "The range is only queried with contains(&offset) for char offsets of message, all below message.len(), so extending the end past message.len() changes no membership.")]
            ignored.push(offset..message.len());

            return ignored;
        }

        if text.starts_with('#') {
            ignored.push(offset..offset + text.len());
        } else {
            lines.push((offset, text));
        }

        offset += line.len();
    }

    ignored.extend(trailers(&lines));

    ignored
}

/// The final block of the message, if it is a block of trailers.
///
/// `Signed-off-by: A Name <a@example.com>` is a field rather than a sentence, and the names and
/// host names in one are not words any dictionary should be asked about. Only the last block is
/// considered, and only if every line in it is a trailer, which is git's own rule: a paragraph of
/// prose that happens to begin `Note: ` is prose.
fn trailers(lines: &[(usize, &str)]) -> Vec<Range<usize>> {
    let last = lines.iter().rposition(|&(_offset, text)| !text.trim().is_empty());

    let Some(last) = last else {
        return Vec::new();
    };

    let first = lines[..=last]
        .iter()
        .rposition(|&(_offset, text)| text.trim().is_empty())
        .map_or(0, |blank| blank + 1);

    // A message that is nothing but trailers has no subject line, which no commit has: what looks
    // like a block of trailers is the whole message, and blanking it would check nothing at all.
    if first == 0 {
        return Vec::new();
    }

    if !lines[first..=last].iter().all(|&(_offset, text)| is_trailer(text)) {
        return Vec::new();
    }

    lines[first..=last]
        .iter()
        .map(|&(offset, text)| offset..offset + text.len())
        .collect()
}

/// Whether a line is a trailer: a token, a colon, and a value.
///
/// The token may hold letters and hyphens and nothing else, which is what keeps `Fixes: #12` a
/// trailer and `Note: this took two days` prose only by the company it keeps.
fn is_trailer(line: &str) -> bool {
    // A continuation line, which belongs to the trailer above it.
    if line.starts_with(' ') || line.starts_with('\t') {
        return true;
    }

    let Some((token, _value)) = line.split_once(':') else {
        return false;
    };

    !token.is_empty() && token.chars().all(|character| character.is_ascii_alphanumeric() || character == '-')
}

#[cfg(test)]
mod tests {
    use super::{body, is_trailer};

    #[test]
    fn regression_trailer_ranges_preserve_line_endings_and_body_bytes() {
        let message = "Subject\r\n\r\nBodyx\0\r\n\r\nSigned-off-by: A\r\n\tcontinued\r\n";
        assert_eq!(
            body(message),
            format!("Subject\r\n\r\nBodyx\0\r\n\r\n{}\r\n{}\r\n", " ".repeat(16), " ".repeat(10))
        );
        assert_eq!(body("Subject\n\nFixes: x"), "Subject\n\n        ");
        assert_eq!(body("Fixes: x"), "Fixes: x");
        assert_eq!(
            body("Fix: subject\nSigned-off-by: Author\n"),
            "Fix: subject\nSigned-off-by: Author\n"
        );
        assert_eq!(body("# comment\r\nBody\r\n"), "         \r\nBody\r\n");
        assert!(is_trailer("\tcontinuation"));
        assert!(!is_trailer("prose\t"));
        assert!(!is_trailer("xordinary prose"));
        assert!(!is_trailer("\0ordinary prose"));
    }

    /// The message with the blanked stretches shown as the words that survived, which is what the
    /// checker will be asked about.
    fn checked(message: &str) -> String {
        body(message).split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn the_message_a_person_wrote_is_what_is_checked() {
        let message = "Add the thing\n\nBecause the other thing needed it.\n";

        assert_eq!(checked(message), "Add the thing Because the other thing needed it.");
    }

    #[test]
    fn git_s_own_comment_lines_are_not_prose() {
        let message = "Add the thing\n\n# Please enter the commit message for your changes.\n# On branch main\nBody.\n";

        assert_eq!(checked(message), "Add the thing Body.");
    }

    #[test]
    fn everything_below_the_scissors_belongs_to_git() {
        let message = "Add the thing\n\n\
             # ------------------------ >8 ------------------------\n\
             # Do not modify or remove the line above.\n\
             diff --git a/src/main.rs b/src/main.rs\n\
             +    // teh quick fox\n";

        assert_eq!(checked(message), "Add the thing");
    }

    #[test]
    fn only_a_comment_line_is_the_scissors_and_it_blanks_to_the_very_last_byte() {
        let prose = "Retry >8 times\n\nBody.\n";
        assert_eq!(body(prose), prose);

        let message = "Add\n# >8\nteh";
        assert_eq!(body(message), "Add\n    \n   ");
    }

    #[test]
    fn a_final_block_of_trailers_is_fields_rather_than_sentences() {
        let message = "Add the thing\n\nBody.\n\nSigned-off-by: A Nmae <a@example.com>\nCo-authored-by: B <b@example.com>\n";

        assert_eq!(checked(message), "Add the thing Body.");
    }

    #[test]
    fn a_paragraph_that_merely_begins_with_a_word_and_a_colon_is_prose() {
        let message = "Add the thing\n\nNote: this took two days.\nIt was worth it.\n";

        assert_eq!(checked(message), "Add the thing Note: this took two days. It was worth it.");
    }

    #[test]
    fn a_trailer_block_is_only_the_last_one() {
        let message = "Add the thing\n\nSigned-off-by: A <a@example.com>\n\nThe body comes after.\n";

        assert_eq!(
            checked(message),
            "Add the thing Signed-off-by: A <a@example.com> The body comes after."
        );
    }

    #[test]
    fn a_message_that_is_nothing_but_trailers_is_still_checked() {
        let message = "Fix: the thing\n";

        assert_eq!(checked(message), "Fix: the thing");
    }

    #[test]
    fn an_empty_message_produces_an_empty_body() {
        assert_eq!(body(""), "");
        assert_eq!(body("\n\n"), "\n\n");
        assert_eq!(body("# only a comment\n"), "                \n");
    }

    #[test]
    fn every_offset_survives_the_blanking() {
        let message = "Add the thing\n# comment with an é in it\nBody.\n";
        let blanked = body(message);

        assert_eq!(blanked.len(), message.len(), "offsets must still point at the same bytes");
        assert_eq!(blanked.find("Body."), message.find("Body."));
    }

    #[test]
    fn a_trailer_is_a_token_a_colon_and_a_value() {
        assert!(is_trailer("Signed-off-by: A <a@example.com>"));
        assert!(is_trailer("Fixes: #12"));
        assert!(is_trailer("  continued on the next line"));
        assert!(!is_trailer("This is a sentence."));
        assert!(!is_trailer("Not a token: because of the spaces"));
        assert!(!is_trailer(": no token at all"));
    }
}
