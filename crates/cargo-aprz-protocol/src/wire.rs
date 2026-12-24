// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use serde::{Deserialize, Serialize};

const SCHEMA_VERSION: u32 = 1;

/// The application availability state shared by all public URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ready,
    Pending,
    Unavailable,
}

/// The public API's three-state response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum StatusEnvelope<T> {
    Ready {
        #[serde(deserialize_with = "deserialize_public_schema_version")]
        schema_version: u32,
        data: T,
    },
    Pending {
        #[serde(deserialize_with = "deserialize_public_schema_version")]
        schema_version: u32,
        retry_after_seconds: u32,
    },
    Unavailable {
        #[serde(deserialize_with = "deserialize_public_schema_version")]
        schema_version: u32,
    },
}

impl<T> StatusEnvelope<T> {
    /// Creates a ready response containing URL-specific data.
    #[must_use]
    pub fn ready(data: T) -> Self {
        Self::Ready {
            schema_version: SCHEMA_VERSION,
            data,
        }
    }

    /// Creates a pending response with a caller polling interval.
    #[must_use]
    pub const fn pending(retry_after_seconds: u32) -> Self {
        Self::Pending {
            schema_version: SCHEMA_VERSION,
            retry_after_seconds,
        }
    }

    /// Creates a terminal unavailable response.
    #[must_use]
    pub const fn unavailable() -> Self {
        Self::Unavailable {
            schema_version: SCHEMA_VERSION,
        }
    }

    /// Reports which application state this response represents.
    #[must_use]
    pub const fn status(&self) -> Status {
        match self {
            Self::Ready { .. } => Status::Ready,
            Self::Pending { .. } => Status::Pending,
            Self::Unavailable { .. } => Status::Unavailable,
        }
    }

    /// Returns ready data, if the response contains it.
    #[must_use]
    pub const fn data(&self) -> Option<&T> {
        match self {
            Self::Ready { data, .. } => Some(data),
            Self::Pending { .. } | Self::Unavailable { .. } => None,
        }
    }
}

/// The durable worker artifact's ready-or-unavailable representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ArtifactEnvelope<T> {
    Ready {
        #[serde(deserialize_with = "deserialize_public_schema_version")]
        schema_version: u32,
        collected_at: i64,
        data: T,
    },
    Unavailable {
        #[serde(deserialize_with = "deserialize_public_schema_version")]
        schema_version: u32,
        collected_at: i64,
        expires_at: i64,
    },
}

impl<T> ArtifactEnvelope<T> {
    /// Creates a ready artifact from one successful worker collection.
    #[must_use]
    pub fn ready(collected_at: i64, data: T) -> Self {
        Self::Ready {
            schema_version: SCHEMA_VERSION,
            collected_at,
            data,
        }
    }

    /// Creates an expiring unavailable artifact from a failed collection.
    #[must_use]
    pub const fn unavailable(collected_at: i64, expires_at: i64) -> Self {
        Self::Unavailable {
            schema_version: SCHEMA_VERSION,
            collected_at,
            expires_at,
        }
    }

    /// Returns the collected payload, if this artifact is ready.
    #[must_use]
    pub const fn data(&self) -> Option<&T> {
        match self {
            Self::Ready { data, .. } => Some(data),
            Self::Unavailable { .. } => None,
        }
    }
}

fn deserialize_public_schema_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let version = u32::deserialize(deserializer)?;
    if version == SCHEMA_VERSION {
        Ok(version)
    } else {
        Err(serde::de::Error::custom(format!(
            "unsupported cargo-aprz schema version {version}; expected {SCHEMA_VERSION}"
        )))
    }
}
