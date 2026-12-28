// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The real world the binary runs in.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufWriter, IsTerminal as _, Read, Write};
use std::path::PathBuf;

use cargo_spellotron_lib::host::{self, Host};
use crossterm::ExecutableCommand as _;
use crossterm::cursor::{Hide, Show};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use terminal_size::{Height, Width, terminal_size};

/// The real world: the process's own streams, and whatever terminal is attached to them.
pub struct Terminal {
    out: Output,
    err: io::Stderr,
    input: io::Stdin,
    width: Option<usize>,
    color: bool,
}

/// Stdout that is block-buffered when the output is not a terminal and line-passed when it is.
///
/// Interactive prompts must reach the terminal immediately, so a terminal gets the bare handle.
/// Redirected and piped output batches small writes into larger ones, reducing the syscall count
/// on large finding sets without changing the bytes produced.
enum Output<W: Write = io::Stdout> {
    Direct(W),
    Buffered(BufWriter<W>),
}

impl<W: Write> Output<W> {
    fn new(raw: W, is_terminal: bool) -> Self {
        if is_terminal {
            Self::Direct(raw)
        } else {
            Self::Buffered(BufWriter::new(raw))
        }
    }

    const fn is_terminal(&self) -> bool {
        matches!(self, Self::Direct(_))
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Direct(out) => out.write(buf),
            Self::Buffered(out) => out.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Direct(out) => out.flush(),
            Self::Buffered(out) => out.flush(),
        }
    }
}

impl Terminal {
    /// Inspects the environment once, so that every later decision is consistent.
    pub fn new() -> Self {
        let raw = io::stdout();
        let is_terminal = raw.is_terminal();

        Self::with_capabilities(
            raw,
            // #[gamma::skip(bool_expr.negate, tag = "native-boundary", reason = "This is the live stdout terminal probe; with_capabilities covers both answers, but distinguishing this call-site argument requires controlling whether the real process stdout is a console.")]
            is_terminal,
            terminal_width,
            no_color,
        )
    }

    fn with_capabilities(
        raw: io::Stdout,
        is_terminal: bool,
        terminal_width: impl FnOnce() -> Option<usize>,
        no_color: impl FnOnce() -> bool,
    ) -> Self {
        let (width, color) = capabilities(is_terminal, terminal_width, no_color);
        Self {
            width,
            color,
            out: Output::new(raw, is_terminal),
            err: io::stderr(),
            input: io::stdin(),
        }
    }

    /// Pushes out anything still buffered.
    ///
    /// Done explicitly rather than left to a destructor, because a flush that fails while the
    /// process is exiting is silently discarded, and losing the last line of a report is exactly
    /// the sort of thing nobody manages to reproduce.
    // #[gamma::skip(fn_value.ok, tag = "native-boundary", reason = "This bridge flushes process-owned stdout/stderr; distinguishing an unconditional Ok requires failure in those actual streams, outside the injected flush_streams seam.")]
    pub fn flush(&mut self) -> io::Result<()> {
        flush_streams(&mut self.out, &mut self.err)
    }
}

fn flush_streams(out: &mut dyn Write, err: &mut dyn Write) -> io::Result<()> {
    let out_result = out.flush();
    let err_result = err.flush();

    out_result.and(err_result)
}

impl Host for Terminal {
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }

    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }

    fn terminal_width(&self) -> Option<usize> {
        self.width
    }

    fn use_color(&self) -> bool {
        self.color
    }

    // #[gamma::skip(fn_value.ok, bool_expr.negate, tag = "native-boundary", reason = "This bridge reads the real process stdin; the ask helper covers prompts with injected readers, but distinguishing these results requires a console-attached stdin.")]
    fn ask(&mut self) -> io::Result<Option<String>> {
        ask(&mut self.out, &mut self.input.lock(), self.input.is_terminal())
    }

    // #[gamma::skip(fn_value.ok, bool_expr.negate, tag = "native-boundary", reason = "This bridge reads the real process stdin in console raw mode; the choose helper covers keys with injected readers and modes, but distinguishing these results requires a real console.")]
    fn choose(&mut self) -> io::Result<Option<String>> {
        let hide_cursor = self.out.is_terminal();
        let is_terminal = self.input.is_terminal();
        choose(&mut self.out, &mut self.input, is_terminal, || InputMode::enter(hide_cursor))
    }

    // #[gamma::skip(fn_value.none, tag = "native-boundary", reason = "This bridge returns the real user cache directory, which tests must not read or write; library tests inject their own directory through BufferHost.")]
    fn cache_directory(&self) -> Option<PathBuf> {
        host::user_cache_directory()
    }

    // #[gamma::skip(fn_value.none, fn_value.some_default, tag = "native-boundary", reason = "This bridge returns the real user cache directory, which tests must not lock in; library tests inject their own directory through BufferHost.")]
    fn lock_directory(&self) -> Option<PathBuf> {
        host::user_cache_directory()
    }
}

