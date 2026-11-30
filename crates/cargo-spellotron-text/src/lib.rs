// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![forbid(unsafe_code, reason = "source ranges and bounded text distance need no raw memory access")]

//! This crate is an internal implementation detail of
//! [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron). It holds the byte spans and
//! bounded text distance shared by the other Spellotron crates.
//!
//! Do not depend on it directly. Its API may change incompatibly without notice; it is published
//! only so that `cargo-spellotron` can be installed through crates.io.

#![doc(hidden)]

mod distance;
mod span;

pub use distance::edits;
pub use span::Span;

/// This crate's package version, which persistent caches use to separate its releases.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
