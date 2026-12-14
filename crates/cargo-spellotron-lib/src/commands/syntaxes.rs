// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use camino::Utf8PathBuf;
use cargo_spellotron_engine::Language;
use clap::Args;

use crate::commands::Outcome;
use crate::host::Host;
use crate::{Error, IoOperation};

/// What `spellotron syntaxes` was asked to do.
#[derive(Debug, Args)]
pub(crate) struct SyntaxesArgs;

/// Lists the syntaxes whose comments and literals can be extracted.
///
/// Worth having as a command rather than only in the documentation: the answer to "will this tool
/// check my project?" should come from the tool that is installed, not from a web page describing
/// some other version of it.
///
/// # Errors
///
/// Fails only if the host's output stream does.
pub(crate) fn run(host: &mut dyn Host, _args: &SyntaxesArgs) -> Result<Outcome, Error> {
    let mut entries: Vec<(&'static str, &'static [&'static str])> = Language::ALL
        .iter()
        .map(|(language, extensions)| (language.name(), *extensions))
        .collect();
    entries.sort_unstable_by_key(|(name, _)| *name);
    let syntax_width = entries
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(
            // #[gamma::skip(expr.decrement, expr.increment, literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "Language::ALL is a non-empty constant table, so max() always yields Some and the fallback is never read.")]
            "Syntax".len(),
        )
        .max(
            // #[gamma::skip(expr.decrement, expr.increment, literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "The longest syntax name (`javascript`, `typescript`, `dockerfile`) is ten bytes, so a header floor of at most seven bytes never binds.")]
            "Syntax".len(),
        );

    writeln!(host.out(), "{:<syntax_width$} | File Extension(s)", "Syntax").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;
    writeln!(host.out(), "{:-<syntax_width$}-+------------------", "").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;

    for (name, extensions) in entries {
        writeln!(host.out(), "{name:<syntax_width$} | {}", extensions.join(", ")).map_err(|source| Error::Io {
            operation: IoOperation::Output,
            path: Utf8PathBuf::from("<output>"),
            source,
        })?;
    }

    Ok(Outcome::Success)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use cargo_spellotron_engine::Language;
    use clap::Parser as _;

    use crate::Error;
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::host::{BrokenHost, BufferHost};

    fn command(args: &[&str]) -> BufferHost {
        let mut all = vec!["spellotron"];
        all.extend_from_slice(args);

        let cli = Cli::try_parse_from(&all).expect("the arguments parse");
        let mut host = BufferHost::new();

        assert_eq!(dispatch(&mut host, cli).expect("listing cannot fail"), Outcome::Success);

        host
    }

    #[test]
    fn every_syntax_the_tool_knows_is_listed() {
        // The list is generated from the same table the extractor uses, so a syntax added to one
        // and not the other is impossible rather than merely unlikely.
        let host = command(&["syntaxes"]);

        let listed = host.output().lines().skip(2).count();

        assert_eq!(listed, Language::ALL.len());
    }

    #[test]
    fn the_list_is_sorted_so_a_person_can_scan_it() {
        let host = command(&["syntaxes"]);

        let listed: Vec<&str> = host.output().lines().skip(2).collect();
        let mut sorted = listed.clone();
        sorted.sort_unstable();

        assert_eq!(listed, sorted);
    }

    #[test]
    fn output_has_an_aligned_header_and_extensions() {
        // "Will it check my `.mjs` files?" is the actual question people have.
        let host = command(&["syntaxes"]);
        let lines: Vec<&str> = host.output().lines().collect();
        let separators: Vec<usize> = lines
            .iter()
            .skip(2)
            .map(|line| line.find('|').expect("a column separator"))
            .collect();

        assert!(lines[0].starts_with("Syntax"));
        assert!(lines[0].ends_with("| File Extension(s)"));
        assert_eq!(lines[1].find('+'), lines[0].find('|'));
        assert!(lines[1].chars().all(|character| matches!(character, '-' | '+')));
        assert!(separators.iter().all(|position| Some(*position) == lines[0].find('|')));
        assert!(
            lines.iter().any(|line| {
                let Some((syntax, extensions)) = line.split_once('|') else {
                    return false;
                };
                syntax.trim() == "rust" && extensions.trim() == "rs"
            }),
            "{}",
            host.output()
        );
    }

    #[test]
    fn extensions_option_is_not_accepted() {
        let _ = Cli::try_parse_from(["spellotron", "syntaxes", "--extensions"]).unwrap_err();
    }

    #[test]
    fn a_list_that_cannot_be_written_is_an_error_naming_the_output_stream() {
        // `spellotron syntaxes | head` closes the pipe part way through a long list.
        let cli = Cli::try_parse_from(["spellotron", "syntaxes"]).expect("the arguments parse");
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli).expect_err("a closed output stream is a failure");

        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }

    #[test]
    fn a_stream_that_closes_after_any_line_is_an_error_naming_the_output_stream() {
        let listing = command(&["syntaxes"]);
        let lines: Vec<&str> = listing.output().lines().collect();
        let header = lines[0].len() + 1;
        let rule = lines[1].len() + 1;

        for budget in [header, header + rule] {
            let mut host = BrokenHost::after(budget);

            let error = super::run(&mut host, &super::SyntaxesArgs).expect_err("the stream closes before the listing ends");

            assert!(
                matches!(&error, Error::Io { path, source, .. }
                    if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
                "budget {budget}: {error:?}"
            );
        }
    }
}