fn capabilities(is_terminal: bool, width: impl FnOnce() -> Option<usize>, no_color: impl FnOnce() -> bool) -> (Option<usize>, bool) {
    (if is_terminal { width() } else { None }, is_terminal && !no_color())
}

fn ask(out: &mut impl Write, input: &mut impl BufRead, is_terminal: bool) -> io::Result<Option<String>> {
    // Whatever is about to be read was prompted for, and the prompt is still sitting in the
    // output buffer if it did not end in a newline, which is exactly how a prompt is written.
    out.flush()?;

    if !is_terminal {
        return Ok(None);
    }

    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }

    Ok(Some(
        line.trim_end_matches(
            // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A char-array pattern matches any member, so trimming with the same two terminators in either order removes the same suffix.")]
            ['\r', '\n'],
        )
        .to_owned(),
    ))
}

fn choose<G>(
    out: &mut impl Write,
    input: &mut impl Read,
    is_terminal: bool,
    enter: impl FnOnce() -> io::Result<G>,
) -> io::Result<Option<String>> {
    out.flush()?;

    if !is_terminal {
        return Ok(None);
    }

    let input_mode = enter()?;
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "The initial byte is never observed: read_exact overwrites the whole one-byte buffer before Ok is matched, and the error arms do not read it.")]
    let mut byte = [0_u8; 1];
    let choice = match input.read_exact(&mut byte) {
        Ok(()) => match byte[0] {
            3 | 4 | 27 => None,
            byte if byte.is_ascii_graphic() => Some(char::from(byte).to_string()),
            // Enter and every other non-graphic key choose the default.
            _ => Some(String::new()),
        },
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => None,
        Err(error) => {
            drop(input_mode);
            return Err(error);
        }
    };
    drop(input_mode);

    Ok(choice)
}

struct InputMode<C: FnMut(bool) = fn(bool)> {
    cursor_hidden: bool,
    cleanup: C,
}

impl InputMode {
    // #[gamma::skip(parameter.default_shadow, tag = "native-boundary", reason = "This bridge enters the real process console; enter_with and enter_mode cover injected actions, but cannot distinguish a defaulted cursor flag at this native call site.")]
    fn enter(hide_cursor: bool) -> io::Result<Self> {
        Self::enter_with(
            // #[gamma::skip(bool_expr.negate, tag = "native-boundary", reason = "This bridge enters the real process console; enter_with and enter_mode cover injected actions, but cannot distinguish this native call-site argument.")]
            hide_cursor,
            |hide_cursor| {
                // #[gamma::skip(bool_expr.negate, tag = "native-boundary", reason = "This closure drives the real console raw mode and cursor; enter_mode covers the flag with injected actions, but this native call-site argument is only observable on a real console.")]
                enter_mode(hide_cursor, enable_raw_mode, disable_raw_mode, || {
                    io::stdout().execute(Hide).map(|_| ())
                })
            },
            // #[gamma::skip(bool_expr.negate, call.replace_with_default, tag = "native-boundary", reason = "This cleanup restores the real console raw mode and cursor; leave_mode covers the flag with injected actions, but skipping or inverting this native call is only observable on a real console.")]
            |cursor_hidden| leave_mode(cursor_hidden, disable_raw_mode, || io::stdout().execute(Show).map(|_| ())),
        )
    }
}

impl<C: FnMut(bool)> InputMode<C> {
    fn enter_with(hide_cursor: bool, enter: impl FnOnce(bool) -> io::Result<()>, cleanup: C) -> io::Result<Self> {
        enter(hide_cursor)?;
        Ok(Self {
            cursor_hidden: hide_cursor,
            cleanup,
        })
    }
}

impl<C: FnMut(bool)> Drop for InputMode<C> {
    fn drop(&mut self) {
        (self.cleanup)(self.cursor_hidden);
    }
}

