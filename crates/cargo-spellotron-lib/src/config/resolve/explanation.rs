// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::config::source::Source;

/// One resolved setting, and the layer that decided it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    /// The setting, written as it would be in a configuration file.
    pub key: &'static str,

    /// The value that won, rendered as it would be written.
    pub value: String,

    /// Who set it.
    pub source: Source,
}
