// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, BTreeSet};

use crate::SegmentKind;

/// Borrowed options for one document check.
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
///
/// use cargo_spellotron_engine::{CheckOptions, SegmentKind};
///
/// let options = CheckOptions::new(&[SegmentKind::DocComment, SegmentKind::Comment])
///     .honor_suppressions(true)
///     .sic_suppression(true);
/// ```
#[derive(Debug, Clone, Copy)]
pub struct CheckOptions<'a> {
    segments: Option<&'a [SegmentKind]>,
    replacements: Option<&'a BTreeMap<String, String>>,
    forbidden: Option<&'a BTreeSet<String>>,
    honor_suppressions: bool,
    sic_suppression: bool,
}

impl<'a> CheckOptions<'a> {
    /// Checks exactly the supplied segment kinds.
    ///
    /// See [`CheckOptions`] for a construction example.
    #[must_use]
    pub const fn new(segments: &'a [SegmentKind]) -> Self {
        Self {
            segments: Some(segments),
            replacements: None,
            forbidden: None,
            honor_suppressions: true,
            sic_suppression: false,
        }
    }

    /// Adds words that must be reported even when the dictionary accepts them.
    ///
    /// An empty map is treated as absent so that per-token lookups and lowercase
    /// allocations are skipped under the default configuration.
    ///
    /// See [`CheckOptions`] for a construction example.
    #[must_use]
    pub fn with_replacements(mut self, replacements: &'a BTreeMap<String, String>) -> Self {
        self.replacements = if
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Some(empty map/set) versus None changes only per-token lookup work. Empty maps have no replacements, and empty sets forbid no words.")]
        replacements.is_empty() { None } else { Some(replacements) };
        self
    }

    /// Adds words the project forbids outright, reported before dictionary acceptance.
    ///
    /// An empty set is treated as absent so that per-token lookups and lowercase
    /// allocations are skipped under the default configuration.
    ///
    /// See [`CheckOptions`] for a construction example.
    #[must_use]
    pub fn with_forbidden(mut self, forbidden: &'a BTreeSet<String>) -> Self {
        self.forbidden = if
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Some(empty map/set) versus None changes only per-token lookup work. Empty maps have no replacements, and empty sets forbid no words.")]
        forbidden.is_empty() { None } else { Some(forbidden) };
        self
    }

    /// Chooses whether `spellotron:ignore` directives are honored.
    ///
    /// See [`CheckOptions`] for a construction example.
    #[must_use]
    pub const fn honor_suppressions(mut self, honor: bool) -> Self {
        self.honor_suppressions = honor;
        self
    }

    /// Chooses whether an editorial `[sic]` suppresses the word immediately before it.
    ///
    /// See [`CheckOptions`] for a construction example.
    #[must_use]
    pub const fn sic_suppression(mut self, enabled: bool) -> Self {
        self.sic_suppression = enabled;
        self
    }

    pub(super) fn checks(self, kind: SegmentKind) -> bool {
        self.segments.unwrap_or(DEFAULT_SEGMENTS).contains(&kind)
    }

    pub(super) const fn replacements(self) -> Option<&'a BTreeMap<String, String>> {
        self.replacements
    }

    pub(super) const fn forbidden(self) -> Option<&'a BTreeSet<String>> {
        self.forbidden
    }

    pub(super) const fn suppressions(self) -> bool {
        self.honor_suppressions
    }

    pub(super) const fn sic(self) -> bool {
        self.sic_suppression
    }
}

impl Default for CheckOptions<'_> {
    fn default() -> Self {
        Self {
            segments: None,
            replacements: None,
            forbidden: None,
            honor_suppressions: true,
            sic_suppression: false,
        }
    }
}

pub const DEFAULT_SEGMENTS: &[SegmentKind] = &[SegmentKind::Comment, SegmentKind::DocComment, SegmentKind::Prose];
