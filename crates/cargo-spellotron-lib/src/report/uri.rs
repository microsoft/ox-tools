// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Turning the absolute paths a run carries into the repository-relative ones a report wants.

use core::fmt::Write as _;

use camino::Utf8Path;

use crate::path;
use crate::profile::relative_to;

/// The characters that may stand for themselves in a URI path, per RFC 3986.
const fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/')
}

/// `path` expressed relative to `root`, as a URI.
///
/// A file inside the repository becomes a relative reference, which is what a code scanning
/// service needs in order to line the finding up against the tree it has. A file outside the
/// repository — one named explicitly on the command line, from another checkout — has no relative
/// form, so it keeps its absolute path as a `file:` URI. That is still a legal artifact location
/// and still means something to a local viewer; GitHub will drop the result, which is the right
/// outcome, because a finding in a file the pull request does not contain has nowhere to appear.
#[must_use]
pub(crate) fn for_path(root: &Utf8Path, path: &Utf8Path) -> String {
    let relative = relative_to(root, path);

    // Windows spells a path with backslashes and a URI never does, so the separator is normalized
    // before anything is encoded rather than left to produce `%5C` on one platform only.
    let text = path::portable(&relative);
    let encoded = encode(&text);

    if relative.has_root() {
        format!("file:///{}", encoded.trim_start_matches('/'))
    } else {
        encoded
    }
}

/// Percent-encodes everything in `text` that a URI path may not carry literally.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());

    for byte in text.bytes() {
        if is_unreserved(byte) {
            out.push(char::from(byte));
        } else {
            let _ignored = write!(out, "%{byte:02X}");
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use camino::Utf8Path;

    use super::{encode, for_path};

    #[test]
    fn a_file_inside_the_repository_is_named_relative_to_it() {
        let uri = for_path(Utf8Path::new("/work/app"), Utf8Path::new("/work/app/src/main.rs"));

        assert_eq!(uri, "src/main.rs");
    }

    #[test]
    fn a_file_outside_the_repository_keeps_its_absolute_path_as_a_file_uri() {
        // There is no relative form to give, and a bare absolute path is not a legal relative
        // reference, so it is spelled as the absolute URI it is.
        let uri = for_path(Utf8Path::new("/work/app"), Utf8Path::new("/elsewhere/notes.md"));

        assert_eq!(uri, "file:///elsewhere/notes.md");
    }

    #[test]
    fn a_space_in_a_path_is_encoded_rather_than_written_literally() {
        let uri = for_path(Utf8Path::new("/work/app"), Utf8Path::new("/work/app/my docs/read me.md"));

        assert_eq!(uri, "my%20docs/read%20me.md");
    }

    #[test]
    fn separators_survive_encoding_and_everything_else_does_not() {
        assert_eq!(encode("a/b"), "a/b");
        assert_eq!(encode("a?b#c"), "a%3Fb%23c");
        assert_eq!(encode("caf\u{e9}.md"), "caf%C3%A9.md");
    }

    #[test]
    fn unreserved_characters_are_left_alone() {
        assert_eq!(encode("A-z0.9_~/x"), "A-z0.9_~/x");
    }
}
