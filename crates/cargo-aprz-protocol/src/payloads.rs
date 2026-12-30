// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::RepoSpec;

/// Counts of `RustSec` vulnerabilities and warnings at one scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(clippy::struct_field_names, reason = "the field names mirror the serialized advisory count schema")]
pub struct AdvisoryCountsPayload {
    pub low_vulnerability_count: u64,
    pub medium_vulnerability_count: u64,
    pub high_vulnerability_count: u64,
    pub critical_vulnerability_count: u64,
    pub notice_warning_count: u64,
    pub unmaintained_warning_count: u64,
    pub unsound_warning_count: u64,
    pub yanked_warning_count: u64,
}

/// A crate owner's identity and ownership class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerPayload {
    pub login: String,
    pub kind: OwnerPayloadKind,
    pub name: Option<String>,
}

/// The ownership classes emitted by crates.io.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwnerPayloadKind {
    User,
    Team,
}

/// One monthly download observation represented as a civil month and count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonthlyDownloadsPayload {
    pub month: String,
    pub downloads: u64,
}

/// Catalog-owned data for `GET /v1/crates/{name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateCatalogPayload {
    pub name: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub repository: Option<String>,
    pub categories: Vec<String>,
    pub keywords: Vec<String>,
    pub owners: Vec<OwnerPayload>,
    pub monthly_downloads: Vec<MonthlyDownloadsPayload>,
    pub downloads: u64,
    pub dependents: u64,
    pub versions_last_90_days: u64,
    pub versions_last_180_days: u64,
    pub versions_last_365_days: u64,
    pub total_advisories: AdvisoryCountsPayload,
    pub latest_version: String,
    pub catalog_updated_at: i64,
}

/// Catalog-owned data for `GET /v1/crates/{name}/{version}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionCatalogPayload {
    pub name: String,
    pub version: String,
    pub description: String,
    pub homepage: Option<String>,
    pub documentation: Option<String>,
    pub license: String,
    pub rust_version: String,
    pub edition: Option<String>,
    pub features: BTreeMap<String, Vec<String>>,
    pub created_at: i64,
    pub updated_at: i64,
    pub yanked: bool,
    pub downloads: u64,
    pub monthly_downloads: Vec<MonthlyDownloadsPayload>,
    pub advisories: AdvisoryCountsPayload,
    pub repo_spec: Option<RepoSpec>,
}

/// Source-analysis data for `GET /v1/crates/{name}/{version}/code`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodePayload {
    pub source_files_analyzed: u64,
    pub source_files_with_errors: u64,
    pub production_lines: u64,
    pub test_lines: u64,
    pub comment_lines: u64,
    pub unsafe_count: u64,
    pub example_count: u64,
}

/// Rustdoc-analysis data for `GET /v1/crates/{name}/{version}/docs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocsPayload {
    pub doc_coverage_percentage: f64,
    pub public_api_elements: u64,
    pub undocumented_elements: u64,
    pub examples_in_docs: u64,
    pub has_crate_level_docs: bool,
    pub broken_doc_links: u64,
}

/// Repository history and CI data for `GET /v1/repos/{host}/{owner}/{repo}/git`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPayload {
    pub contributors: u64,
    pub commits_last_90_days: u64,
    pub commits_last_180_days: u64,
    pub commits_last_365_days: u64,
    pub commit_count: u64,
    pub first_commit_at: i64,
    pub last_commit_at: i64,
    pub workflows_detected: bool,
    pub miri_detected: bool,
    pub clippy_detected: bool,
}

/// One compact, label-interned issue from the hosting provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostingIssuePayload {
    pub c: i64,
    pub x: Option<i64>,
    pub o: bool,
    pub l: Vec<usize>,
}

/// One compact pull request from the hosting provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostingPullRequestPayload {
    pub c: i64,
    pub x: Option<i64>,
    pub m: Option<i64>,
    pub o: bool,
}

/// Raw label-interned hosting data for client-local bug classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostingPayload {
    pub collected_at: i64,
    pub stars: u64,
    pub forks: u64,
    pub subscribers: u64,
    pub label_table: Vec<String>,
    pub issues: Vec<HostingIssuePayload>,
    pub pull_requests: Vec<HostingPullRequestPayload>,
}

/// Coverage data for `GET /v1/repos/{host}/{owner}/{repo}/coverage`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoveragePayload {
    pub code_coverage_percentage: f64,
}
