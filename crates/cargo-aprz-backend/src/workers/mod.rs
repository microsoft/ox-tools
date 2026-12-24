// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Queue worker role startup.

pub(crate) mod refresh_sweep;

use crate::config::WorkerOptions;

/// Retains validated worker selection at the role boundary for the later dispatcher.
pub(crate) fn run(_options: &WorkerOptions) {}
