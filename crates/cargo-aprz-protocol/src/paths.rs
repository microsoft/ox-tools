// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

use crate::RepoSpec;

const PATH_SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'/')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}')
    .add(b'+');

/// Builds the crate catalog endpoint path.
#[must_use]
pub fn crate_url_path(name: &str) -> String {
    format!("/v1/crates/{}", encode(name))
}

/// Builds the exact-version catalog endpoint path.
#[must_use]
pub fn version_url_path(name: &str, version: &str) -> String {
    format!("{}/{}", crate_url_path(name), encode(version))
}

/// Builds the source-analysis endpoint path.
#[must_use]
pub fn code_url_path(name: &str, version: &str) -> String {
    format!("{}/code", version_url_path(name, version))
}

/// Builds the documentation-analysis endpoint path.
#[must_use]
pub fn docs_url_path(name: &str, version: &str) -> String {
    format!("{}/docs", version_url_path(name, version))
}

/// Builds the repository Git endpoint path.
#[must_use]
pub fn git_url_path(repo: &RepoSpec) -> String {
    format!("{}/git", repository_url_path(repo))
}

/// Builds the repository hosting endpoint path.
#[must_use]
pub fn hosting_url_path(repo: &RepoSpec) -> String {
    format!("{}/hosting", repository_url_path(repo))
}

/// Builds the repository coverage endpoint path.
#[must_use]
pub fn coverage_url_path(repo: &RepoSpec) -> String {
    format!("{}/coverage", repository_url_path(repo))
}

fn repository_url_path(repo: &RepoSpec) -> String {
    format!("/v1/repos/{}/{}/{}", encode(repo.host()), encode(repo.owner()), encode(repo.repo()))
}

fn encode(value: &str) -> String {
    utf8_percent_encode(value, PATH_SEGMENT).to_string()
}
