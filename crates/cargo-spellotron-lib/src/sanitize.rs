// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Makes repository-controlled text inert before it is written for a person or GitHub Actions.
//!
//! This module is the single presentation boundary for all human-facing and workflow-log output.
//! Structured and machine-readable output (JSON, SARIF, `JUnit`) is not affected; only paths,
//! configuration values, parser errors, cache warnings, listings, dictionary reports, interactive
//! prompts, and startup messages pass through it.
//!
//! The sanitizer replaces C0 controls (including NUL, newline, carriage return, and tab), DEL, C1
//! controls, LRM/RLM/ALM, and all bidirectional embedding, override, and isolate controls with
//! visible Unicode escapes. This prevents terminal injection and GitHub Actions workflow-command
//! forgery (`::warning`, `::error`, `::set-output`, etc.) from attacker-controlled repository
//! text.

use core::fmt::Write as _;

/// Replaces terminal and workflow-log control characters with visible Unicode escapes.
///
/// Every C0 control (`U+0000..U+001F`) including NUL, tab, newline, and carriage return, DEL
/// (`U+007F`), every C1 control (`U+0080..U+009F`), and every bidirectional formatting control
/// (LRM, RLM, ALM, and `U+202A..U+202E` / `U+2066..U+2069`) becomes `\u{XXXX}`. This makes the text
/// safe for terminal display and GitHub Actions log output without altering filesystem identities
/// or machine-readable formats.
///
/// When `keep_tabs` is true, horizontal tabs are passed through unchanged. This is used by the
/// text reporter for source snippets where tab alignment matters.
pub(crate) fn present(value: &str, keep_tabs: bool) -> String {
    let mut sanitized = String::with_capacity(value.len());

    for character in value.chars() {
        if keep_tabs && character == '\t' {
            sanitized.push(character);
        } else if is_control(character) || is_bidi(character) {
            write!(sanitized, "\\u{{{:04X}}}", u32::from(character)).expect("writing to a String cannot fail");
        } else {
            sanitized.push(character);
        }
    }

    sanitized
}

/// A writer that sanitizes all text written through it.
///
/// This wraps any `io::Write` and replaces control characters in every write with visible Unicode
/// escapes. Since the tool only writes valid UTF-8, non-UTF-8 bytes are rejected.
#[cfg(test)]
pub(crate) struct SanitizingWriter<'a> {
    inner: &'a mut dyn std::io::Write,
}

#[cfg(test)]
impl<'a> SanitizingWriter<'a> {
    pub(crate) fn new(inner: &'a mut dyn std::io::Write) -> Self {
        Self { inner }
    }
}

#[cfg(test)]
impl std::io::Write for SanitizingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = core::str::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let sanitized = present(text, false);
        self.inner.write_all(sanitized.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

const fn is_control(character: char) -> bool {
    matches!(character, '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}')
}

const fn is_bidi(character: char) -> bool {
    matches!(
        character,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::{SanitizingWriter, present};

    #[test]
    fn c0_controls_are_escaped() {
        assert_eq!(present("\0", false), "\\u{0000}");
        assert_eq!(present("\n", false), "\\u{000A}");
        assert_eq!(present("\r", false), "\\u{000D}");
        assert_eq!(present("\t", false), "\\u{0009}");
        assert_eq!(present("\x1B", false), "\\u{001B}");
    }

    #[test]
    fn tabs_are_kept_when_requested() {
        assert_eq!(present("\t", true), "\t");
        assert_eq!(present("\t\n", true), "\t\\u{000A}");
    }

    #[test]
    fn del_and_c1_controls_are_escaped() {
        assert_eq!(present("\x7F", false), "\\u{007F}");
        assert_eq!(present("\u{009B}", false), "\\u{009B}");
    }

    #[test]
    fn bidi_controls_are_escaped() {
        assert_eq!(present("\u{061C}", false), "\\u{061C}");
        assert_eq!(present("\u{200E}", false), "\\u{200E}");
        assert_eq!(present("\u{200F}", false), "\\u{200F}");
        assert_eq!(present("\u{202A}", false), "\\u{202A}");
        assert_eq!(present("\u{202E}", false), "\\u{202E}");
        assert_eq!(present("\u{2066}", false), "\\u{2066}");
        assert_eq!(present("\u{2069}", false), "\\u{2069}");
    }

    #[test]
    fn ordinary_text_passes_through() {
        assert_eq!(present("hello world", false), "hello world");
        assert_eq!(present("src/main.rs", false), "src/main.rs");
        assert_eq!(present("café résumé naïve", false), "café résumé naïve");
    }

    #[test]
    fn workflow_command_injection_is_prevented() {
        // A newline followed by `::` at the start would forge a workflow command.
        let attack = "harmless\n::error file=pwned::injected annotation";
        let sanitized = present(attack, false);
        assert!(!sanitized.contains('\n'), "newlines must be escaped: {sanitized}");
        assert!(!sanitized.starts_with("::"), "must not start with '::': {sanitized}");
    }

    #[test]
    fn control_bearing_path_is_sanitized() {
        let path = "repo/\x1B[31mevil\x1B[0m/file.rs";
        let sanitized = present(path, false);
        assert!(!sanitized.contains('\x1B'), "escape sequences must be sanitized: {sanitized}");
        assert!(sanitized.contains("evil"), "the filename must survive: {sanitized}");
    }

    #[test]
    fn control_bearing_config_value_is_sanitized() {
        let value = "en_\u{202E}SU";
        let sanitized = present(value, false);
        assert!(!sanitized.contains('\u{202E}'), "RTL override must be escaped: {sanitized}");
        assert!(sanitized.contains("en_"), "the value prefix must survive: {sanitized}");
    }

    #[test]
    fn sanitizing_writer_escapes_controls() {
        let mut buf = Vec::new();
        {
            let mut writer = SanitizingWriter::new(&mut buf);
            write!(writer, "path: evil\x1B[31m.rs").unwrap();
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(!output.contains('\x1B'), "escape must be sanitized in writer output: {output}");
        assert!(output.contains("evil"), "filename must survive: {output}");
    }

    #[test]
    fn sanitizing_writer_prevents_workflow_injection() {
        let mut buf = Vec::new();
        {
            let mut writer = SanitizingWriter::new(&mut buf);
            writeln!(writer, "warning: bad\n::error file=pwned::injected").unwrap();
        }
        let output = String::from_utf8(buf).unwrap();
        // The output should have exactly one newline (the one from writeln!), and no raw `\n`
        // from the attacker string.
        let lines: Vec<&str> = output.lines().collect();
        for line in &lines {
            assert!(
                !line.starts_with("::"),
                "no attacker-originated line should start with '::': {line}"
            );
        }
    }
}
