// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io;

use camino::Utf8PathBuf;
use clap::Args;

use crate::baseline::{self, Recorder};
use crate::commands::layers::working_directory;
use crate::commands::selection::SelectionArgs;
use crate::commands::{CommonArgs, Outcome, layers_for};
use crate::config::Source;
use crate::host::Host;
use crate::persist::Persistence;
use crate::profile::Layered;
use crate::{Error, IoOperation, diff, discover, run};

/// What `spellotron baseline` was asked to do.
#[derive(Debug, Args, Clone)]
pub(crate) struct BaselineArgs {
    #[command(flatten)]
    selection: SelectionArgs,

    /// Where to write the baseline. Defaults to `spellotron-baseline.txt` in the project root.
    #[arg(long, value_name = "FILE")]
    output: Option<Utf8PathBuf>,

    /// Write the baseline to standard output instead of to a file.
    #[arg(long, conflicts_with = "output")]
    stdout: bool,

    /// How many files to check at once (0..=64). Zero uses one thread per available core.
    #[arg(long, value_name = "N", default_value_t = 0, value_parser = crate::commands::selection::jobs)]
    jobs: usize,
}

/// Freezes today's findings so that only new ones fail.
///
/// The file is rewritten from scratch rather than merged into, which is what makes the command
/// safe to re-run: a baseline is derived from the tree, so the only correct contents are whatever
/// a check of the tree says right now. Merging would let an entry outlive the finding it froze,
/// and the whole value of the file is that its length falls as the project is cleaned up.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved, the dictionary cannot be found, a path named on
/// the command line does not exist, part of the tree could not be read or checked, or the baseline
/// cannot be written.
pub(crate) fn run(host: &mut dyn Host, args: &BaselineArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    let (root, mut layers) = layers_for(common)?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Only a working directory the operating system cannot report, or one whose name is not UTF-8, makes this fail; tests cannot produce either without changing the process working directory.")]
    let working = working_directory()?;
    layers.push(Source::CommandLine, args.selection.overrides(&root));

    let profile = Layered::new(&layers, root.clone())?;
    let config = profile.base()?;

    let paths = args.selection.roots(&root, &working)?;
    let discovered = profile.prime_during(|| {
        let filter = discover::Filter::new(&config)?;
        discover::collect(host, &paths, &root, &config, &filter)
    })?;
    let unread = discovered.incompleteness();
    let mut files = discovered.files;

    // Including the file about to be overwritten would freeze the previous version's own header.
    let mut excluded = vec![root.join(baseline::FILE_NAME)];
    excluded.extend(args.output.clone());
    baseline::exclude(&mut files, &excluded);

    let mut selected_diff = args.selection.diff()?;
    if let Some(selected_diff) = &mut selected_diff {
        selected_diff.resolve(&root, &files)?;
        diff::restrict(&mut files, selected_diff);
    }
    let filters = run::Filters {
        baseline: None,
        diff: selected_diff.as_ref(),
        vocabulary: None,
        fuse_variants: run::reports_variants(&profile, &files),
    };

    // The findings are recorded through a reporter rather than gathered by a second walk of the
    // tree, so that a baseline can only ever describe what a check would have said.
    let mut recorder = Recorder::new(root.clone());

    // No baseline is applied while one is being written. Withdrawing findings from the run that
    // decides what to freeze would make the file shrink a little on every invocation.
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "The Recorder reporter never fails, so execute returns Err only when writing a findings-cache warning to the error stream; those warnings need the per-thread cache directory's entries to be unreadable or unwritable, which this command's tests cannot reach.")]
    let _summary = run::execute(host, &mut recorder, &profile, &files, args.jobs, &filters).map_err(io_error)?;

    // A file or directory that could not be read has no findings and would be frozen as clean, and
    // the partial result would replace a baseline that covered it. Nothing is written instead.
    for failure in recorder.failures() {
        writeln!(host.err(), "warning: not baselined, could not be checked: {failure}").map_err(io_error)?;
    }
    let failed = match recorder.failures().len() {
        0 => None,
        1 => Some(String::from("1 file could not be checked")),
        failed => Some(format!("{failed} files could not be checked")),
    };
    let problems: Vec<String> = failed.into_iter().chain(unread).collect();
    if !problems.is_empty() {
        return Err(Error::Setting {
            key: String::from("baseline"),
            detail: format!(
                "{}, so no baseline was written and any existing one is unchanged; make the paths named in the \
                 warnings above readable, or exclude them with `--exclude` or `[files] exclude`, then run it again",
                problems.join(" and ")
            ),
        });
    }

    let text = recorder.render();

    if args.stdout {
        write!(host.out(), "{text}").map_err(io_error)?;

        return Ok(Outcome::Success);
    }

    let path = args.output.clone().unwrap_or_else(|| root.join(baseline::FILE_NAME));

    Persistence::for_host(host)
        .replace(&path, text.as_bytes())
        .map_err(|source| Error::Io {
            operation: IoOperation::Replace,
            path: path.clone(),
            source,
        })?;

    writeln!(
        host.out(),
        "wrote {} with {} finding{}",
        path,
        recorder.len(),
        if recorder.len() == 1 { "" } else { "s" }
    )
    .map_err(io_error)?;

    Ok(Outcome::Success)
}

