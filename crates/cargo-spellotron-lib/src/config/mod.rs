// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Where the settings come from, and which one wins.
//!
//! Settings are grouped by the question they answer — *which dictionary*, *which files*, *what to
//! check* — and share one precedence rule. The tool reports which layer won for every setting.

#[expect(
    clippy::module_inception,
    reason = "the file holds the module's eponymous significant type, `Config`, per the one-type-per-file convention"
)]
mod config;
mod file;
#[cfg(test)]
pub(crate) mod harness;
mod manifest;
pub mod raw;
pub(crate) mod render;
mod resolve;
mod source;
mod user;

pub use config::Config;
#[cfg(test)]
pub(crate) use file::find_project_file_with;
pub use file::{FILE_NAME, find_project_file, layers_for, parse, read, template};
pub use manifest::{MANIFEST_NAME, manifest_layers};
pub use raw::RawConfig;
pub use resolve::{Explanation, Layers, Resolved};
pub(crate) use resolve::{OverrideKey, ResolutionPlan};
pub use source::Source;
pub use user::{USER_WORDS, user_file, user_words_layer, user_words_path};
