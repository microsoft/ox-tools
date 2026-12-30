// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::panic::AssertUnwindSafe;
use std::ffi::OsString;
use std::io::Write;
use std::panic;

use clap::Parser;
use clap::error::ErrorKind;

use super::When;
use super::clean::clean;
use super::cli::{Cli, Command, HintsArgs, SelectArgs};
use super::completions::completions;
use super::explain::explain;
use super::hints::hints;
use super::host::Host;
use super::list::list;
use super::merge::merge;
use super::run::{configure, run_session};
use super::suppress::suppress;
use super::unsuppress::unsuppress_with_cargo;
use crate::config::Config;
use crate::report::{Styler, encode_controls};

/// The multiple of each test binary's baseline duration a mutant is allowed when nothing says otherwise.
///
/// Tight on purpose: a mutant that hangs costs its whole budget, and that budget is paid once per
/// hang across the population, so a generous multiplier is one of the few ways a run can still take
/// far longer than the cost model predicts. The floor keeps a fast suite from reading scheduler
/// noise as a hang, and stall detection catches the common hangs long before the budget expires.
pub(super) const DEFAULT_TEST_TIMEOUT_MULTIPLIER: f64 = 1.5;

/// Exit code for a run in which every gate passed.
pub const EXIT_OK: i32 = 0;

/// Exit code for a usage error: bad arguments or bad configuration.
pub const EXIT_USAGE: i32 = 1;

/// Exit code for a run that completed but in which some gate failed.
pub const EXIT_GATE_FAILED: i32 = 2;

/// Exit code for a run that could not proceed.
pub const EXIT_CANNOT_PROCEED: i32 = 3;

/// Exit code for a bug in this tool: a panic that reached the top of the CLI.
///
/// Distinct from the three above because it is the one code that says nothing about the code under
/// test. A job that reads a `3` retries the build or reports a broken workspace; a job that reads
/// this should file a bug, and leaving a panic to Rust's default `101` puts it in the same bucket
/// as a test binary that aborted, which is a thing the tool is supposed to be able to observe.
///
/// The value follows `sysexits.h`'s `EX_SOFTWARE`.
pub const EXIT_INTERNAL: i32 = 70;

/// Runs the tool and returns the process exit code.
///
/// This returns rather than exits so that every path through the CLI, including the failure paths
/// and the exit codes themselves, is reachable from an ordinary integration test.
pub fn run<H: Host>(host: &mut H, args: impl IntoIterator<Item = impl Into<OsString> + Clone>) -> i32 {
    #[cfg(windows)]
    suppress_platform_error_dialogs();

    let notes = crate::notes::Run::new();
    let _notes = crate::notes::enter(Some(&notes));

    // A panic anywhere below here is a bug in this tool rather than a finding about the code under
    // test, and it is the only outcome the three ordinary codes cannot express. Caught here rather
    // than left to unwind out of `main` so that the distinction the documentation promises actually
    // reaches a caller: without this the process exits `101`, which a CI job cannot tell from a
    // test binary that aborted.
    //
    // The payload is dropped rather than reported. The default hook has already written the
    // message and the location to stderr by the time this runs, and `host` is not usable from
    // inside the unwind — its streams are exactly what a panic here may have left half-written.
    //
    // `AssertUnwindSafe` because `host` is a `&mut` and the compiler cannot know what state a panic
    // leaves it in. Nothing reads it afterwards: this branch returns the code and nothing else.
    match panic::catch_unwind(AssertUnwindSafe(|| dispatched(host, args))) {
        Ok(code) => code,
        Err(_payload) => EXIT_INTERNAL,
    }
}

#[cfg(all(test, windows))]
std::thread_local! {
    static ERROR_DIALOG_SUPPRESSION_OBSERVER: core::cell::Cell<Option<usize>> = const { core::cell::Cell::new(None) };
}

/// Initializes native dialog suppression; an installed test counter records entry instead.
#[cfg(windows)]
fn suppress_platform_error_dialogs() {
    #[cfg(test)]
    if ERROR_DIALOG_SUPPRESSION_OBSERVER.with(|observed| {
        if let Some(count) = observed.get() {
            observed.set(Some(count + 1));
            true
        } else {
            false
        }
    }) {
        return;
    }

    // #[gamma::skip(stmt.delete_call, reason = "This exact call mutates process-global Windows error mode through a native Once; observing deletion requires prohibited global-state mutation, not the earlier owned policy observer.", tag = "native-boundary")]
    cargo_gamma_unsafe::job::suppress_error_dialogs();
}

/// Runs the tool, letting a panic escape.
///
/// Split out of [`run`] only so that the catch has a single call to wrap, which keeps the `?`-less
/// early returns below readable.
fn dispatched<H: Host>(host: &mut H, args: impl IntoIterator<Item = impl Into<OsString> + Clone>) -> i32 {
    dispatched_with(host, args, dispatch)
}

fn dispatched_with<H: Host>(
    host: &mut H,
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    execute: impl FnOnce(&mut H, Cli, Styler) -> crate::Result<i32>,
) -> i32 {
    let normalized = normalize(args);

    let cli = match Cli::try_parse_from(normalized) {
        Ok(cli) => cli,

        Err(cause) => {
            // clap renders help and version to stdout and errors to stderr, matching cargo.
            let is_help = matches!(cause.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion);

            let text = cause.render().ansi().to_string();

            if is_help {
                let _ = write!(host.output(), "{text}");
                return
                // #[gamma::skip(return_value.default, reason = "EXIT_OK is i32 zero, and Default::default() in the return position is the same i32 zero.", tag = "equivalent")]
                EXIT_OK;
            }

            let _ = write!(host.error(), "{text}");
            return EXIT_USAGE;
        }
    };

    let styler = Styler::new(cli.color.resolve(host.is_terminal()));

    let code = match execute(host, cli, styler) {
        Ok(code) => code,

        Err(cause) => {
            let code = if cause.is_usage() { EXIT_USAGE } else { EXIT_CANNOT_PROCEED };
            let label = styler.error("error:");

            write_error(&mut host.error(), &label, &cause.to_string());

            code
        }
    };

    say_notes(host, styler);

    code
}

/// Writes a failure's message after `prefix`, keeping the line breaks the message was written with.
///
/// The message is this tool's own sentence with repository-controlled values inside it, and some
/// messages span several lines: a tree that does not compile is explained and then followed by the
/// compiler's own diagnostics. Encoding the whole message at once would print each of those breaks
/// as a literal `\n` and put the compiler's output on one line. Each line is encoded on its own
/// instead, so every other control character, including a carriage return that does not end a line
/// and the escape that would erase one, is still shown rather than obeyed. A `\r\n` ending counts
/// as one line break, as it does for [`str::lines`].
fn write_error(stream: &mut impl Write, prefix: &str, message: &str) {
    let mut lines = message.split('\n').enumerate().peekable();

    while let Some((index, line)) = lines.next() {
        // Only a `\r` with a `\n` after it is part of a line ending; the last piece has none.
        let line = if lines.peek().is_some() {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        };

        let _ = if index == 0 {
            writeln!(stream, "{prefix} {}", encode_controls(line))
        } else {
            writeln!(stream, "{}", encode_controls(line))
        };
    }
}