/// A failure of the output stream, named as one.
fn io_error(source: io::Error) -> Error {
    Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use camino::{Utf8Path, Utf8PathBuf};
    use clap::Parser as _;
    use tempfile::TempDir;

    use crate::baseline::FILE_NAME;
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::host::{BrokenHost, BufferHost};

    /// A project with one misspelling in it.
    fn project() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), "SET UTF-8\n").expect("written");
        fs::write(root.join("en_US.dic"), "2\nworld\nhello\n").expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");
        fs::write(root.join("lib.rs"), "// hello wrold\n").expect("written");

        (guard, root)
    }

    fn cli(root: &Utf8Path, args: &[&str]) -> Cli {
        let mut all = vec!["spellotron", "--directory", root.as_str(), "--no-user-config"];
        all.extend_from_slice(args);

        Cli::try_parse_from(all).expect("the arguments parse")
    }

    fn run(root: &Utf8Path, args: &[&str]) -> (Outcome, String, String) {
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli(root, args)).expect("the command runs");

        (outcome, host.output().to_owned(), host.errors().to_owned())
    }

    #[test]
    fn a_baseline_withdraws_the_findings_it_froze() {
        let (_guard, root) = project();

        let (outcome, _out, _err) = run(&root, &["check"]);
        assert_eq!(outcome, Outcome::Findings, "the misspelling is there to start with");

        let (outcome, out, _err) = run(&root, &["baseline"]);
        assert_eq!(outcome, Outcome::Success);
        assert!(out.contains("with 1 finding"), "{out}");
        assert!(root.join(FILE_NAME).is_file(), "the default location is used");

        let (outcome, out, _err) = run(&root, &["check"]);
        assert_eq!(outcome, Outcome::Success, "the frozen finding is withdrawn: {out}");
    }

    #[test]
    fn baseline_and_check_share_variant_selection() {
        let (_guard, root) = project();
        fs::write(root.join("en_US.dic"), "4\nworld\nhello\ncolor\ncolour\n").expect("dictionary");
        fs::write(root.join("lib.rs"), "// color color color colour\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[options]\nreport-english-variants = true\n",
        )
        .expect("written");
        let (_outcome, out, _err) = run(&root, &["baseline"]);
        assert!(out.contains("with 1 finding"), "{out}");
        let (outcome, out, _err) = run(&root, &["check"]);
        assert_eq!(outcome, Outcome::Success, "{out}");
    }

    #[test]
    fn baseline_honors_diff_selection() {
        let (_guard, root) = project();
        fs::write(root.join("lib.rs"), "// hello wrold\n// helo world\n").expect("changed");
        let patch = root.join("change.patch");
        fs::write(
            &patch,
            "diff --git a/lib.rs b/lib.rs\n--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-// hello world\n+// hello wrold\n",
        )
        .expect("patch");

        let (_outcome, _out, _err) = run(&root, &["baseline", "--in-diff", patch.as_str()]);
        let baseline = fs::read_to_string(root.join(FILE_NAME)).expect("baseline");

        assert!(baseline.contains("wrold"), "{baseline}");
        assert!(!baseline.contains("helo"), "{baseline}");
        let (outcome, out, _err) = run(&root, &["check", "--in-diff", patch.as_str()]);
        assert_eq!(outcome, Outcome::Success, "{out}");
    }

    #[test]
    fn an_unrelated_diff_is_an_error_rather_than_an_empty_baseline() {
        let (_guard, root) = project();
        let patch = root.join("unrelated.patch");
        fs::write(&patch, "--- a/other.rs\n+++ b/other.rs\n@@ -1 +1 @@\n-old\n+new\n").expect("patch");
        let mut host = BufferHost::new();

        let error = dispatch(&mut host, cli(&root, &["baseline", "--in-diff", patch.as_str()]))
            .expect_err("an unrelated selection cannot erase the baseline");

        assert!(error.to_string().contains("selected project file"), "{error}");
        assert!(!root.join(FILE_NAME).exists());
    }

    #[test]
    fn a_baseline_does_not_hide_a_new_finding() {
        let (_guard, root) = project();

        let _ignored = run(&root, &["baseline"]);
        fs::write(root.join("other.rs"), "// helo world\n").expect("written");

        let (outcome, out, _err) = run(&root, &["check"]);

        assert_eq!(outcome, Outcome::Findings, "{out}");
        assert!(out.contains("helo"), "{out}");
        assert!(!out.contains("wrold"), "the frozen one stays frozen: {out}");
    }

    #[test]
    fn the_baseline_can_be_ignored_for_one_run() {
        let (_guard, root) = project();

        let _ignored = run(&root, &["baseline"]);
        let (outcome, out, _err) = run(&root, &["check", "--no-baseline"]);

        assert_eq!(outcome, Outcome::Findings, "{out}");
        assert!(out.contains("wrold"), "{out}");
    }

    #[test]
    fn an_entry_nobody_needs_any_more_is_pointed_out() {
        let (_guard, root) = project();

        let _ignored = run(&root, &["baseline"]);
        fs::write(root.join("lib.rs"), "// hello world\n").expect("written");

        let (outcome, _out, err) = run(&root, &["check"]);

        assert_eq!(outcome, Outcome::Success, "a fixed misspelling is not a failure");
        assert!(err.contains("1 finding this run did not produce"), "{err}");
        assert!(err.contains("`wrold` in lib.rs"), "{err}");

        // And re-running the command drops it, which is what stops the file growing forever.
        let _ignored = run(&root, &["baseline"]);
        let (_outcome, _out, err) = run(&root, &["check"]);

        assert!(err.is_empty(), "{err}");
    }

    #[test]
    fn many_obsolete_entries_are_summarized_rather_than_listed() {
        let (_guard, root) = project();

        // Distinct words with no digits in them, which the checker would skip.
        let words: Vec<String> = (b'a'..=b'l').map(|letter| format!("// wrold{}\n", char::from(letter))).collect();

        for (index, text) in words.iter().enumerate() {
            fs::write(root.join(format!("f{index}.rs")), text).expect("written");
        }

        let _ignored = run(&root, &["baseline"]);

        for index in 0..words.len() {
            fs::write(root.join(format!("f{index}.rs")), "// hello world\n").expect("written");
        }

        fs::write(root.join("lib.rs"), "// hello world\n").expect("written");

        let (_outcome, _out, err) = run(&root, &["check"]);

        assert!(err.contains("13 findings this run did not produce"), "{err}");
        assert!(err.contains("... and 3 more"), "{err}");
    }

    #[test]
    fn a_baseline_can_be_written_somewhere_else_and_read_from_there() {
        let (_guard, root) = project();
        let elsewhere = root.join("ci").join("frozen.txt");

        fs::create_dir(root.join("ci")).expect("created");

        let (outcome, _out, _err) = run(&root, &["baseline", "--output", elsewhere.as_str()]);
        assert_eq!(outcome, Outcome::Success);
        assert!(!root.join(FILE_NAME).exists(), "the default file is not written too");

        let (outcome, _out, _err) = run(&root, &["check", "--baseline", elsewhere.as_str()]);
        assert_eq!(outcome, Outcome::Success);
    }

    #[test]
    fn a_baseline_that_was_asked_for_and_is_not_there_is_a_failure() {
        let (_guard, root) = project();
        let mut host = BufferHost::new();

        // The default location being empty is ordinary; a path typed on the command line is not.
        let error = dispatch(&mut host, cli(&root, &["check", "--baseline", "nowhere.txt"])).expect_err("named and missing");

        assert!(error.to_string().contains("nowhere.txt"), "{error}");
    }

    #[test]
    fn a_baseline_that_cannot_be_understood_is_refused() {
        let (_guard, root) = project();
        fs::write(root.join(FILE_NAME), "this is not an entry\n").expect("written");

        let mut host = BufferHost::new();
        let error = dispatch(&mut host, cli(&root, &["check"])).expect_err("nonsense is not a baseline");

        assert!(error.to_string().contains("line 1"), "{error}");
    }

    #[test]
    fn fix_leaves_the_baseline_file_alone() {
        // Every entry in a baseline is a misspelling recorded on purpose. Correcting them would
        // leave a file that matches nothing and withdraws nothing.
        let (_guard, root) = project();

        let _ignored = run(&root, &["baseline"]);
        let before = fs::read_to_string(root.join(FILE_NAME)).expect("readable");

        let _ignored = run(&root, &["fix"]);

        assert_eq!(fs::read_to_string(root.join(FILE_NAME)).expect("readable"), before);
        assert_eq!(fs::read_to_string(root.join("lib.rs")).expect("readable"), "// hello world\n");
    }

    #[test]
    fn a_note_nobody_can_read_does_not_bring_the_run_down_silently() {
        let (_guard, root) = project();

        let _ignored = run(&root, &["baseline"]);
        fs::write(root.join("lib.rs"), "// hello world\n").expect("written");

        let mut host = BrokenHost::with_broken_errors();
        let error = dispatch(&mut host, cli(&root, &["check"])).expect_err("the note cannot be written");

        assert!(error.to_string().contains("<output>"), "{error}");
    }

    #[test]
    fn a_baseline_can_be_printed_instead_of_written() {
        let (_guard, root) = project();

        let (outcome, out, _err) = run(&root, &["baseline", "--stdout"]);

        assert_eq!(outcome, Outcome::Success);
        assert!(out.contains("lib.rs wrold "), "{out}");
        assert!(!root.join(FILE_NAME).exists(), "nothing is written to the tree");
    }

    /// Runs `baseline` over a tree that cannot be read in full, and returns the error and warnings.
    fn refused(root: &Utf8Path) -> (String, String) {
        fs::write(root.join(FILE_NAME), "complete\n").expect("an earlier baseline");
        let mut host = BufferHost::new();

        let error = dispatch(&mut host, cli(root, &["baseline"]))
            .expect_err("a partial tree is not frozen")
            .to_string();

        assert_eq!(
            fs::read_to_string(root.join(FILE_NAME)).expect("still there"),
            "complete\n",
            "the earlier baseline is kept"
        );
        assert!(error.contains("no baseline was written"), "{error}");
        assert!(error.contains("--exclude"), "the message says how to proceed: {error}");

        (error, host.errors().to_owned())
    }

    #[test]
    fn regression_a_file_that_could_not_be_read_stops_the_baseline_from_being_replaced() {
        let (_guard, root) = project();
        fs::write(root.join("binary.rs"), [0x2f, 0x2f, 0x20, 0xff, 0xfe]).expect("written");

        let (error, err) = refused(&root);

        assert!(error.contains("1 file could not be checked"), "{error}");
        assert!(err.contains("binary.rs"), "{err}");
        assert!(err.contains("not baselined"), "{err}");
    }

    #[test]
    fn regression_several_unreadable_files_are_counted_in_the_refusal() {
        let (_guard, root) = project();
        for name in ["binary.rs", "other.rs"] {
            fs::write(root.join(name), [0x2f, 0x2f, 0x20, 0xff, 0xfe]).expect("written");
        }

        let (error, _err) = refused(&root);

        assert!(
            error.starts_with("the setting `baseline` cannot be used: 2 files could not be checked,"),
            "{error}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn regression_an_entry_discovery_skipped_stops_the_baseline_from_being_replaced() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let (_guard, root) = project();
        let unnamed = root.as_std_path().join(OsStr::from_bytes(b"\xff"));
        fs::create_dir(&unnamed).expect("Linux accepts any bytes in a name");
        fs::write(unnamed.join("lib.rs"), "// wrold\n").expect("written");

        let (error, err) = refused(&root);

        assert!(error.contains("1 entry under the selected paths could not be read"), "{error}");
        assert!(err.contains("not valid UTF-8"), "{err}");
    }

    #[test]
    fn a_baseline_that_cannot_be_written_is_reported() {
        let (_guard, root) = project();
        let mut host = BufferHost::new();

        let error = dispatch(
            &mut host,
            cli(&root, &["baseline", "--output", root.join("no").join("where.txt").as_str()]),
        )
        .expect_err("the directory does not exist");

        assert!(error.to_string().contains("where.txt"), "{error}");
        assert!(error.to_string().starts_with("cannot replace "), "{error}");
    }

    #[test]
    fn a_broken_output_stream_is_reported() {
        let (_guard, root) = project();
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli(&root, &["baseline", "--stdout"])).expect_err("the stream is closed");
        assert!(error.to_string().starts_with("cannot write to <output>"), "{error}");

        assert!(error.to_string().contains("<output>"), "{error}");
    }

    fn failure(root: &Utf8Path, args: &[&str]) -> String {
        let mut host = BufferHost::new();

        dispatch(&mut host, cli(root, args))
            .expect_err("the caller asked for a run that fails")
            .to_string()
    }

    #[test]
    fn every_setup_failure_stops_the_run_before_a_baseline_is_written() {
        let cases: [(&str, &[&str], &str); 7] = [
            ("[dictionary\n", &["baseline"], "spellotron.toml"),
            (
                "[dictionary]\nsearch-paths = [\".\"]\n[options]\nskip-patterns = [\"(unclosed\"]\n",
                &["baseline"],
                "options.skip-patterns",
            ),
            (
                "[dictionary]\nsearch-paths = [\".\"]\nlanguage = []\n",
                &["baseline"],
                "dictionary.language",
            ),
            (
                "[dictionary]\nsearch-paths = [\".\"]\n",
                &["baseline", "--language", "xx_YY"],
                "xx_YY",
            ),
            (
                "[dictionary]\nsearch-paths = [\".\"]\n",
                &["baseline", "--exclude", "a[b"],
                "files.exclude",
            ),
            ("[dictionary]\nsearch-paths = [\".\"]\n", &["baseline", "nowhere.rs"], "nowhere.rs"),
            (
                "[dictionary]\nsearch-paths = [\".\"]\n",
                &["baseline", "/../nowhere.rs"],
                "path escapes its filesystem root",
            ),
        ];

        for (config, args, named) in cases {
            let (_guard, root) = project();
            fs::write(root.join("spellotron.toml"), config).expect("written");

            let error = failure(&root, args);

            assert!(error.contains(named), "{args:?}: {error}");
            assert!(!root.join(FILE_NAME).exists(), "{args:?}");
        }

        let (_guard, root) = project();
        let missing = root.join("missing.patch");

        let error = failure(&root, &["baseline", "--in-diff", missing.as_str()]);

        assert!(error.contains("missing.patch"), "{error}");
        assert!(!root.join(FILE_NAME).exists());
    }

    #[test]
    fn command_line_words_are_accepted_while_freezing() {
        let (_guard, root) = project();

        let (outcome, out, _err) = run(&root, &["baseline", "--word", "wrold"]);

        assert_eq!(outcome, Outcome::Success);
        assert_eq!(out, format!("wrote {} with 0 findings\n", root.join(FILE_NAME)));
    }

    #[test]
    fn a_baseline_written_elsewhere_is_not_frozen_into_itself() {
        let (_guard, root) = project();
        let elsewhere = root.join("frozen.txt");

        let _ignored = run(&root, &["baseline", "--output", elsewhere.as_str()]);
        let (outcome, out, _err) = run(&root, &["baseline", "--output", elsewhere.as_str()]);

        assert_eq!(outcome, Outcome::Success);
        assert_eq!(out, format!("wrote {elsewhere} with 1 finding\n"));
    }

    #[test]
    fn a_file_outside_the_diff_is_not_read_while_freezing_it() {
        let (_guard, root) = project();
        fs::write(root.join("binary.rs"), [0x2f, 0x2f, 0x20, 0xff, 0xfe]).expect("written");
        let patch = root.join("change.patch");
        fs::write(
            &patch,
            "diff --git a/lib.rs b/lib.rs\n--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-// hello world\n+// hello wrold\n",
        )
        .expect("patch");

        let (outcome, out, err) = run(&root, &["baseline", "--in-diff", patch.as_str()]);

        assert_eq!(outcome, Outcome::Success);
        assert_eq!(out, format!("wrote {} with 1 finding\n", root.join(FILE_NAME)));
        assert_eq!(err, "");
    }

    #[test]
    fn a_warning_nobody_can_read_fails_the_run() {
        let (_guard, root) = project();
        fs::write(root.join("binary.rs"), [0x2f, 0x2f, 0x20, 0xff, 0xfe]).expect("written");
        let mut host = BrokenHost::with_broken_errors();

        let error = dispatch(&mut host, cli(&root, &["baseline"])).expect_err("the warning cannot be written");

        assert!(error.to_string().starts_with("cannot write to <output>"), "{error}");
        assert!(!root.join(FILE_NAME).exists(), "the warning precedes the write");
    }

    #[test]
    fn a_confirmation_nobody_can_read_fails_the_run_after_writing() {
        let (_guard, root) = project();
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli(&root, &["baseline"])).expect_err("the confirmation cannot be written");

        assert!(error.to_string().starts_with("cannot write to <output>"), "{error}");
        assert!(root.join(FILE_NAME).is_file());
    }
}
