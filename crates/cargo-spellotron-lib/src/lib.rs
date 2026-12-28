// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! This crate is an internal implementation detail of
//! [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron). It implements the `spellotron`
//! command, so that the tool's behavior can be tested without spawning a process.
//!
//! Do not depend on it directly. Its API may change incompatibly without notice; it is published
//! only so that `cargo-spellotron` can be installed through crates.io.

#![doc(hidden)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![forbid(unsafe_code, reason = "a spell checker has no business dereferencing raw pointers")]

pub mod baseline;
pub mod builtin;
pub(crate) mod catalog;
pub mod commands;
pub(crate) mod commit;
pub mod config;
pub(crate) mod corrections;
pub(crate) mod dictionary;
pub(crate) mod diff;
pub(crate) mod discover;
pub mod engine;
pub(crate) mod findings_cache;
pub(crate) mod fix;
pub mod host;
pub(crate) mod install;
pub(crate) mod links;
pub(crate) mod path;
pub mod patterns;
pub(crate) mod persist;
pub mod profile;
pub(crate) mod project_root;
pub mod report;
pub(crate) mod run;
pub(crate) mod sanitize;
pub mod variants;
pub(crate) mod views;
pub mod vocabulary;
pub(crate) mod vocabulary_catalog;
pub(crate) mod vocabulary_install;
pub(crate) mod word_list;
pub(crate) mod workspace;

mod error;

#[cfg(test)]
mod editor_tests;
#[cfg(test)]
mod test_links;

pub use error::{Error, IoOperation};