/// Says whatever was raised from below the output seam, through the `Host` like everything else.
///
/// Said after the command rather than as it happens: workers and low-level file publishers can
/// discover a warning while the progress display owns the terminal. Said on the way out of a
/// failed command too, because a warning about incomplete output is often the context that makes
/// the failure legible.
fn say_notes<H: Host>(host: &mut H, styler: Styler) {
    let notes = crate::notes::drain();

    // #[gamma::skip(cond.always_false, reason = "falling through with an empty vector executes a zero-iteration loop and writes exactly the same empty output")]
    if notes.is_empty() {
        return;
    }

    let label = styler.warning();
    let mut stream = host.error();

    for note in notes {
        let _ = writeln!(stream, "{label} {note}");
    }
}

/// Strips the argument cargo inserts when invoking a subcommand.
///
/// Invoked as `cargo gamma ...`, the process sees `["cargo-gamma", "gamma", ...]`. Invoked
/// directly as `cargo-gamma ...` it does not. Both must work, so drop a second argument that is
/// exactly `gamma` and nothing else.
fn normalize(args: impl IntoIterator<Item = impl Into<OsString> + Clone>) -> Vec<OsString> {
    let mut normalized: Vec<OsString> = args.into_iter().map(Into::into).collect();

    if normalized.get(1).is_some_and(|entry| entry == "gamma") {
        let _ = normalized.remove(1);
    }

    if !normalized.is_empty() && implies_run(normalized.get(1..).unwrap_or_default()) {
        normalized.insert(1, "run".into());
    }

    normalize_list_mode(&mut normalized);

    normalized
}

/// Preserves the historical default `list mutants` while letting `list --help` describe modes.
fn normalize_list_mode(args: &mut Vec<OsString>) {
    let Some(list) = subcommand_index(args) else {
        return;
    };
    if args.get(list).is_none_or(|argument| argument != "list") {
        return;
    }
    let modes =
    // #[gamma::skip(collection.reverse_array, reason = "normalize_list_mode's fixed modes array is used only through contains for exact string membership; reversing [mutants,files,mutators,presets] preserves that membership set and every argv insertion decision.", tag = "equivalent")]
    ["mutants", "files", "mutators", "presets"];
    let tail = args.get(list + 1..).unwrap_or_default();

    if tail.iter().any(|argument| matches!(argument.to_str(), Some("-h" | "--help"))) {
        return;
    }
    if tail
        .first()
        .and_then(|argument| argument.to_str())
        .is_some_and(|argument| modes.contains(&argument))
    {
        return;
    }

    args.insert(list + 1, "mutants".into());
}

/// The top-level options that may legitimately appear before a subcommand.
///
/// Each takes one value, which has to be stepped over when looking for the subcommand.
const GLOBAL_OPTIONS: [&str; 1] = ["--color"];

/// Finds the first argument after any leading global options.
#[cfg_attr(coverage_nightly, coverage(off))]
fn subcommand_index(args: &[OsString]) -> Option<usize> {
    subcommand_index_with(
        // #[gamma::skip(expr.increment, reason = "an extra index reaches args.get(None), returning None just like exhausting all arguments without finding a subcommand", tag = "equivalent")]
        args.len(),
        |index| args.get(index).and_then(|entry| entry.to_str()),
    )
}

fn subcommand_index_with<'a>(length: usize, mut argument: impl FnMut(usize) -> Option<&'a str>) -> Option<usize> {
    // #[gamma::skip(range.exclusive_to_inclusive, expr.increment, reason = "the production getter returns None past argv; probing one extra trailing index still returns None when no subcommand was found", tag = "equivalent")]
    let mut indices = 1..length;
    while let Some(index) = indices.next() {
        let first = argument(index)?;
        if
        // #[gamma::skip(iter.any_to_all, reason = "GLOBAL_OPTIONS contains exactly the singleton --color; any and all evaluate the same one pure predicate.", tag = "equivalent")]
        GLOBAL_OPTIONS
            .iter()
            .any(|option| first.strip_prefix(option).is_some_and(|rest| rest.starts_with('=')))
        {
            continue;
        }
        if GLOBAL_OPTIONS.contains(&first) {
            let _value = indices.next();
        } else {
            return Some(index);
        }
    }
    None
}

/// Whether `args` is a bare `run` invocation with the word `run` left off.
///
/// The rule is deliberately shallow: after stepping over the global options, an argument that
/// begins with a dash cannot be a subcommand, so `run` is what was meant. Anything else is left
/// exactly as written, including a misspelled subcommand — clap's "did you mean" is far more useful
/// there than an unexpected-argument error from a `run` the user never asked for.
#[cfg_attr(coverage_nightly, coverage(off))]
fn implies_run(args: &[OsString]) -> bool {
    let mut rest = args.iter();

    while let Some(first) = rest.next().and_then(|entry| entry.to_str()) {
        if
        // #[gamma::skip(iter.any_to_all, reason = "Both global-option scans iterate the immutable singleton GLOBAL_OPTIONS=[--color]. For exactly one element, any(predicate) and all(predicate) each evaluate that same predicate exactly once and return its result; there is no empty/multiple-element case.", tag = "equivalent")]
        GLOBAL_OPTIONS
            .iter()
            .any(|option| first.strip_prefix(option).is_some_and(|rest| rest.starts_with('=')))
        {
            continue;
        }
        if GLOBAL_OPTIONS.contains(&first) {
            // The value is skipped along with the option, or a `--color never merge` would look
            // like it begins with the word `never`.
            let _value = rest.next();
        } else {
            // Help and version belong to the top-level parser, not the default run.
            return first.starts_with('-') && !matches!(first, "-h" | "--help" | "-V" | "--version");
        }
    }

    true
}

