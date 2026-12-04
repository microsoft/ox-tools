// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::explanation::Explanation;
use crate::config::config::Config;

/// A resolved configuration together with the account of how it got that way.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The settings in force.
    pub config: Config,

    /// One entry per setting, in the order they appear in a configuration file.
    pub explanations: Vec<Explanation>,
}
