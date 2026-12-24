// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Public API role startup.

use crate::config::ServeApiOptions;

/// Retains validated API options at the role boundary for the later HTTP implementation.
pub(crate) fn run(_options: &ServeApiOptions) {}
