// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![forbid(
    unsafe_code,
    reason = "this crate reads borrowed text and reports byte ranges into it; there is nothing here that a raw pointer would make faster than the compiler already does"
)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

//! This crate is an internal implementation detail of
//! [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron). It finds the comments,
//! documentation, literals, and declared names in source files.
//!
//! Do not depend on it directly. Its API may change incompatibly without notice; it is published
//! only so that `cargo-spellotron` can be installed through crates.io.

#![doc(hidden)]

mod extraction;
mod language;
mod outline;
mod scanner;
mod segment;
mod suppressions;
mod syntax;

pub use extraction::{extract, extract_into};
pub use language::Language;
pub use outline::{MarkdownLink, MarkdownOutline, markdown_outline};
pub use segment::{Segment, SegmentKind};
pub use suppressions::Suppressions;

/// This crate's package version, which persistent caches use to separate its releases.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
