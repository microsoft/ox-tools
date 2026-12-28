// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The subcommands, and the argument parsing that reaches them.

mod baseline;
mod check;
mod cli;
mod color_mode;
mod completions;
mod config_command;
mod dict;
mod fix;
mod layers;
mod lsp;
mod outcome;
mod report_outputs;
mod selection;
mod syntaxes;
mod vocab;
pub(crate) mod why;

pub use cli::{Cli, CommonArgs, dispatch, main};
pub use color_mode::ColorMode;
pub use layers::layers_for;
pub use outcome::{EXIT_FAILURE, Outcome};
