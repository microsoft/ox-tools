// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{Display, Formatter, Write};

use crate::RepoSpec;

/// Worker artifact classes mapped to stable Blob and Table namespaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactKind {
    Code,
    Docs,
    Git,
    Hosting,
    Coverage,
}

impl Display for ArtifactKind {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Code => "code",
            Self::Docs => "docs",
            Self::Git => "git",
            Self::Hosting => "hosting",
            Self::Coverage => "coverage",
        })
    }
}

/// The five immutable blobs belonging to one Catalog Generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogBlobKind {
    Crates,
    Versions,
    Repositories,
    Advisories,
    Generation,
}

impl Display for CatalogBlobKind {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Crates => "crates.snapshot",
            Self::Versions => "versions.snapshot",
            Self::Repositories => "repos.snapshot",
            Self::Advisories => "advisories.snapshot",
            Self::Generation => "generation.json",
        })
    }
}

/// Encodes arbitrary UTF-8 as one reversible Azure Storage key component.
#[must_use]
pub fn encode_storage_key(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            encoded.push(char::from(byte));
        } else {
            _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Decodes a component produced by [`encode_storage_key`].
///
/// Returns `None` for malformed percent escapes or invalid UTF-8.
#[must_use]
pub fn decode_storage_key(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// Returns the stable Blob path of the active Catalog manifest.
#[must_use]
pub fn catalog_manifest_blob_path() -> &'static str {
    "catalog-manifest.json"
}

/// Returns a Blob path for one member of an immutable Catalog Generation.
#[must_use]
pub fn catalog_generation_blob_path(generation_id: &str, kind: CatalogBlobKind) -> String {
    format!("catalog/{}/{kind}", encode_storage_key(generation_id))
}

/// Returns the canonical Blob path for one worker artifact.
pub fn artifact_blob_path(
    kind: ArtifactKind,
    crate_name: &str,
    version: &str,
    repo_spec: Option<&RepoSpec>,
) -> Result<String, &'static str> {
    match kind {
        ArtifactKind::Code | ArtifactKind::Docs => Ok(format!(
            "worker-artifacts/{kind}/{}/{}.json",
            encode_storage_key(crate_name),
            encode_storage_key(version)
        )),
        ArtifactKind::Git | ArtifactKind::Hosting | ArtifactKind::Coverage => {
            let repo_spec = repo_spec.ok_or("repository artifact kinds require a repository specification")?;
            Ok(format!(
                "worker-artifacts/{kind}/{}/{}/{}.json",
                encode_storage_key(repo_spec.host()),
                encode_storage_key(repo_spec.owner()),
                encode_storage_key(repo_spec.repo())
            ))
        }
    }
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
