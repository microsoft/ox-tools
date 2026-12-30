// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{Display, Formatter};
use std::borrow::Cow;
use std::error::Error;

use percent_encoding::percent_decode_str;
use semver::Version;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

/// A crate name and complete `SemVer` identity used as a URL and storage key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CrateVersionKey {
    name: String,
    version: String,
}

impl CrateVersionKey {
    /// Builds a key while preserving package-name case and build metadata.
    #[must_use]
    pub fn new(name: &str, version: &Version) -> Self {
        Self {
            name: canonical_crate_name_key(name),
            version: canonical_semver_version_key(version),
        }
    }

    /// Returns the case-preserved crate name.
    #[must_use]
    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the complete `SemVer` text, including build metadata.
    #[must_use]
    #[inline]
    pub fn version(&self) -> &str {
        &self.version
    }
}

/// Preserves crate-name case because the public URL is its canonical identity.
#[must_use]
pub fn canonical_crate_name_key(name: &str) -> String {
    name.to_owned()
}

/// Preserves the complete `SemVer` string because build metadata distinguishes resources.
#[must_use]
pub fn canonical_semver_version_key(version: &Version) -> String {
    version.to_string()
}

/// A canonical repository identity shared by routes, wire payloads, and storage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoSpec {
    host: String,
    owner: String,
    repo: String,
    url: Url,
}

impl RepoSpec {
    /// Builds a repository identity from a URL and applies host-aware normalization.
    pub fn parse(url: &Url) -> Result<Self, RepoSpecError> {
        let Some(host) = url.host_str() else {
            return Err(RepoSpecError::new(format!(
                "repository URL is missing a host; expected a URL like https://host/owner/repo, got: {url}"
            )));
        };
        let Some(segments) = url.path_segments().map(Iterator::collect::<Vec<_>>) else {
            return Err(RepoSpecError::new(format!("invalid repository URL format: {url}")));
        };
        if segments.len() < 2 || segments[0].is_empty() || segments[1].is_empty() {
            return Err(RepoSpecError::new(format!(
                "invalid repository URL format: {url}; expected non-empty owner and repo segments"
            )));
        }

        let owner = decode_segment(segments[0], "owner", url)?;
        let repo = decode_segment(segments[1], "name", url)?;
        Self::normalize_parts(host, &owner, repo)
    }

    /// Creates an identity from validated canonical components.
    pub fn from_parts(host: impl Into<String>, owner: impl Into<String>, repo: impl Into<String>) -> Result<Self, RepoSpecError> {
        let host = host.into();
        let owner = owner.into();
        Self::normalize_parts(&host, &owner, repo.into())
    }

    /// Normalizes decoded components and constructs their canonical HTTPS identity.
    fn normalize_parts(host: &str, owner: &str, mut repo: String) -> Result<Self, RepoSpecError> {
        if repo
            .get(repo.len().saturating_sub(".git".len())..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".git"))
        {
            repo.truncate(repo.len() - ".git".len());
        }
        if owner.is_empty() {
            return Err(RepoSpecError::new("invalid repository URL: empty owner segment"));
        }
        if repo.is_empty() {
            return Err(RepoSpecError::new("invalid repository URL: empty repository name"));
        }

        let host = host.to_ascii_lowercase();
        // GitHub and Codeberg identities are case-insensitive, while other hosts retain case.
        let (owner, repo) = if matches!(host.as_str(), "github.com" | "codeberg.org") {
            (owner.to_lowercase(), repo.to_lowercase())
        } else {
            (owner.to_owned(), repo)
        };

        let mut url =
            Url::parse("https://placeholder.invalid").map_err(|cause| RepoSpecError::new(format!("invalid base URL: {cause}")))?;
        url.set_host(Some(&host))
            .map_err(|cause| RepoSpecError::new(format!("invalid repository host: {cause}")))?;
        url.path_segments_mut()
            .map_err(|()| RepoSpecError::new("repository base URL is not hierarchical"))?
            .clear()
            .push(&owner)
            .push(&repo);
        let host = url
            .host_str()
            .expect("setting a host above guarantees the canonical URL has a host")
            .to_owned();

        Ok(Self { host, owner, repo, url })
    }

    /// Returns the canonical repository URL.
    #[must_use]
    #[inline]
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Returns the normalized host.
    #[must_use]
    #[inline]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Returns the normalized owner.
    #[must_use]
    #[inline]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Returns the normalized repository name.
    #[must_use]
    #[inline]
    pub fn repo(&self) -> &str {
        &self.repo
    }
}

impl Display for RepoSpec {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        Display::fmt(&self.url, f)
    }
}

impl Serialize for RepoSpec {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a> {
            host: &'a str,
            owner: &'a str,
            repo: &'a str,
        }

        Wire {
            host: &self.host,
            owner: &self.owner,
            repo: &self.repo,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RepoSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            host: String,
            owner: String,
            repo: String,
        }

        let wire = Wire::deserialize(deserializer)?;
        Self::from_parts(wire.host, wire.owner, wire.repo).map_err(serde::de::Error::custom)
    }
}

/// Explains why a repository URL cannot be normalized safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSpecError {
    message: String,
}

impl RepoSpecError {
    fn new(message: impl Into<String>) -> Self {
        Self { message: message.into() }
    }
}

impl Display for RepoSpecError {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for RepoSpecError {}

/// Decodes one URL path segment without changing its identity boundaries.
fn decode_segment(segment: &str, field: &str, url: &Url) -> Result<String, RepoSpecError> {
    percent_decode_str(segment)
        .decode_utf8()
        .map(Cow::into_owned)
        .map_err(|cause| RepoSpecError::new(format!("repository {field} is not valid UTF-8 in {url}: {cause}")))
}
