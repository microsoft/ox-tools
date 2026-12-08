// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;

use clap::ValueEnum;

use crate::host::Host;

/// When terminal styling should be used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorMode {
    /// Always use colors.
    Always,

    /// Never use colors.
    Never,

    /// Use colors when output is connected to a capable terminal.
    #[default]
    Auto,
}

impl ColorMode {
    pub(crate) fn requested(args: &[OsString]) -> Self {
        let mut arguments = args.iter().map(OsString::as_os_str);
        while let Some(argument) = arguments.next() {
            if argument == "--" {
                break;
            }
            if argument == "--color" {
                return arguments.next().and_then(Self::parse).unwrap_or_default();
            }
            if let Some(value) = argument.to_str().and_then(|argument| argument.strip_prefix("--color=")) {
                return Self::parse(OsStr::new(value)).unwrap_or_default();
            }
        }

        Self::default()
    }

    pub(crate) const fn enabled(self, detected: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => detected,
        }
    }

    fn parse(value: &OsStr) -> Option<Self> {
        match value.to_str() {
            Some("always") => Some(Self::Always),
            Some("never") => Some(Self::Never),
            Some("auto") => Some(Self::Auto),
            _ => None,
        }
    }
}

pub(crate) struct ColorHost<'a> {
    host: &'a mut dyn Host,
    color: bool,
}

impl<'a> ColorHost<'a> {
    pub(crate) fn new(host: &'a mut dyn Host, mode: ColorMode) -> Self {
        let color = mode.enabled(host.use_color());
        Self { host, color }
    }
}

impl Host for ColorHost<'_> {
    fn out(&mut self) -> &mut dyn io::Write {
        self.host.out()
    }

    fn err(&mut self) -> &mut dyn io::Write {
        self.host.err()
    }

    // #[gamma::skip(fn_value.none, tag = "equivalent", reason = "No production reporter or command reads Host::terminal_width; all remaining calls are Host implementations or tests. ColorHost's forwarded width is therefore unobserved by the application.")]
    fn terminal_width(&self) -> Option<usize> {
        self.host.terminal_width()
    }

    fn use_color(&self) -> bool {
        self.color
    }

    fn ask(&mut self) -> io::Result<Option<String>> {
        self.host.ask()
    }

    // #[gamma::skip(fn_value.ok, tag = "outofmem", reason = "An endless stream of identical choices keeps interactive prompts asking forever, buffering their output until memory runs out. The selector also covers the Ok(None) variant, which end-of-input tests otherwise kill.")]
    fn choose(&mut self) -> io::Result<Option<String>> {
        self.host.choose()
    }

    fn cache_directory(&self) -> Option<PathBuf> {
        self.host.cache_directory()
    }

    fn lock_directory(&self) -> Option<PathBuf> {
        self.host.lock_directory()
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    use super::{ColorHost, ColorMode};
    use crate::host::{BufferHost, Host as _};

    #[test]
    fn explicit_modes_override_terminal_detection() {
        assert!(ColorHost::new(&mut BufferHost::new(), ColorMode::Always).use_color());
        assert!(!ColorHost::new(&mut BufferHost::new().with_color(true), ColorMode::Never).use_color());
    }

    #[test]
    fn automatic_mode_preserves_terminal_detection() {
        assert!(!ColorHost::new(&mut BufferHost::new(), ColorMode::Auto).use_color());
        assert!(ColorHost::new(&mut BufferHost::new().with_color(true), ColorMode::Auto).use_color());
    }

    #[test]
    fn a_color_flag_after_the_separator_is_an_operand_rather_than_an_option() {
        let args = ["spellotron", "--", "--color", "always"].map(OsString::from);

        assert_eq!(ColorMode::requested(&args), ColorMode::Auto);
    }

    #[test]
    fn an_explicit_automatic_request_is_understood() {
        assert_eq!(ColorMode::parse(OsStr::new("auto")), Some(ColorMode::Auto));
    }

    #[test]
    fn the_wrapped_hosts_lock_directory_is_shared() {
        let mut inner = BufferHost::new().with_lock_directory("shared-locks");

        assert_eq!(
            ColorHost::new(&mut inner, ColorMode::Never).lock_directory(),
            Some(PathBuf::from("shared-locks"))
        );
    }
}
