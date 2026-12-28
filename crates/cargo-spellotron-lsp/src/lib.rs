// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! This crate is an internal implementation detail of
//! [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron). It holds the Language Server
//! Protocol session: open documents, protocol dispatch, diagnostics, and code actions.
//!
//! Do not depend on it directly. Its API may change incompatibly without notice; it is published
//! only so that `cargo-spellotron` can be installed through crates.io.

#![doc(hidden)]
#![forbid(unsafe_code, reason = "a language server has no business dereferencing raw pointers")]

mod analyzer;
mod documents;
mod error;
mod loader;
mod server;
mod text_index;

pub use analyzer::{Analyzer, ConfigExclusion, HoverExplanation, Insertion, Issue, IssueKind, IssueSeverity, RememberError};
pub use documents::{Documents, IntoIter as DocumentsIntoIter, Iter as DocumentsIter, IterMut as DocumentsIterMut};
pub use error::{InitializeError, ServeError};
pub use loader::{DocumentLoadError, DocumentLoader, NativeDocumentLoader};
pub use server::{IGNORE_SESSION_COMMAND, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND, SOURCE, Server, path_of};
pub use text_index::TextIndex;
