// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![doc(hidden)]
#![cfg_attr(docsrs, feature(doc_cfg))]

//! Shared wire and storage contracts for cargo-aprz.

mod identifiers;
mod paths;
mod payloads;
mod storage;
mod wire;

pub use identifiers::{CrateVersionKey, RepoSpec, RepoSpecError, canonical_crate_name_key, canonical_semver_version_key};
pub use paths::{code_url_path, coverage_url_path, crate_url_path, docs_url_path, git_url_path, hosting_url_path, version_url_path};
pub use payloads::{
    AdvisoryCountsPayload, CodePayload, CoveragePayload, CrateCatalogPayload, DocsPayload, GitPayload, HostingIssuePayload, HostingPayload,
    HostingPullRequestPayload, MonthlyDownloadsPayload, OwnerPayload, OwnerPayloadKind, VersionCatalogPayload,
};
pub use storage::{
    ArtifactKind, CatalogBlobKind, artifact_blob_path, catalog_generation_blob_path, catalog_manifest_blob_path, decode_storage_key,
    encode_storage_key,
};
pub use wire::{ArtifactEnvelope, Status, StatusEnvelope};
