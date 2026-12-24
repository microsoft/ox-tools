// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Catalog ingestion role startup.

use crate::config::IngestOptions;

/// Retains validated ingest filters at the role boundary for the later publisher.
pub(crate) fn run(_options: &IngestOptions) {}