/// Re-runs this process inside a delegated cgroup when that is what memory control is missing.
///
/// Placed here, ahead of every command that executes tests, because a relaunch has to happen before
/// any work is done: the point is for the new process to do the run, and a process that has already
/// built a scratch tree would either duplicate it or hand over half-finished state.
///
/// Returns the exit code of the relaunched run when there was one, and `None` when the run should
/// continue in this process — which covers both "no relaunch was needed" and "no relaunch was
/// possible". The distinction between those two is deliberately not made here. When it was not
/// needed there is nothing to say, and when it was not possible the run continues to
/// `admit_memory_control`, which already explains the absence of a ceiling and already decides
/// whether that is an error or a degradation based on whether the user asked for one.
#[cfg(target_os = "linux")]
#[cfg_attr(coverage_nightly, coverage(off))]
fn relaunch_for_memory_control<H: Host>(host: &H, args: &super::cli::RunArgs) -> Option<i32> {
    use crate::exec::relaunch;

    if !host.may_replace_process() || args.measure.no_relaunch || relaunch::relaunched() {
        return None;
    }

    // Asking the host first means a machine that already delegates a cgroup — the ordinary case on
    // a desktop Linux session — never spawns a second process to discover it did not need one.
    if !super::run::memory_policy(args).measuring() || crate::exec::memory_support().is_ok() {
        return None;
    }

    relaunch::relaunch().ok().flatten()
}

/// Runs the parsed command.
///
/// The configuration file is folded into the arguments here rather than inside each command, so
/// there is exactly one place where precedence between the file and the command line is decided —
/// and exactly one place where the settings that can arrive half from each side are checked.
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn dispatch<H: Host>(host: &mut H, cli: Cli, styler: Styler) -> crate::Result<i32> {
    #[cfg(target_os = "linux")]
    if host.may_replace_process() {
        crate::exec::relaunch::acknowledge_start()?;
    }

    match cli.command {
        Command::Run(mut args) => {
            configure(&mut args)?;
            check_run_shard(&args)?;

            #[cfg(target_os = "linux")]
            if !args.resume_testing
                && let Some(code) = relaunch_for_memory_control(host, &args)
            {
                return Ok(code);
            }
            #[cfg(target_os = "linux")]
            if args.resume_testing
                && let Some(code) = super::run::resume_relaunch(host, &args)?
            {
                return Ok(code);
            }

            let campaign = run_session(host, &args, args.progress, styler);
            let promotion = promotion_args(&args);
            finish_run_command(host, campaign, args.update_hints, styler, |host| hints(host, &promotion, styler))
        }

        Command::List(args) => list(host, &args, styler),

        Command::Explain(args) => explain(host, &args),
        Command::Suppress(args) => suppress(host, &args, When::Never, styler),

        Command::Unsuppress(mut args) => {
            let config = Config::resolve(&args.select)?;
            let cargo = config.cargo_options();
            config.apply_selection(&mut args.select)?;
            check_shard(&args.select)?;
            unsuppress_with_cargo(host, &args, styler, &cargo)
        }

        Command::Merge(args) => merge(host, &args, styler),

        Command::Hints(args) => hints(host, &args, styler),

        Command::Clean(args) => clean(host, &args, styler),

        Command::Completions(args) => Ok(completions(host, &args)),
    }
}

fn promotion_args(args: &super::cli::RunArgs) -> HintsArgs {
    HintsArgs {
        dir: args.select.dir.clone(),
        cache_dir: args.measure.cache_dir.clone(),
        output: args.hints_output.clone(),
        ..HintsArgs::default()
    }
}

fn finish_run_command<H: Host>(
    host: &mut H,
    campaign: crate::Result<i32>,
    update_hints: bool,
    styler: Styler,
    promote: impl FnOnce(&mut H) -> crate::Result<i32>,
) -> crate::Result<i32> {
    let (code, promotion_error) = finish_campaign(campaign, update_hints, || promote(host))?;
    if let Some(error) = promotion_error {
        let prefix = format!("{} could not update hints:", styler.error("error:"));
        write_error(&mut host.error(), &prefix, &error.to_string());
    }
    Ok(code)
}

/// Promotes learned hints only after a campaign reached a reportable process outcome.
///
/// Mutation and gate failures are campaign results rather than operational failures. Their exit
/// code remains authoritative even if the requested follow-up publication fails.
fn finish_campaign(
    campaign: crate::Result<i32>,
    update_hints: bool,
    promote: impl FnOnce() -> crate::Result<i32>,
) -> crate::Result<(i32, Option<crate::error::Error>)> {
    let campaign_code = campaign?;

    if !update_hints {
        return Ok((campaign_code, None));
    }

    match promote() {
        Ok(promotion_code) if campaign_code == EXIT_OK => Ok((promotion_code, None)),
        Err(error) if campaign_code == EXIT_OK => Err(error),
        Ok(_) => Ok((campaign_code, None)),
        Err(error) => Ok((campaign_code, Some(error))),
    }
}

fn check_run_shard(args: &super::cli::RunArgs) -> crate::Result<()> {
    if args.resume_testing {
        return Ok(());
    }
    check_shard(&args.select)
}

