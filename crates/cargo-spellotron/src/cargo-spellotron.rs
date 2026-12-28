// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A fast spell checker for source code, with automatic fixes and a language server.
//!
//! Spellotron checks the parts of a project that people read: comments, documentation
//! comments, Markdown and other prose files, and, if you ask, string literals and identifiers.
//! It understands more than 35 languages and file formats, splits names like `getUserId` into
//! words, and ignores code in backticks, URLs, paths, and acronyms, so it reports misspellings
//! rather than noise.
//!
//! ```text
//! typo: `recieve` is a known misspelling of `receive`
//!   --> src/mailbox.rs:42:25
//!    |
//! 42 |     /// Blocks until we recieve a message.
//!    |                         ^^^^^^^ write: receive
//!
//! spelling: `handlr` is not in the dictionary
//!   --> src/mailbox.rs:57:12
//!    |
//! 57 |     // The handlr runs once per message.
//!    |            ^^^^^^ did you mean: handler, handle
//! ```
//!
//! # Install
//!
//! ```console
//! $ cargo install cargo-spellotron --locked
//! ```
//!
//! This installs two commands that behave identically: `cargo spellotron` and the standalone
//! `spellotron`. An American English dictionary is built in, so there is nothing else to
//! install.
//!
//! # Quick start
//!
//! ```console
//! $ spellotron check                  # report misspellings in the current project
//! $ spellotron fix --certain          # apply corrections that need no human judgment
//! $ spellotron fix --interactive      # choose between suggestions one at a time
//! $ spellotron baseline               # accept today's findings and fail only on new ones
//! $ spellotron config init            # write a documented spellotron.toml
//! ```
//!
//! # Highlights
//!
//! - **Safe automatic fixes.** `spellotron fix` corrects known typos in place, previews
//!   changes as a patch with `--diff`, and never leaves a file half edited.
//! - **Incremental adoption.** A committed baseline, or `--in-diff` with a pull request's
//!   diff, lets an existing project fail only on new misspellings.
//! - **Your vocabulary.** Project word lists, built-in vocabularies for common programming
//!   domains, and support for other languages' Hunspell dictionaries.
//! - **Editor integration.** `spellotron lsp` is a language server that underlines misspellings
//!   as you type and offers suggestions as quick fixes, using the same configuration as CI.
//! - **CI-ready reports.** GitHub annotations, SARIF for code scanning, JSON, and XML test
//!   reports, with distinct exit codes for "found misspellings" and "could not run".
//!
//! # Learn more
//!
//! - [User guide](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/guide.md):
//!   getting started, configuration, editors, and CI
//! - [Command-line reference](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/CMDLINE.md)
//! - [Configuration reference](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/CONFIG.md)
//! - [Editor setup](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/EDITORS.md)

#![forbid(unsafe_code, reason = "a spell checker has no business dereferencing raw pointers")]

// Install mimalloc as the global allocator on all native targets. The C-compiled allocator lives
// only in this binary crate; the library graph remains pure Rust and portable.
#[cfg(all(not(miri), not(target_arch = "wasm32")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod entry;
mod terminal;

use std::process::ExitCode;

fn main() -> ExitCode {
    entry::run()
}