fn enter_mode(
    hide_cursor: bool,
    enable: impl FnOnce() -> io::Result<()>,
    disable: impl FnOnce() -> io::Result<()>,
    hide: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    enable()?;
    if hide_cursor && let Err(error) = hide() {
        let _ignored = disable();
        return Err(error);
    }
    Ok(())
}

fn leave_mode(cursor_hidden: bool, disable: impl FnOnce() -> io::Result<()>, show: impl FnOnce() -> io::Result<()>) {
    let _ignored = disable();
    if cursor_hidden {
        let _ignored = show();
    }
}

/// How wide the attached terminal is, if there is one.
// #[gamma::skip(fn_value.none, tag = "native-boundary", reason = "terminal_size probes the real process console; distinguishing a constant None requires an attached console reporting dimensions.")]
fn terminal_width() -> Option<usize> {
    // #[gamma::skip(call.replace_with_default, tag = "native-boundary", reason = "Defaulting the width_of result in terminal_width differs only when the live terminal_size probe returns Some.")]
    // #[gamma::skip(call_result.default, tag = "native-boundary", reason = "Defaulting after the terminal_width native probe differs only for an attached real console with dimensions. Synthetic width_of and capability tests cannot establish the native probe result.")]
    width_of(terminal_size())
}

fn width_of(size: Option<(Width, Height)>) -> Option<usize> {
    size.map(|(Width(width), _)| usize::from(width))
}

/// Whether the environment asks for color to be left off.
///
/// Honors the `NO_COLOR` convention, and the `TERM=dumb` that terminals without capabilities
/// still set. Both are things people set once and expect every tool to respect.
// #[gamma::skip(fn_value.bool_false, fn_value.bool_true, bool_expr.negate, call.replace_with_default, call_result.default, tag = "native-boundary", reason = "This bridge reads the live process environment; color_disabled covers every policy input, but distinguishing this result requires controlling NO_COLOR and TERM in the real process.")]
fn no_color() -> bool {
    no_color_in(|name| env::var_os(name))
}

/// Whether the environment, read through `variable`, asks for color to be left off.
fn no_color_in(variable: impl Fn(&str) -> Option<OsString>) -> bool {
    color_disabled(variable("NO_COLOR").as_deref(), variable("TERM").as_deref())
}

