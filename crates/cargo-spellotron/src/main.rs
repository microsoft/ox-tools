// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The standalone `spellotron` command.
//!
//! `spellotron` behaves exactly like `cargo spellotron`, but runs without Cargo. See the
//! [user guide](https://github.com/microsoft/ox-tools/blob/main/crates/cargo-spellotron/docs/guide.md)
//! for how to use it.

#![forbid(unsafe_code, reason = "a spell checker has no business dereferencing raw pointers")]

// Install mimalloc as the global allocator on all native targets. The C-compiled allocator lives
// only in this binary crate; the checking library graph remains pure Rust and portable.
#[cfg(all(not(miri), not(target_arch = "wasm32")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod terminal;

mod entry;

use std::process::ExitCode;

fn main() -> ExitCode {
    entry::run()
}