/// Checks the settings that can arrive half from the command line and half from the file.
///
/// The shard count and index are one such setting, and the only one: the count belongs in the
/// committed configuration, because every job in a matrix has to agree on it, while the index
/// differs per job and arrives on the command line. Neither source holds the whole pair, so the
/// check cannot be made while the command line is parsed — which is why the pair is validated by
/// [`SelectArgs::shard`] rather than by clap.
///
/// Made here, immediately after the merge, so that no command that *uses* a shard can reach its work
/// without it. On `run` in particular that is ahead of the relaunch into a cgroup: a shard nobody
/// can honour should cost a second, not a second process and a build. `hints` is the one command
/// that uses no shard at all, and it refuses one outright rather than checking it — see
/// [`refuse_shard`].
fn check_shard(select: &SelectArgs) -> crate::Result<()> {
    let _shard = select.shard()?;

    Ok(())
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fs;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt as _;
    use std::sync::Barrier;

    use serde_json::{Value, from_str};

    use super::*;
    use crate::testing::Sink as TestSink;

    #[test]
    fn subcommand_scanning_stops_at_non_unicode_arguments() {
        let mut visited = Vec::new();
        let found = subcommand_index_with(4, |index| {
            visited.push(index);
            match index {
                1 => Some("--color=never"),
                2 => None,
                _ => panic!("a non-Unicode argument must stop subcommand scanning"),
            }
        });
        assert_eq!(found, None);
        assert_eq!(visited, [1, 2]);
    }

    #[test]
    #[cfg(windows)]
    fn native_non_unicode_arguments_are_left_for_the_cli_parser() {
        let invalid = OsString::from_wide(&[0xD800]);
        let args = [OsString::from("cargo-gamma"), invalid, OsString::from("list")];
        assert_eq!(subcommand_index(&args), None);
        assert_eq!(
            normalize(args.clone()),
            [args[0].clone(), OsString::from("run"), args[1].clone(), args[2].clone()]
        );
    }

    #[test]
    fn oct25_joined_global_option_advances_the_real_subcommand_scanner_once() {
        let mut visits = 0;
        let command = subcommand_index_with(3, |index| {
            visits += 1;
            assert_eq!(index, visits, "the joined option must advance rather than revisit itself");
            match index {
                1 => Some("--color=never"),
                2 => Some("merge"),
                _ => panic!("the scan must stop at the first subcommand"),
            }
        });
        assert_eq!(command, Some(2));
        assert_eq!(visits, 2);
    }

    #[test]
    #[cfg(windows)]
    fn recovered_native_cli_suppresses_error_dialogs_exactly_once_before_returning_version_output() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ERROR_DIALOG_SUPPRESSION_OBSERVER.with(|observed| observed.set(None));
            }
        }
        ERROR_DIALOG_SUPPRESSION_OBSERVER.with(|observed| {
            assert_eq!(observed.replace(Some(0)), None);
        });
        let _reset = Reset;
        let mut host = crate::testing::Sink::default();
        assert_eq!(run(&mut host, ["cargo-gamma", "--version"]), EXIT_OK);
        assert!(host.out().ends_with(&format!("{}\n", env!("CARGO_PKG_VERSION"))));
        assert_eq!(host.err(), "");
        assert_eq!(ERROR_DIALOG_SUPPRESSION_OBSERVER.with(core::cell::Cell::get), Some(1));
    }

    #[test]
    fn recovered_equals_global_options_advance_once_before_the_actual_subcommand() {
        let args = ["cargo-gamma", "--color=never", "--color=always", "list", "files"];
        let mut visited = Vec::new();
        let found = subcommand_index_with(args.len(), |index| {
            visited.push(index);
            assert!(visited.len() <= args.len(), "the global option scan must make bounded progress");
            args.get(index).copied()
        });
        assert_eq!(found, Some(3));
        assert_eq!(visited, [1, 2, 3]);
        assert_eq!(normalize(args), args.map(OsString::from));
    }

    struct ClosedOutput {
        err: Vec<u8>,
    }

    impl Host for ClosedOutput {
        fn output(&mut self) -> impl Write {
            crate::testing::Broken
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn error(&mut self) -> impl Write {
            &mut self.err
        }

        fn is_terminal(&self) -> bool {
            false
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn terminal_width(&self) -> Option<u16> {
            None
        }
    }

    #[test]
    fn a_closed_results_pipe_ends_a_listing_successfully_without_a_diagnostic() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-broken-pipe-", None);
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = ClosedOutput { err: Vec::new() };

            let code = run(&mut host, ["cargo-gamma", "gamma", "list", "mutants", "--dir", &root]);

            assert_eq!(code, EXIT_OK);
            assert!(host.err.is_empty(), "{}", String::from_utf8_lossy(&host.err));
        });
    }

    /// A panic below the top of the CLI is reported as a bug in this tool, not as a finding.
    ///
    /// Regression: an escaping panic exited `101`, which is also what a test binary that aborted
    /// under the tool exits with, so a CI job could not tell "cargo-gamma is broken" from
    /// "the code under test is broken" — the one distinction the exit codes exist to draw.
    #[test]
    fn a_panic_inside_the_tool_is_reported_as_an_internal_error_rather_than_escaping() {
        let previous = panic::take_hook();

        // The default hook would write this deliberate panic's message and backtrace to the
        // suite's stderr, where it reads as a failure. Silenced only for the call below, and put
        // back immediately, because the hook is process-wide.
        panic::set_hook(Box::new(|_| {}));

        let code = run(&mut Exploding, ["cargo-gamma", "gamma", "list", "files"]);

        panic::set_hook(previous);

        assert_eq!(code, EXIT_INTERNAL, "a panic reached the caller as something other than a tool bug");
    }

    struct NotingHost {
        out: Vec<u8>,
        err: Vec<u8>,
    }

    impl Host for NotingHost {
        fn output(&mut self) -> impl Write {
            &mut self.out
        }

        fn error(&mut self) -> impl Write {
            &mut self.err
        }

        fn is_terminal(&self) -> bool {
            crate::notes::note("raised while dispatching");
            false
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn terminal_width(&self) -> Option<u16> {
            None
        }
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn run_scopes_and_flushes_notes_raised_while_dispatching() {
        let dir = crate_dir("dispatch-notes-", None);
        let root = dir.path().to_string_lossy().into_owned();
        let mut host = NotingHost {
            out: Vec::new(),
            err: Vec::new(),
        };

        let code = run(&mut host, ["cargo-gamma", "gamma", "list", "files", "--dir", &root]);

        assert_eq!(code, EXIT_OK, "{}", String::from_utf8_lossy(&host.err));
        assert!(
            String::from_utf8_lossy(&host.err).contains("raised while dispatching"),
            "{}",
            String::from_utf8_lossy(&host.err)
        );
    }

    /// A host that panics the moment the CLI asks it anything.
    ///
    /// Stands in for any bug below [`run`]: what is being pinned is that the boundary catches, not
    /// that this particular question is dangerous.
    struct Exploding;

    impl Host for Exploding {
        #[cfg_attr(coverage_nightly, coverage(off))]
        fn output(&mut self) -> impl Write {
            Vec::new()
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn error(&mut self) -> impl Write {
            Vec::new()
        }

        fn is_terminal(&self) -> bool {
            panic!("a bug in the tool")
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn terminal_width(&self) -> Option<u16> {
            None
        }
    }

    #[test]
    fn survivor_dispatch_propagates_run_unsuppress_configuration_and_unsuppress_shard_errors() {
        let fixtures = camino::Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let invalid = fixtures.join("dispatch-invalid.txt");
        for command in ["run", "unsuppress"] {
            let cli = Cli::try_parse_from(normalize([
                "cargo-gamma",
                command,
                "--dir",
                fixtures.as_str(),
                "--config",
                invalid.as_str(),
            ]))
            .expect("the command line itself is valid");
            let error = dispatch(&mut crate::testing::Sink::default(), cli, Styler::new(false))
                .expect_err("malformed configuration must return before discovery or execution");
            assert!(error.is_usage());
            assert_eq!(error.message(), format!("{invalid}: unclosed array, expected `]`"));
        }
        let valid = fixtures.join("dispatch-valid.txt");
        let cli = Cli::try_parse_from(normalize([
            "cargo-gamma",
            "unsuppress",
            "--dir",
            fixtures.as_str(),
            "--config",
            valid.as_str(),
            "--shard-count",
            "2",
        ]))
        .expect("a partial shard is validated after configuration folding");
        let error = dispatch(&mut crate::testing::Sink::default(), cli, Styler::new(false))
            .expect_err("a shard count without an index is an ordinary usage error");
        assert!(error.is_usage());
        assert_eq!(
            error.to_string(),
            "a shard count of 2 was set without a shard index; a shard is both, so pass `--shard-index` or set `index` in the `[shard]` table"
        );
    }

    #[test]
    fn survivor_dispatch_errors_keep_the_error_prefix_and_drained_notes_keep_requested_warning_color() {
        let mut host = crate::testing::Sink::default();
        assert_eq!(
            dispatched_with(&mut host, ["cargo-gamma", "--color", "never", "clean"], |_, cli, _| {
                assert!(matches!(cli.command, Command::Clean(_)));
                Err(crate::error::error!("scripted dispatch failure"))
            }),
            EXIT_CANNOT_PROCEED
        );
        assert_eq!(host.err(), "error: scripted dispatch failure\n");
        let notes = crate::notes::Run::new();
        let _scope = crate::notes::enter(Some(&notes));
        crate::notes::note("leftover report");
        let mut host = crate::testing::Sink::default().terminal(80);
        say_notes(&mut host, Styler::new(true));
        assert!(host.err().contains("\x1b["), "{}", host.err());
        assert_eq!(host.err(), format!("{} leftover report\n", Styler::new(true).warning()));
        assert!(crate::notes::drain().is_empty(), "notes are emitted exactly once");
    }

    #[test]
    fn dispatch_encodes_untrusted_error_chains_without_disabling_the_trusted_error_style() {
        let hostile = "\x1b]8;;https://invalid.example\x07link\x1b]8;;\x07\r\n\x1b[2J";
        for color in [false, true] {
            let mut host = crate::testing::Sink::default();
            let option = if color { "always" } else { "never" };
            let code = dispatched_with(&mut host, ["cargo-gamma", "--color", option, "clean"], |_, _, _| {
                Err(crate::error::Error::new(format!("invalid path `{hostile}`"))
                    .caused_by(std::io::Error::other(format!("underlying {hostile}"))))
            });
            assert_eq!(code, EXIT_CANNOT_PROCEED);

            // The `\r\n` is the one thing that ends a line; the escapes on either side of it are
            // still encoded, so neither line can address the terminal.
            let (head, tail) = hostile.split_once("\r\n").expect("the hostile value contains a line ending");
            assert_eq!(
                host.err(),
                format!(
                    "{} invalid path `{}\n{}`: underlying {}\n{}\n",
                    Styler::new(color).error("error:"),
                    encode_controls(head),
                    encode_controls(tail),
                    encode_controls(head),
                    encode_controls(tail)
                )
            );
        }
    }

    #[test]
    fn multi_line_errors_keep_their_line_breaks_and_encode_everything_else() {
        let mut host = crate::testing::Sink::default();
        let code = dispatched_with(&mut host, ["cargo-gamma", "--color", "never", "clean"], |_, _, _| {
            Err(crate::error::Error::new(
                "this tree does not compile.\nThese are the compiler's own errors.\r\n\nerror[E0308]: mismatched \
                 types\n  |\x1b[2K\rforged",
            ))
        });
        assert_eq!(code, EXIT_CANNOT_PROCEED);
        assert_eq!(
            host.err(),
            "error: this tree does not compile.\n\
             These are the compiler's own errors.\n\
             \n\
             error[E0308]: mismatched types\n  \
             |\\e[2K\\rforged\n"
        );
    }

    #[test]
    fn a_carriage_return_that_ends_the_message_is_shown() {
        let mut host = crate::testing::Sink::default();
        let code = dispatched_with(&mut host, ["cargo-gamma", "--color", "never", "clean"], |_, _, _| {
            Err(crate::error::Error::new("first\r\nfailure\r"))
        });
        assert_eq!(code, EXIT_CANNOT_PROCEED);
        assert_eq!(host.err(), "error: first\nfailure\\r\n");
    }

    #[test]
    fn update_hints_runs_only_after_reportable_campaigns_and_preserves_exit_precedence() {
        use core::cell::Cell;

        let promoted = Cell::new(false);
        let operational = finish_campaign(Err(crate::error::error!("campaign broke")), true, || {
            promoted.set(true);
            Ok(EXIT_OK)
        })
        .expect_err("an operational campaign failure must be returned");
        assert_eq!(operational.message(), "campaign broke");
        assert!(!promoted.get(), "promotion must not run without a reportable campaign outcome");

        assert_eq!(
            finish_campaign(Ok(EXIT_OK), true, || Err(crate::error::error!("promotion broke")))
                .expect_err("promotion failure must fail a successful campaign")
                .message(),
            "promotion broke"
        );
        let (code, promotion_error) =
            finish_campaign(Ok(EXIT_OK), true, || Ok(EXIT_USAGE)).expect("a successful campaign returns the promotion status");
        assert_eq!(code, EXIT_USAGE);
        assert!(promotion_error.is_none());
        let (code, promotion_error) = finish_campaign(Ok(EXIT_GATE_FAILED), true, || Err(crate::error::error!("promotion broke")))
            .expect("a failed gate remains a reportable campaign outcome");
        assert_eq!(code, EXIT_GATE_FAILED);
        assert_eq!(
            promotion_error
                .expect("the suppressed promotion failure remains reportable")
                .message(),
            "promotion broke"
        );
        let (code, promotion_error) =
            finish_campaign(Ok(EXIT_CANNOT_PROCEED), true, || Ok(EXIT_OK)).expect("a reportable incomplete campaign keeps its status");
        assert_eq!(code, EXIT_CANNOT_PROCEED);
        assert!(promotion_error.is_none());

        let promoted = Cell::new(false);
        let (code, promotion_error) = finish_campaign(Ok(EXIT_OK), false, || {
            promoted.set(true);
            Ok(EXIT_OK)
        })
        .expect("promotion is optional");
        assert_eq!(code, EXIT_OK);
        assert!(promotion_error.is_none());
        assert!(!promoted.get(), "an ordinary run must not promote hints");
    }

    #[test]
    fn update_hints_forwards_run_paths() {
        let mut args = super::super::cli::RunArgs::default();
        args.select.dir = camino::Utf8PathBuf::from("selected-workspace");
        args.measure.cache_dir = Some(camino::Utf8PathBuf::from("effective-cache"));
        args.hints_output = Some(camino::Utf8PathBuf::from("local-hints.yaml"));

        let promotion = promotion_args(&args);
        assert_eq!(promotion.dir, args.select.dir);
        assert_eq!(promotion.cache_dir, args.measure.cache_dir);
        assert_eq!(promotion.output, args.hints_output);
    }

    #[test]
    fn update_hints_propagates_operational_errors_without_promotion() {
        let promoted = core::cell::Cell::new(false);
        let error = finish_run_command(
            &mut crate::testing::Sink::default(),
            Err(crate::error::error!("campaign broke")),
            true,
            Styler::new(false),
            |_| {
                promoted.set(true);
                Ok(EXIT_OK)
            },
        )
        .expect_err("an operational campaign error must propagate through command completion");
        assert_eq!(error.message(), "campaign broke");
        assert!(!promoted.get(), "an operational campaign error must not promote hints");
    }

    #[test]
    fn update_hints_returns_successful_promotion_status() {
        let promoted = core::cell::Cell::new(false);
        let code = finish_run_command(&mut crate::testing::Sink::default(), Ok(EXIT_OK), true, Styler::new(false), |_| {
            promoted.set(true);
            Ok(EXIT_USAGE)
        })
        .expect("a requested successful promotion returns through command completion");
        assert_eq!(code, EXIT_USAGE);
        assert!(promoted.get(), "the command-finishing helper must honor the promotion request");
    }

    #[test]
    fn hint_promotion_failure_is_reported_without_replacing_a_campaign_gate_failure() {
        let mut host = crate::testing::Sink::default();
        let code = finish_run_command(&mut host, Ok(EXIT_GATE_FAILED), true, Styler::new(false), |_| {
            Err(crate::error::error!("promotion broke"))
        })
        .unwrap();
        assert_eq!(code, EXIT_GATE_FAILED);
        assert_eq!(host.err, b"error: could not update hints: promotion broke\n");
    }

    #[test]
    fn hint_promotion_failure_keeps_its_line_breaks() {
        let mut host = crate::testing::Sink::default();
        let code = finish_run_command(&mut host, Ok(EXIT_GATE_FAILED), true, Styler::new(false), |_| {
            Err(crate::error::error!("promotion broke\nfix the hints file\x07"))
        })
        .unwrap();
        assert_eq!(code, EXIT_GATE_FAILED);
        assert_eq!(
            host.err,
            b"error: could not update hints: promotion broke\nfix the hints file\\u{07}\n"
        );
    }

    /// A crate small enough to enumerate mutants in, with whatever configuration the test needs.
    fn crate_dir(name: &str, config: Option<&str>) -> tempfile::TempDir {
        let (dir, root) = crate::fixtures::crate_dir(name, "pub fn less(a: i32, b: i32) -> bool { a < b }\n");

        if let Some(text) = config {
            fs::write(root.join("gamma.toml"), text).expect("config");
        }

        dir
    }

    /// The split a CI matrix wants: the width is committed and the slice is per job. Clap cannot
    /// judge this before the file has been read, so the check runs on the merged values.
    #[test]
    fn a_count_from_the_file_and_an_index_from_the_command_line_run() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-shard-split-", Some("[shard]\ncount = 3\n"));
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(
                &mut host,
                ["cargo-gamma", "gamma", "list", "mutants", "--dir", &root, "--shard-index", "1"],
            );

            assert_eq!(code, EXIT_OK, "{}", host.err());
        });
    }

    /// And the half pair that nothing completes is refused, rather than quietly running the whole
    /// population under a name that says it ran a third of it.
    #[test]
    fn a_shard_count_with_nothing_to_complete_it_is_a_usage_error() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-shard-half-", Some("[shard]\ncount = 3\n"));
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(&mut host, ["cargo-gamma", "gamma", "list", "mutants", "--dir", &root]);

            assert_eq!(code, EXIT_USAGE, "{}", host.out());
            assert!(host.err().contains("--shard-index"), "{}", host.err());
            assert!(host.out().is_empty(), "a rejected shard listed mutants anyway: {}", host.out());
        });
    }

    #[test]
    fn resumed_runs_ignore_live_shards_but_fresh_runs_validate_them() {
        let mut args = super::super::cli::RunArgs {
            resume_testing: true,
            select: SelectArgs {
                shard_count: Some(2),
                ..SelectArgs::default()
            },
            ..super::super::cli::RunArgs::default()
        };
        check_run_shard(&args).expect("resume uses the saved shard rather than the incomplete live pair");
        args.resume_testing = false;
        let error = check_run_shard(&args).expect_err("fresh runs require the missing shard index");
        assert!(error.is_usage());
        assert_eq!(error.to_string(), check_shard(&args.select).unwrap_err().to_string());
        args.select.shard_index = Some(1);
        check_run_shard(&args).expect("the complete fresh-run shard is valid");
    }

    #[test]
    fn shard_validation_itself_rejects_an_incomplete_pair() {
        let select = SelectArgs {
            shard_count: Some(3),
            ..SelectArgs::default()
        };

        let error = check_shard(&select).expect_err("a shard count alone is incomplete");

        assert!(error.is_usage(), "{error}");
        assert!(error.to_string().contains("--shard-index"), "{error}");
    }

    /// The same, typed on the command line: parsing accepts it now, and the effective-value check
    /// is what refuses it.
    #[test]
    fn half_a_shard_on_the_command_line_is_refused_by_the_command_rather_than_the_parser() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-shard-cli-half-", None);
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(
                &mut host,
                ["cargo-gamma", "gamma", "list", "mutants", "--dir", &root, "--shard-index", "1"],
            );

            assert_eq!(code, EXIT_USAGE, "{}", host.out());
            assert!(host.err().contains("--shard-count"), "{}", host.err());
        });
    }

    /// Promotion consumes the completed campaign exactly as recorded, so accepting selection flags
    /// would imply a narrowing that this state-only command cannot perform.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn hints_rejects_mutant_selection_flags() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-selected-hints-", None);
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(&mut host, ["cargo-gamma", "gamma", "hints", "--dir", &root, "--package", "subject"]);

            assert_eq!(code, EXIT_USAGE, "{}", host.out());
            assert!(
                host.err().contains("unexpected argument") && host.err().contains("--package"),
                "{}",
                host.err()
            );
        });
    }

    /// Suppression consumes the completed campaign exactly as recorded, so accepting a selection
    /// flag must not silently widen the requested package back to the whole ledger.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn suppress_rejects_mutant_selection_flags() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-selected-suppress-", None);
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(
                &mut host,
                ["cargo-gamma", "gamma", "suppress", "--dir", &root, "--package", "subject"],
            );

            assert_eq!(code, EXIT_USAGE, "{}", host.out());
            assert!(
                host.err().contains("unexpected argument") && host.err().contains("--package"),
                "{}",
                host.err()
            );
        });
    }

    /// A run-only flag must not leak into the state-only command.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn suppress_rejects_the_runs_dry_run_flag() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-run-dry-suppress-", None);
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(&mut host, ["cargo-gamma", "gamma", "suppress", "--dir", &root, "--dry-run"]);

            assert_eq!(code, EXIT_USAGE, "{}", host.out());
            assert!(
                host.err().contains("unexpected argument") && host.err().contains("--dry-run"),
                "{}",
                host.err()
            );
        });
    }

    /// A `gamma.toml` selection key reaches a discovery command.
    ///
    /// `list mutators` narrows to what the file selects, which is only possible if the `List` arm
    /// folds the file's `mutators` in with `apply_selection` before listing. Drop that call and the
    /// default family leaks through, marking `relational.lt_to_gt` enabled again — so this is a
    /// direct, behavioural pin on the arm rather than an inspection of its source.
    #[test]
    fn a_config_selection_key_narrows_a_listing() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-config-list-", Some("mutators = [\"relational.lt_to_le\"]\n"));
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(&mut host, ["cargo-gamma", "gamma", "list", "mutators", "--json", "--dir", &root]);
            assert_eq!(code, EXIT_OK, "{}", host.err());

            let entries: Vec<Value> = from_str(&host.out()).expect("the listing is JSON");
            let enabled = |name: &str| {
                entries
                    .iter()
                    .find(|entry| entry["name"] == name)
                    .and_then(|entry| entry["enabled"].as_bool())
            };

            assert_eq!(enabled("relational.lt_to_le"), Some(true), "{}", host.out());
            assert_eq!(enabled("relational.lt_to_gt"), Some(false), "{}", host.out());
        });
    }

    /// Commands that still perform discovery fold `gamma.toml` selection keys in; state-only
    /// promotion accepts no selection flags, and `explain` deliberately does not use the file.
    ///
    /// A `packages` key in the file, together with `--workspace` on the command line, is a
    /// contradiction that only `apply_selection` (through `validate_effective`) catches — clap sees
    /// only the flag. So a command that reaches that diagnostic is one that folded the file's
    /// selection in, and one that runs clean is one that did not. Removing `apply_selection` from
    /// the `list` or `unsuppress` arm, or adding it to `explain`, flips exactly one of these
    /// assertions. It stops at the merge, before any build, so it stays a cheap unit test.
    #[test]
    fn only_the_discovery_commands_apply_config_selection() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-config-selection-", Some("packages = [\"subject\"]\n"));
            let root = dir.path().to_string_lossy().into_owned();

            for command in ["list", "unsuppress"] {
                let mut host = crate::testing::Sink::default();
                let code = run(&mut host, ["cargo-gamma", "gamma", command, "--workspace", "--dir", &root]);

                assert_eq!(code, EXIT_USAGE, "`{command}` did not fold in the file's selection: {}", host.err());
                assert!(host.err().contains("packages"), "`{command}`: {}", host.err());
                assert!(host.err().contains("workspace"), "`{command}`: {}", host.err());
            }

            let mut host = crate::testing::Sink::default();
            let code = run(&mut host, ["cargo-gamma", "gamma", "hints", "--dir", &root]);
            assert_eq!(code, EXIT_OK, "hints unexpectedly performed discovery: {}", host.err());

            // `explain` resolves a named subject, not a selection, so the file never reaches it and
            // the whole `relational` family is still explained.
            let mut host = crate::testing::Sink::default();
            let code = run(&mut host, ["cargo-gamma", "gamma", "explain", "relational"]);

            assert_eq!(code, EXIT_OK, "explain applied config selection: {}", host.err());
            assert!(host.out().contains("relational.lt_to_le"), "{}", host.out());
            assert!(host.out().contains("relational.lt_to_gt"), "{}", host.out());
        });
    }

    /// An unsatisfiable shard has to be caught before the run does anything, which for `run` means
    /// before the build and before this process would relaunch itself into a cgroup.
    #[test]
    fn a_run_with_an_impossible_shard_stops_before_it_builds() {
        crate::notes::alone(|| {
            let dir = crate_dir("dispatch-shard-run-", Some("[shard]\ncount = 2\n"));
            let root = dir.path().to_string_lossy().into_owned();
            let mut host = crate::testing::Sink::default();

            let code = run(&mut host, ["cargo-gamma", "gamma", "run", "--dir", &root, "--shard-index", "9"]);

            assert_eq!(code, EXIT_USAGE, "{}", host.out());
            assert!(host.err().contains("out of range"), "{}", host.err());
        });
    }

    /// The whole point of the shell scripts is that they reach the results stream.
    #[test]
    fn completions_are_dispatched_to_the_results_stream() {
        crate::notes::alone(|| {
            let mut host = crate::testing::Sink::default();

            let code = run(&mut host, ["cargo-gamma", "gamma", "completions", "bash"]);

            assert_eq!(code, EXIT_OK);
            assert!(host.out().contains("cargo-gamma"), "{}", host.out());
        });
    }

    /// A diagnostic raised from below the output seam still comes out through the `Host`.
    ///
    /// This is what the seam buys: the two places that have something to say and no `Host` in reach
    /// — the cargo command line being assembled, and a verdict being reached on a worker thread —
    /// — would otherwise write to `stderr` themselves, bypassing the colour, the width and the
    /// progress display that everything else respects, and staying invisible to a test like this one.
    #[test]
    fn a_note_raised_below_the_seam_is_said_through_the_host() {
        crate::notes::alone(|| {
            let mut host = crate::testing::Sink::default();

            crate::notes::note("something worth saying");

            say_notes(&mut host, Styler::new(false));

            assert!(host.err().contains("something worth saying"), "{}", host.err());
            assert!(host.err().contains("warning"), "{}", host.err());
            assert!(host.out().is_empty(), "a diagnostic reached the results stream: {}", host.out());
        });
    }

    /// Every note is said, not only the first: they describe different events.
    #[test]
    fn every_pending_note_is_said() {
        crate::notes::alone(|| {
            let mut host = crate::testing::Sink::default();

            crate::notes::note("the first");
            crate::notes::note("the second");

            say_notes(&mut host, Styler::new(false));

            assert_eq!(host.err().lines().count(), 2, "{}", host.err());
        });
    }

    /// Saying them is what hands them over, so a second command does not repeat the first's.
    #[test]
    fn a_note_is_said_once_and_not_again_by_the_next_command() {
        crate::notes::alone(|| {
            let mut first = crate::testing::Sink::default();
            let mut second = crate::testing::Sink::default();

            crate::notes::note("said once");

            say_notes(&mut first, Styler::new(false));
            say_notes(&mut second, Styler::new(false));

            assert!(first.err().contains("said once"), "{}", first.err());
            assert!(second.err().is_empty(), "{}", second.err());
        });
    }

    #[test]
    fn concurrent_hosts_receive_only_the_notes_from_their_own_runs() {
        let first = crate::notes::Run::new();
        let second = crate::notes::Run::new();
        let ready = Barrier::new(2);

        std::thread::scope(|scope| {
            let first = first.clone();
            let first_ready = &ready;
            let left = scope.spawn(move || {
                let _notes = crate::notes::enter(Some(&first));
                let mut host = TestSink::default();

                crate::notes::note("first run");
                let _ready = first_ready.wait();
                say_notes(&mut host, Styler::new(false));

                String::from_utf8(host.err).expect("note output is UTF-8")
            });

            let second = second.clone();
            let second_ready = &ready;
            let right = scope.spawn(move || {
                let _notes = crate::notes::enter(Some(&second));
                let mut host = TestSink::default();

                crate::notes::note("second run");
                let _ready = second_ready.wait();
                say_notes(&mut host, Styler::new(false));

                String::from_utf8(host.err).expect("note output is UTF-8")
            });

            let left = left.join().expect("first run");
            let right = right.join().expect("second run");

            assert!(left.contains("first run"), "{left}");
            assert!(!left.contains("second run"), "{left}");
            assert!(right.contains("second run"), "{right}");
            assert!(!right.contains("first run"), "{right}");
        });
    }

    /// A run with nothing to add says nothing, rather than an empty label on an empty line.
    #[test]
    fn a_command_that_raised_no_note_writes_nothing() {
        crate::notes::alone(|| {
            let mut host = crate::testing::Sink::default();

            say_notes(&mut host, Styler::new(false));

            assert!(host.err().is_empty(), "{}", host.err());
        });
    }

    #[test]
    fn cargos_inserted_argument_is_stripped() {
        let normalized = normalize(["cargo-gamma", "gamma", "list"]);

        assert_eq!(normalized, vec!["cargo-gamma", "list", "mutants"]);
    }

    #[test]
    fn direct_list_invocation_defaults_to_mutants() {
        let normalized = normalize(["cargo-gamma", "list"]);

        assert_eq!(normalized, vec!["cargo-gamma", "list", "mutants"]);
    }

    #[test]
    fn only_the_second_argument_named_gamma_is_stripped() {
        let normalized = normalize(["cargo-gamma", "list", "gamma"]);

        assert_eq!(normalized, vec!["cargo-gamma", "list", "mutants", "gamma"]);
    }

    #[test]
    fn an_empty_argument_list_does_not_panic() {
        assert_eq!(normalize(Vec::<String>::new()).len(), 0);
    }

    #[test]
    fn a_bare_invocation_implies_run() {
        assert_eq!(normalize(["cargo-gamma", "gamma"]), vec!["cargo-gamma", "run"]);
    }

    #[test]
    fn a_leading_option_implies_run() {
        // The top level accepts no options of its own beyond the one global, so an option here can
        // only have been meant for `run`.
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "--mutators", "relational"]),
            vec!["cargo-gamma", "run", "--mutators", "relational"]
        );
    }

    #[test]
    fn a_named_subcommand_is_not_second_guessed() {
        for command in ["run", "list", "explain", "suppress", "merge", "help"] {
            let expected = if command == "list" {
                vec!["cargo-gamma", "list", "mutants"]
            } else {
                vec!["cargo-gamma", command]
            };
            assert_eq!(normalize(["cargo-gamma", "gamma", command]), expected);
        }
    }

    #[test]
    fn list_help_stays_at_the_mode_overview() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "list", "--help"]),
            vec!["cargo-gamma", "list", "--help"]
        );
    }

    #[test]
    fn a_value_named_list_is_not_rewritten_as_the_list_command() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "explain", "list"]),
            vec!["cargo-gamma", "explain", "list"]
        );
    }

    #[test]
    fn list_after_a_global_option_still_defaults_to_mutants() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "--color", "never", "list"]),
            vec!["cargo-gamma", "--color", "never", "list", "mutants"]
        );
    }

    #[test]
    fn a_misspelled_subcommand_is_left_for_clap_to_diagnose() {
        // Wrapping it in `run` would turn "did you mean `merge`?" into an unexpected-value error
        // about a subcommand the user did name.
        assert_eq!(normalize(["cargo-gamma", "gamma", "mrege"]), vec!["cargo-gamma", "mrege"]);
    }

    #[test]
    fn help_and_version_stay_at_the_top_level() {
        for flag in ["-h", "--help", "-V", "--version"] {
            assert_eq!(normalize(["cargo-gamma", "gamma", flag]), vec!["cargo-gamma", flag]);
        }
    }

    #[test]
    fn a_global_option_before_a_subcommand_is_stepped_over() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "--color", "never", "merge", "a.json"]),
            vec!["cargo-gamma", "--color", "never", "merge", "a.json"]
        );
    }

    #[test]
    fn a_run_only_option_is_not_treated_as_global() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "--progress=never", "merge", "a.json"]),
            vec!["cargo-gamma", "run", "--progress=never", "merge", "a.json"]
        );
    }

    #[test]
    fn a_global_option_before_no_subcommand_still_implies_run() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "--color", "never", "--mutators", "stmt"]),
            vec!["cargo-gamma", "run", "--color", "never", "--mutators", "stmt"]
        );
    }

    #[test]
    fn a_dangling_global_option_does_not_panic() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "--color"]),
            vec!["cargo-gamma", "run", "--color"]
        );
    }

    #[test]
    fn a_global_option_with_value_before_run_options_still_implies_run() {
        assert_eq!(
            normalize(["cargo-gamma", "gamma", "--progress=never", "--mutators", "relational"]),
            vec!["cargo-gamma", "run", "--progress=never", "--mutators", "relational"]
        );
    }
}
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod normalization_regressions {
    use super::*;
    #[test]
    fn survivor_global_equals_options_and_every_explicit_list_mode_keep_their_argument_positions() {
        for mode in ["mutants", "files", "mutators", "presets"] {
            for prefix in [
                vec!["cargo-gamma"],
                vec!["cargo-gamma", "--color=never"],
                vec!["cargo-gamma", "--color", "never"],
            ] {
                let mut input = prefix;
                input.extend(["list", mode]);
                let expected = input.iter().map(OsString::from).collect::<Vec<_>>();
                assert_eq!(normalize(input), expected);
            }
        }
        for (args, expected) in [
            (vec!["cargo-gamma"], None),
            (vec!["cargo-gamma", "--color=never"], None),
            (vec!["cargo-gamma", "--color=never", "list"], Some(2)),
            (vec!["cargo-gamma", "--color=always", "--color=never", "list"], Some(3)),
            (vec!["cargo-gamma", "--colorful=never", "list"], Some(1)),
        ] {
            let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            assert_eq!(subcommand_index(&args), expected);
        }
        for (args, expected) in [
            (vec!["--color=never", "--jobs", "2"], true),
            (vec!["--color=never", "merge"], false),
            (vec!["--color=never", "--help"], false),
            (vec!["--colorxnever", "merge"], true),
        ] {
            assert_eq!(implies_run(&args.into_iter().map(OsString::from).collect::<Vec<_>>()), expected);
        }
    }
}