fn color_disabled(no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    no_color.is_some_and(|value| !value.is_empty()) || term.is_some_and(|term| term == "dumb")
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::ffi::{OsStr, OsString};
    use std::io::{self, Write};

    use cargo_spellotron_lib::host::Host as _;
    use terminal_size::{Height, Width};

    use super::{
        InputMode, Output, Terminal, ask, capabilities, choose, color_disabled, enter_mode, flush_streams, leave_mode, no_color_in,
        width_of,
    };

    #[derive(Default)]
    struct Writer {
        bytes: Vec<u8>,
        flushes: usize,
        fail: bool,
    }

    impl Write for Writer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let count = buf.len().min(2);
            self.bytes.extend_from_slice(&buf[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.fail { Err(io::ErrorKind::BrokenPipe.into()) } else { Ok(()) }
        }
    }

    #[test]
    fn output_preserves_partial_writes_buffering_and_flush_errors() {
        let mut direct = Output::new(Writer::default(), true);
        assert!(direct.is_terminal());
        assert_eq!(direct.write(b"abcd").expect("memory write"), 2);
        direct.flush().expect("memory flush");
        let Output::Direct(writer) = &direct else {
            panic!("direct stream");
        };
        assert_eq!(writer.bytes, b"ab");
        assert_eq!(writer.flushes, 1);
        let mut buffered = Output::new(Writer::default(), false);
        assert!(!buffered.is_terminal());
        buffered.write_all(b"abcd").expect("buffered write");
        let Output::Buffered(writer) = &buffered else {
            panic!("buffered stream");
        };
        assert_eq!(writer.get_ref().bytes, [] as [u8; 0]);
        buffered.flush().expect("buffer flush");
        let Output::Buffered(writer) = &buffered else {
            panic!("buffered stream");
        };
        assert_eq!(writer.get_ref().bytes, b"abcd");
        assert_eq!(writer.get_ref().flushes, 1);
        for terminal in [false, true] {
            let mut output = Output::new(
                Writer {
                    fail: true,
                    ..Writer::default()
                },
                terminal,
            );
            assert_eq!(output.flush().expect_err("flush failure").kind(), io::ErrorKind::BrokenPipe);
        }
        let mut output = Output::new(
            Writer {
                fail: true,
                ..Writer::default()
            },
            true,
        );
        assert_eq!(
            output.write(b"x").expect_err("write failure").kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn capabilities_are_lazy_and_respect_color_preferences() {
        assert_eq!(
            capabilities(false, || panic!("no terminal width"), || panic!("no color probe")),
            (None, false)
        );
        assert_eq!(capabilities(true, || Some(93), || false), (Some(93), true));
        assert_eq!(capabilities(true, || None, || true), (None, false));
        for (no_color, term, expected) in [
            (None, None, false),
            (Some(""), None, false),
            (Some("0"), None, true),
            (None, Some("dumb"), true),
            (Some(""), Some("dumb"), true),
            (None, Some(""), false),
            (None, Some("xterm"), false),
            (Some("yes"), Some("xterm"), true),
        ] {
            assert_eq!(color_disabled(no_color.map(OsStr::new), term.map(OsStr::new)), expected);
        }
        let environment = |pairs: &'static [(&str, &str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(known, _value)| *known == name)
                    .map(|(_name, value)| OsString::from(value))
            }
        };
        assert!(!no_color_in(environment(&[])));
        assert!(no_color_in(environment(&[("NO_COLOR", "1")])));
        assert!(no_color_in(environment(&[("TERM", "dumb")])));
        assert!(!no_color_in(environment(&[("TERM", "xterm"), ("COLOR", "1")])));
        assert_eq!(width_of(None), None);
        assert_eq!(width_of(Some((Width(0), Height(42)))), Some(0));
    }

    #[test]
    fn line_input_flushes_trims_only_terminators_and_distinguishes_eof() {
        let mut out = Writer::default();
        let mut input = &b"  a x\0 \r\n\nz\r"[..];
        assert_eq!(ask(&mut out, &mut input, false).expect("not interactive"), None);
        assert_eq!(input, b"  a x\0 \r\n\nz\r");
        assert_eq!(ask(&mut out, &mut input, true).expect("line"), Some("  a x\0 ".into()));
        assert_eq!(ask(&mut out, &mut input, true).expect("empty line"), Some(String::new()));
        assert_eq!(ask(&mut out, &mut input, true).expect("last line"), Some("z".into()));
        assert_eq!(ask(&mut out, &mut input, true).expect("eof"), None);
        assert_eq!(out.flushes, 5);
        let mut out = FlushFails;
        assert_eq!(
            ask(&mut out, &mut &b"x"[..], true).expect_err("flush failure").kind(),
            io::ErrorKind::BrokenPipe
        );
        let mut invalid = &b"\xff\n"[..];
        assert_eq!(
            ask(&mut io::sink(), &mut invalid, true).expect_err("invalid UTF-8").kind(),
            io::ErrorKind::InvalidData
        );
    }

    struct Guard<'a>(&'a Cell<bool>);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    struct Broken;
    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::Other.into())
        }
    }

    #[test]
    fn key_input_decodes_exactly_one_byte_and_always_restores_mode() {
        for byte in 0_u8..=255 {
            let restored = Cell::new(false);
            let bytes = [byte, b'z'];
            let mut input = bytes.as_slice();
            let expected = match byte {
                3 | 4 | 27 => None,
                b'!'..=b'~' => Some(char::from(byte).to_string()),
                _ => Some(String::new()),
            };
            assert_eq!(
                choose(&mut io::sink(), &mut input, true, || Ok(Guard(&restored))).expect("key"),
                expected,
                "byte {byte}"
            );
            assert!(restored.get());
            assert_eq!(input, b"z");
        }
        assert_eq!(
            choose(&mut io::sink(), &mut &b"x"[..], false, || -> io::Result<()> {
                panic!("not interactive")
            })
            .expect("pipe"),
            None
        );
        let restored = Cell::new(false);
        assert_eq!(
            choose(&mut io::sink(), &mut io::empty(), true, || Ok(Guard(&restored))).expect("eof"),
            None
        );
        assert!(restored.get());
        assert_eq!(
            choose(&mut FlushFails, &mut io::empty(), true, || -> io::Result<()> {
                panic!("flush first")
            })
            .expect_err("flush")
            .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            choose(&mut io::sink(), &mut io::empty(), true, || -> io::Result<()> {
                Err(io::ErrorKind::PermissionDenied.into())
            })
            .expect_err("mode")
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        let restored = Cell::new(false);
        assert_eq!(
            choose(&mut io::sink(), &mut Broken, true, || Ok(Guard(&restored)))
                .expect_err("read")
                .kind(),
            io::ErrorKind::Other
        );
        assert!(restored.get());
    }

    #[test]
    fn raw_mode_and_cursor_cleanup_preserve_order_and_original_errors() {
        let events = RefCell::new(Vec::new());
        for hidden in [false, true] {
            events.borrow_mut().clear();
            enter_mode(
                hidden,
                || {
                    events.borrow_mut().push("enable");
                    Ok(())
                },
                || {
                    panic!("no rollback");
                },
                || {
                    events.borrow_mut().push("hide");
                    Ok(())
                },
            )
            .expect("enter");
            leave_mode(
                hidden,
                || {
                    events.borrow_mut().push("disable");
                    Err(io::ErrorKind::Other.into())
                },
                || {
                    events.borrow_mut().push("show");
                    Err(io::ErrorKind::Other.into())
                },
            );
            assert_eq!(
                *events.borrow(),
                if hidden {
                    vec!["enable", "hide", "disable", "show"]
                } else {
                    vec!["enable", "disable"]
                }
            );
        }
        assert_eq!(
            enter_mode(
                true,
                || Err(io::ErrorKind::PermissionDenied.into()),
                || panic!("not entered"),
                || panic!("not entered")
            )
            .expect_err("enable")
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        events.borrow_mut().clear();
        assert_eq!(
            enter_mode(
                true,
                || Ok(()),
                || {
                    events.borrow_mut().push("rollback");
                    Err(io::ErrorKind::Other.into())
                },
                || Err(io::ErrorKind::BrokenPipe.into())
            )
            .expect_err("hide")
            .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(*events.borrow(), ["rollback"]);
    }

    #[test]
    fn host_reports_the_captured_capabilities() {
        for color in [false, true] {
            let terminal = Terminal {
                out: Output::new(io::stdout(), false),
                err: io::stderr(),
                input: io::stdin(),
                width: Some(93),
                color,
            };
            assert_eq!(terminal.terminal_width(), Some(93));
            assert_eq!(terminal.use_color(), color);
        }
    }

    #[test]
    fn stdout_terminal_state_selects_capabilities_and_buffering() {
        let piped = Terminal::with_capabilities(io::stdout(), false, || panic!("no terminal width"), || panic!("no color probe"));
        assert_eq!((piped.width, piped.color, piped.out.is_terminal()), (None, false, false));

        let attached = Terminal::with_capabilities(io::stdout(), true, || Some(93), || false);
        assert_eq!((attached.width, attached.color, attached.out.is_terminal()), (Some(93), true, true));
    }

    #[test]
    fn terminal_dimensions_are_reported_as_a_plain_width() {
        assert_eq!(width_of(Some((Width(120), Height(40)))), Some(120));
    }

    #[test]
    fn input_mode_guard_cleans_up_exactly_the_mode_it_entered() {
        for hidden in [false, true] {
            let entered = Cell::new(None);
            let restored = Cell::new(None);
            let guard = InputMode::enter_with(
                hidden,
                |value| {
                    entered.set(Some(value));
                    Ok(())
                },
                |value| restored.set(Some(value)),
            )
            .expect("mode");
            assert_eq!(entered.get(), Some(hidden));
            assert_eq!(restored.get(), None);
            drop(guard);
            assert_eq!(restored.get(), Some(hidden));
        }
        let error = InputMode::enter_with(true, |_| Err(io::ErrorKind::PermissionDenied.into()), |_| panic!("never entered"))
            .err()
            .expect("failed entry");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    struct FlushFails;

    impl Write for FlushFails {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "injected flush failure"))
        }
    }

    #[test]
    fn a_final_flush_failure_is_observable_on_either_stream() {
        let mut broken = FlushFails;
        let mut sound = io::sink();

        broken.write_all(b"accepted before the flush").expect("writes succeed");
        assert_eq!(
            flush_streams(&mut broken, &mut sound).expect_err("stdout flush fails").kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            flush_streams(&mut sound, &mut broken).expect_err("stderr flush fails").kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
