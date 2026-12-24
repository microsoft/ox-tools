// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Azure Storage adapters and refresh-sweep role startup.

use crate::config::RefreshSweepOptions;

/// Retains validated refresh inputs at the role boundary for the later scanner.
pub(crate) fn run_refresh_sweep(_options: &RefreshSweepOptions) {}
