// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Plan accumulation, proposed-file emission, and dry-run summary.
//!
//! The `update` driver builds a [`Plan`] by appending one [`PlanItem`]
//! per file or region it processes. After all decisions are made, the
//! plan either:
//!
//! - **Applies** to disk: writes owned files, splices in region updates,
//!   writes `.anvil-proposed` siblings for divergent items, and
//!   refreshes the manifest.
//! - **Summarizes** for `--dry-run`: prints counts and outstanding items,
//!   without touching disk. Returns a non-zero exit code if anything is
//!   out of date.
//!
//! See [`updates.md §7`](../../docs/design/updates.md) for the proposed-file
//! protocol.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use ohno::{AppError, IntoAppError as _, bail};

use crate::checksum::checksum_str;
use crate::decision::Decision;
#[cfg(any(test, feature = "test-util"))]
use crate::io::resolve_existing_case_insensitive;
use crate::manifest::{DeferredFile, Manifest, RegionKey};

/// What is being changed by a single plan item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An owned file at a repo-root-relative forward-slash path.
    File {
        /// Repo-root-relative forward-slash path.
        path: String,
    },
    /// A managed region inside a host file.
    Region {
        /// Repo-root-relative forward-slash path to the host file.
        host: String,
        /// Stable region id.
        id: String,
    },
}

impl Target {
    /// A short human-readable label for summary output.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::File { path } => path.clone(),
            Self::Region { host, id } => format!("{host} [{id}]"),
        }
    }
}

/// One unit of work the driver decided on.
#[derive(Debug, Clone)]
pub struct PlanItem {
    /// What is being changed.
    pub target: Target,
    /// The driver's decision.
    pub decision: Decision,
    /// What the driver wants to write — either to disk (for `Write`) or
    /// to a `.anvil-proposed` sibling (for `Propose`). Always `None` for
    /// decisions that do not write, and also `None` for the one write that
    /// carries no body of its own: [`Self::repair_region`], which rewrites
    /// the host to drop redundant marker lines and deliberately leaves the
    /// recorded body checksum alone.
    pub rendered: Option<String>,
    /// The full host-file body after a region write or removal.
    /// `None` for owned files; only owned files can produce proposals.
    pub spliced_host: Option<String>,
    /// Checksum of catalog-owned content. Repository-file patches and
    /// marker-only repairs do not record a checksum. The manifest records
    /// it for `Write` and `InSync` whenever it is present. `Propose` records it
    /// separately as a deferred checksum, so the live checksum remains owned.
    pub rendered_checksum: Option<String>,
    /// Whether this proposal is held to preserve a compatible recipe set.
    proposal_tracking: ProposalTracking,
    /// Whether the current owned-file template differs from its tracked
    /// template, including a brand-new file with no tracked checksum.
    pub(crate) file_has_pending_template_update: bool,
    /// Whether an owned file was present or absent with prior tracking.
    missing_file: MissingFile,
    /// Whether a matching current-template proposal still exists beside a
    /// customized owned file.
    proposal_pending: bool,
    /// Structural JSON array selector whose provenance must be retained in
    /// the manifest. `None` for every other plan item.
    pub(crate) json_array_path: Option<Vec<String>>,
    /// Whether this region must retain JSONC-aware marker scanning.
    pub(crate) json_scanner: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissingFile {
    PresentUntracked,
    PresentTracked,
    Untracked,
    Tracked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProposalTracking {
    Ordinary,
    DeferredBlocking,
    DeferredSibling,
}

impl PlanItem {
    /// Write marker-only cleanup without changing the recorded body checksum.
    #[must_use]
    pub fn repair_region(host: impl Into<String>, id: impl Into<String>, spliced_host: String) -> Self {
        Self {
            target: Target::Region {
                host: host.into(),
                id: id.into(),
            },
            decision: Decision::Write,
            rendered: None,
            spliced_host: Some(spliced_host),
            rendered_checksum: None,
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }
    /// Construct a plan item for an in-sync, skipped, or leave-alone
    /// decision (no payload).
    #[must_use]
    pub fn noop(target: Target, decision: Decision) -> Self {
        debug_assert!(!decision.writes());
        Self {
            target,
            decision,
            rendered: None,
            spliced_host: None,
            rendered_checksum: None,
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a plan item for an `InSync` decision that *also*
    /// carries the current template checksum. The apply step uses it
    /// to opportunistically refresh the manifest's `L` value — so any
    /// stale `L` from older binary versions (e.g. before line-ending
    /// normalization landed) gets self-healed once the file is observed
    /// in sync with the current template. Without this, a subsequent
    /// template change would misclassify as `Propose` instead of
    /// `Write` because the algorithm would see `F ≠ L` and assume user
    /// customization.
    #[must_use]
    pub fn insync(target: Target, template_checksum: String) -> Self {
        Self {
            target,
            decision: Decision::InSync,
            rendered: None,
            spliced_host: None,
            rendered_checksum: Some(template_checksum),
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a plan item for a `Write` decision on an owned file.
    #[must_use]
    pub fn write_file(path: impl Into<String>, rendered: String, checksum: String) -> Self {
        Self {
            target: Target::File { path: path.into() },
            decision: Decision::Write,
            rendered: Some(rendered),
            spliced_host: None,
            rendered_checksum: Some(checksum),
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: true,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a `Write` decision for an owned file absent from disk.
    #[must_use]
    pub fn write_missing_file(
        path: impl Into<String>,
        rendered: String,
        checksum: String,
        template_changed: bool,
        was_tracked: bool,
    ) -> Self {
        let mut item = Self::write_file(path, rendered, checksum);
        item.file_has_pending_template_update = template_changed;
        item.missing_file = if was_tracked {
            MissingFile::Tracked
        } else {
            MissingFile::Untracked
        };
        item
    }

    pub(crate) fn with_owned_file_state(mut self, was_missing: bool, was_tracked: bool) -> Self {
        self.missing_file = match (was_missing, was_tracked) {
            (false, false) => MissingFile::PresentUntracked,
            (false, true) => MissingFile::PresentTracked,
            (true, false) => MissingFile::Untracked,
            (true, true) => MissingFile::Tracked,
        };
        self
    }

    pub(crate) fn with_deferred_proposal(mut self) -> Self {
        self.proposal_tracking = ProposalTracking::DeferredBlocking;
        self
    }

    /// Patch an existing repository-owned file without recording whole-file ownership.
    #[must_use]
    pub(crate) fn patch_file(path: impl Into<String>, rendered: String) -> Self {
        Self {
            target: Target::File { path: path.into() },
            decision: Decision::Write,
            rendered: Some(rendered),
            spliced_host: None,
            rendered_checksum: None,
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a plan item for a `Propose` decision on an owned file.
    ///
    /// `template_checksum` is the checksum of `rendered`; the apply step
    /// records it in the manifest so the next run sees the user's
    /// divergence as `LeaveAlone` (`D ≠ L, L = T`) rather than reproposing
    /// the same content. The .anvil-proposed sibling is the user's
    /// review artifact; the proposal "disappears" from the dry-run
    /// summary on subsequent runs unless the template moves again.
    #[must_use]
    pub fn propose_file(path: impl Into<String>, rendered: String, template_checksum: String) -> Self {
        Self {
            target: Target::File { path: path.into() },
            decision: Decision::Propose,
            rendered: Some(rendered),
            spliced_host: None,
            rendered_checksum: Some(template_checksum),
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a plan item for a `Write` decision on a region.
    #[must_use]
    pub fn write_region(host: impl Into<String>, id: impl Into<String>, body: String, spliced_host: String, body_checksum: String) -> Self {
        Self {
            target: Target::Region {
                host: host.into(),
                id: id.into(),
            },
            decision: Decision::Write,
            rendered: Some(body),
            spliced_host: Some(spliced_host),
            rendered_checksum: Some(body_checksum),
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a plan item for a `Remove` decision on an owned file —
    /// the file is no longer in the catalog and the user hasn't
    /// customized it.
    #[must_use]
    pub fn remove_file(path: impl Into<String>) -> Self {
        Self {
            target: Target::File { path: path.into() },
            decision: Decision::Remove,
            rendered: None,
            spliced_host: None,
            rendered_checksum: None,
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a plan item for a `Remove` decision on a managed region.
    /// `spliced_host` is the host-file content with the region (markers
    /// + body) excised.
    #[must_use]
    pub fn remove_region(host: impl Into<String>, id: impl Into<String>, spliced_host: String) -> Self {
        Self {
            target: Target::Region {
                host: host.into(),
                id: id.into(),
            },
            decision: Decision::Remove,
            rendered: None,
            spliced_host: Some(spliced_host),
            rendered_checksum: None,
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    /// Construct a plan item for an `OrphanedKept` decision. The
    /// file/region is no longer in the catalog, but the user has
    /// customized it — leave the disk state alone and drop the
    /// manifest entry to transfer ownership.
    #[must_use]
    pub fn orphaned_kept(target: Target) -> Self {
        Self {
            target,
            decision: Decision::OrphanedKept,
            rendered: None,
            spliced_host: None,
            rendered_checksum: None,
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        }
    }

    #[must_use]
    pub(crate) fn with_json_array_path(mut self, path: Vec<String>) -> Self {
        self.json_array_path = Some(path);
        self.json_scanner = true;
        self
    }

    #[must_use]
    pub(crate) fn with_json_scanner(mut self) -> Self {
        self.json_scanner = true;
        self
    }
}

/// A collection of plan items ready to be applied or summarized.
#[derive(Debug, Default)]
pub struct Plan {
    items: Vec<PlanItem>,
    deferred_file_transfers: BTreeMap<String, Option<DeferredFile>>,
    deferred_checksum_transfer_paths: BTreeSet<String>,
    json_array_paths: BTreeMap<RegionKey, Vec<String>>,
    json_scanner_hosts: BTreeSet<String>,
    json_scanner_hosts_authoritative: bool,
    notes: Vec<String>,
    refusals: Vec<String>,
    manifest_update_required: bool,
    recipe_set_held: bool,
}

impl Plan {
    /// Append a new item.
    pub fn push(&mut self, item: PlanItem) {
        self.items.push(item);
    }

    pub(crate) fn retain_deferred_file(&mut self, live_path: String, state: Option<DeferredFile>) {
        self.deferred_file_transfers.insert(live_path, state);
    }

    pub(crate) fn push_case_renamed_checksum_transfer(&mut self, path: String, checksum: String) {
        self.deferred_checksum_transfer_paths.insert(path.clone());
        self.push(PlanItem::insync(Target::File { path }, checksum));
    }

    /// Append a user-visible diagnostic that does not itself represent a
    /// filesystem change.
    pub fn note(&mut self, note: impl Into<String>) {
        self.notes.push(note.into());
    }

    /// User-visible diagnostics accumulated while planning.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Append a user-visible diagnostic for an artifact Anvil could not
    /// safely manage. Refusals make dry-run drift gates fail even though
    /// they do not themselves represent a filesystem change.
    pub fn refusal(&mut self, refusal: impl Into<String>) {
        self.refusals.push(refusal.into());
    }

    /// Artifact-management refusals accumulated while planning.
    #[must_use]
    pub fn refusals(&self) -> &[String] {
        &self.refusals
    }

    /// All plan items in insertion order.
    #[must_use]
    pub fn items(&self) -> &[PlanItem] {
        &self.items
    }

    /// Keep a set of generated owned files on one live revision.
    ///
    /// If one file is customized while its template changes, Anvil normally
    /// proposes only that file and writes independent clean files. Generated
    /// recipe files can reference definitions across file boundaries, so a
    /// partial write can make the entire imported recipe tree fail to parse.
    /// Convert clean writes in the set to proposals until the customized file
    /// is reconciled.
    pub(crate) fn couple_owned_file_updates(
        &mut self,
        paths: &[&str],
        mut proposal_pending: impl FnMut(&str) -> Result<bool, AppError>,
    ) -> Result<(), AppError> {
        let is_coupled = |item: &PlanItem| matches!(&item.target, Target::File { path } if paths.iter().any(|candidate| candidate.eq_ignore_ascii_case(path)));
        for item in &mut self.items {
            if is_coupled(item)
                && item.decision == Decision::LeaveAlone
                && item.proposal_tracking == ProposalTracking::Ordinary
                && let Target::File { path } = &item.target
            {
                item.proposal_pending = proposal_pending(path)?;
            }
        }
        let unsafe_initial_adoption = self
            .items
            .iter()
            .any(|item| is_coupled(item) && item.decision == Decision::Propose && item.missing_file == MissingFile::PresentUntracked)
            && self
                .items
                .iter()
                .any(|item| is_coupled(item) && item.decision == Decision::Write && item.missing_file == MissingFile::Untracked);
        if unsafe_initial_adoption {
            bail!(
                "cannot safely adopt a partial customized .anvil recipe set; restore the complete compatible recipe set or remove the pre-existing customized recipe files before running cargo anvil"
            );
        }
        let has_proposal = self.items.iter().any(|item| is_coupled(item) && item.decision == Decision::Propose);
        let has_pending_proposal = self
            .items
            .iter()
            .any(|item| is_coupled(item) && (item.proposal_pending || item.proposal_tracking == ProposalTracking::DeferredBlocking));
        let has_customization = self
            .items
            .iter()
            .any(|item| is_coupled(item) && item.decision == Decision::LeaveAlone);
        let has_pending_update = self
            .items
            .iter()
            .any(|item| is_coupled(item) && item.decision == Decision::Write && item.file_has_pending_template_update);
        let held = has_proposal || has_pending_proposal || has_customization && has_pending_update;
        if !held {
            return Ok(());
        }
        self.recipe_set_held = true;

        let mut deferred = false;
        for item in &mut self.items {
            if !is_coupled(item) {
                continue;
            }
            if item.decision == Decision::Propose {
                item.proposal_tracking = ProposalTracking::DeferredBlocking;
            }
            if item.decision == Decision::Write && (item.file_has_pending_template_update || item.missing_file != MissingFile::Tracked) {
                debug_assert!(item.rendered.is_some() && item.rendered_checksum.is_some());
                item.decision = Decision::Propose;
                item.proposal_tracking = ProposalTracking::DeferredSibling;
                deferred = true;
            }
        }
        if deferred {
            self.note(
                "Deferred coupled .anvil recipe-file updates because at least one file contains repository customizations. \
                 Review and accept the generated .anvil-proposed files together.",
            );
        }
        Ok(())
    }

    pub(crate) const fn recipe_set_is_held(&self) -> bool {
        self.recipe_set_held
    }

    pub(crate) fn set_json_scanner_hosts(&mut self, hosts: BTreeSet<String>) {
        self.json_scanner_hosts = hosts;
        self.json_scanner_hosts_authoritative = true;
    }

    pub(crate) fn retain_json_array_path(&mut self, host: String, id: String, path: Vec<String>) {
        self.json_array_paths.insert(RegionKey { host, id }, path);
    }

    pub(crate) fn region_has_checksum_update(&self, host: &str, id: &str) -> bool {
        self.items.iter().any(|item| {
            item.rendered_checksum.is_some()
                && matches!(
                    &item.target,
                    Target::Region {
                        host: item_host,
                        id: item_id
                    } if item_host == host && item_id == id
                )
        })
    }

    pub(crate) fn file_has_checksum_update(&self, path: &str) -> bool {
        self.items.iter().any(|item| {
            item.rendered_checksum.is_some()
                && item.proposal_tracking == ProposalTracking::Ordinary
                && matches!(&item.target, Target::File { path: item_path } if item_path == path)
        })
    }

    pub(crate) fn file_is_ordinary_leave_alone(&self, path: &str) -> bool {
        self.items.iter().any(|item| {
            item.decision == Decision::LeaveAlone
                && item.proposal_tracking == ProposalTracking::Ordinary
                && matches!(&item.target, Target::File { path: item_path } if item_path == path)
        })
    }

    pub(crate) fn region_tracking_removed(&self, host: &str, id: &str) -> bool {
        self.items.iter().any(|item| {
            matches!(item.decision, Decision::Remove | Decision::OrphanedKept)
                && matches!(
                    &item.target,
                    Target::Region {
                        host: item_host,
                        id: item_id
                    } if item_host == host && item_id == id
                )
        })
    }

    pub(crate) fn file_was_missing(&self, path: &str) -> bool {
        self.items.iter().any(|item| {
            matches!(item.missing_file, MissingFile::Untracked | MissingFile::Tracked)
                && matches!(&item.target, Target::File { path: item_path } if item_path == path)
        })
    }

    /// Record whether applying this plan would change `.anvil/manifest.toml`.
    pub(crate) fn set_manifest_update_required(&mut self, required: bool) {
        self.manifest_update_required = required;
    }

    /// Whether the plan would change anything on disk if applied.
    #[must_use]
    pub fn has_changes(&self) -> bool {
        self.manifest_update_required || self.items.iter().any(|i| i.decision.writes())
    }

    /// Exit code for `--dry-run`: 0 if everything is in sync and every
    /// artifact was safely inspected, 1 otherwise.
    #[must_use]
    pub fn dry_run_exit_code(&self) -> i32 {
        i32::from(self.has_changes() || !self.refusals.is_empty())
    }

    /// Render a stable, line-oriented summary suitable for stdout.
    ///
    /// When `previous_manifest` is provided, `Write` items are split
    /// into "Will create" (no prior manifest entry) and "Will update"
    /// (existing entry getting refreshed). The stale-entries
    /// section enumerates manifest entries that were present before
    /// this run but are no longer in the plan; these are purged on
    /// non-dry-run application (see [`Plan::apply`]).
    #[must_use]
    pub fn summary(&self, previous_manifest: Option<&Manifest>) -> String {
        let mut creates: Vec<&PlanItem> = Vec::new();
        let mut updates: Vec<&PlanItem> = Vec::new();
        let mut leave_alones: Vec<&PlanItem> = Vec::new();
        let mut proposes: Vec<&PlanItem> = Vec::new();
        let mut in_syncs: Vec<&PlanItem> = Vec::new();
        let mut removes: Vec<&PlanItem> = Vec::new();
        let mut orphans_kept: Vec<&PlanItem> = Vec::new();

        for item in &self.items {
            match item.decision {
                Decision::Write => {
                    let existed = matches!(&item.target, Target::File { .. }) && item.rendered_checksum.is_none()
                        || previous_manifest.is_some_and(|m| match &item.target {
                            Target::File { path } => m.files.contains_key(path),
                            Target::Region { host, id } => m.regions.contains_key(&RegionKey {
                                host: host.clone(),
                                id: id.clone(),
                            }),
                        });
                    if existed {
                        updates.push(item);
                    } else {
                        creates.push(item);
                    }
                }
                Decision::LeaveAlone => leave_alones.push(item),
                Decision::Propose => proposes.push(item),
                Decision::InSync => in_syncs.push(item),
                Decision::Remove => removes.push(item),
                Decision::OrphanedKept => orphans_kept.push(item),
            }
        }

        let mut out = String::new();
        let _ = writeln!(out, "cargo-anvil plan: {} item(s)", self.items.len());

        write_section(&mut out, "Will create", &creates);
        write_section(&mut out, "Will update", &updates);
        write_section(&mut out, "Will propose", &proposes);
        write_section(&mut out, "Will remove", &removes);
        write_section(&mut out, "No longer managed (left in place; ownership transferred)", &orphans_kept);
        write_section(&mut out, "Will leave alone (silent)", &leave_alones);

        if self.manifest_update_required {
            let _ = writeln!(out, "Manifest update required: 1 item(s)");
            let _ = writeln!(out, "  - .anvil/manifest.toml");
        }
        if !in_syncs.is_empty() {
            let _ = writeln!(out, "Unchanged: {} item(s)", in_syncs.len());
        }
        if !self.refusals.is_empty() {
            let _ = writeln!(out, "Refused: {} item(s)", self.refusals.len());
            for refusal in &self.refusals {
                let _ = writeln!(out, "- {refusal}");
            }
        }
        if !self.notes.is_empty() {
            let _ = writeln!(out, "Notes: {} item(s)", self.notes.len());
            for note in &self.notes {
                let _ = writeln!(out, "- {note}");
            }
        }

        out
    }

    /// Apply the plan to disk and return an updated manifest.
    ///
    /// - `Write` items write their owned-file content or splice region
    ///   bodies into host files and record their checksums in the new
    ///   manifest.
    /// - `Propose` items write a `.anvil-proposed` sibling and retain both the
    ///   live checksum and the proposed generated checksum.
    /// - `InSync` items refresh their manifest checksum; `LeaveAlone`
    ///   items preserve their existing manifest entries.
    /// - Stale entries — items present in `previous_manifest` but not
    ///   in this plan (e.g. a removed workspace member, a backend the
    ///   user disabled) — are purged from the returned manifest.
    ///
    /// # Errors
    ///
    /// Returns an error if any filesystem operation fails.
    ///
    /// # Panics
    ///
    /// Panics if a plan item's invariants are violated — `Write` and
    /// `Propose` items for files must carry rendered content; region
    /// items must carry a spliced host. These invariants are enforced
    /// by the `PlanItem::*` constructors, so violations only happen if
    /// callers build `PlanItem` directly with inconsistent fields.
    #[cfg(any(test, feature = "test-util"))]
    pub fn apply(&self, repo_root: &Path, previous_manifest: &Manifest) -> Result<Manifest, AppError> {
        self.apply_files(repo_root)?;
        Ok(self.projected_manifest(previous_manifest))
    }

    /// Apply owned-file changes, managed-region changes, and repository-file patches.
    ///
    /// Manifest projection is deliberately separate so dry-run and real
    /// application calculate the same next `.anvil/manifest.toml`.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn apply_files(&self, repo_root: &Path) -> Result<(), AppError> {
        self.apply_files_with(
            repo_root,
            (resolve_existing_case_insensitive, contained_path, write_file, |path| {
                std::fs::remove_file(path)
            }),
        )
    }

    #[expect(
        clippy::expect_used,
        reason = "the expects encode invariants enforced by the PlanItem constructors"
    )]
    pub(crate) fn apply_files_with(
        &self,
        repo_root: &Path,
        operations: (
            impl FnMut(&Path, &str) -> Result<String, AppError>,
            impl FnMut(&Path, &str) -> Result<PathBuf, AppError>,
            impl FnMut(&Path, &str) -> Result<(), AppError>,
            impl FnMut(&Path) -> std::io::Result<()>,
        ),
    ) -> Result<(), AppError> {
        let (mut resolve, mut contained, mut write, mut remove) = operations;
        for item in &self.items {
            match (&item.target, item.decision) {
                (Target::File { path }, Decision::Write) => {
                    let content = item.rendered.as_ref().expect("Write decision must carry rendered content");
                    write(&contained(repo_root, path)?, content)?;
                }
                (Target::File { path }, Decision::Propose) => {
                    let content = item.rendered.as_ref().expect("Propose decision must carry rendered content");
                    write(&contained(repo_root, &format!("{path}.anvil-proposed"))?, content)?;
                }
                (Target::Region { host, .. }, Decision::Write) => {
                    let spliced = item.spliced_host.as_ref().expect("region Write must carry spliced host");
                    write(&contained(repo_root, host)?, spliced)?;
                }
                (Target::Region { .. }, Decision::Propose) => unreachable!("only owned files can propose"),
                (Target::File { path }, Decision::Remove) => {
                    let actual_path = resolve(repo_root, path)?;
                    let abs = contained(repo_root, &actual_path)?;
                    if let Err(e) = remove(&abs)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err::<(), _>(e).into_app_err_with(|| format!("failed to remove {}", abs.display()));
                    }
                }
                (Target::Region { host, .. }, Decision::Remove) => {
                    let spliced = item.spliced_host.as_ref().expect("region Remove must carry spliced host");
                    let actual_host = resolve(repo_root, host)?;
                    write(&contained(repo_root, &actual_host)?, spliced)?;
                }
                (_, Decision::InSync | Decision::LeaveAlone | Decision::OrphanedKept) => {}
            }
        }
        Ok(())
    }

    /// Calculate the manifest produced by this plan without touching disk.
    #[must_use]
    pub(crate) fn projected_manifest(&self, previous_manifest: &Manifest) -> Manifest {
        let mut next = Manifest {
            tool: previous_manifest.tool.clone(),
            tool_version: previous_manifest.tool_version.clone(),
            catalog_checksum: previous_manifest.catalog_checksum.clone(),
            files: previous_manifest.files.clone(),
            deferred_files: previous_manifest.deferred_files.clone(),
            regions: previous_manifest.regions.clone(),
            json_array_paths: previous_manifest.json_array_paths.clone(),
            json_scanner_hosts: if self.json_scanner_hosts_authoritative {
                self.json_scanner_hosts.clone()
            } else {
                previous_manifest.json_scanner_hosts.clone()
            },
        };
        next.json_array_paths
            .extend(self.json_array_paths.iter().map(|(key, path)| (key.clone(), path.clone())));

        for item in &self.items {
            if item.json_scanner
                && let Target::Region { host, .. } = &item.target
            {
                next.json_scanner_hosts.insert(host.clone());
            }
            match item.decision {
                Decision::Propose => {
                    if let (Target::File { path }, Some(rendered)) = (&item.target, &item.rendered) {
                        if item.proposal_tracking != ProposalTracking::Ordinary {
                            next.deferred_files.insert(
                                path.clone(),
                                DeferredFile {
                                    checksum: checksum_str(rendered),
                                    blocks_set: item.proposal_tracking == ProposalTracking::DeferredBlocking,
                                },
                            );
                        } else if let Some(checksum) = &item.rendered_checksum {
                            next.deferred_files.remove(path);
                            next.files.insert(path.clone(), checksum.clone());
                        }
                    }
                }
                Decision::Write | Decision::InSync => {
                    if let Some(checksum) = &item.rendered_checksum {
                        match &item.target {
                            Target::File { path } => {
                                let checksum_transfer = self.deferred_checksum_transfer_paths.contains(path);
                                if !checksum_transfer {
                                    next.deferred_files.remove(path);
                                }
                                next.files.insert(path.clone(), checksum.clone());
                            }
                            Target::Region { host, id } => {
                                let key = RegionKey {
                                    host: host.clone(),
                                    id: id.clone(),
                                };
                                next.regions.insert(key.clone(), checksum.clone());
                                if let Some(path) = &item.json_array_path {
                                    next.json_array_paths.insert(key, path.clone());
                                }
                            }
                        }
                    }
                }
                Decision::Remove | Decision::OrphanedKept => match &item.target {
                    Target::File { path } => {
                        next.files.remove(path);
                    }
                    Target::Region { host, id } => {
                        let key = RegionKey {
                            host: host.clone(),
                            id: id.clone(),
                        };
                        next.regions.remove(&key);
                        next.json_array_paths.remove(&key);
                    }
                },
                Decision::LeaveAlone => {
                    if item.proposal_tracking == ProposalTracking::Ordinary
                        && let Target::File { path } = &item.target
                    {
                        next.deferred_files.remove(path);
                    }
                }
            }
        }

        for (path, state) in &self.deferred_file_transfers {
            if let Some(state) = state
                && !next.deferred_files.contains_key(path)
            {
                next.deferred_files.insert(path.clone(), state.clone());
            }
        }
        next.deferred_files
            .retain(|path, _| should_keep_deferred_file(path, &self.items, self.recipe_set_held));

        next
    }
}

fn should_keep_deferred_file(path: &str, items: &[PlanItem], recipe_set_held: bool) -> bool {
    let retired = items.iter().any(|item| {
        matches!(item.decision, Decision::Remove | Decision::OrphanedKept)
            && matches!(&item.target, Target::File { path: retired } if retired == path)
    });
    if retired {
        return false;
    }
    items
        .iter()
        .any(|item| matches!(&item.target, Target::File { path: live } if live == path))
        || recipe_set_held && is_held_recipe_path(path)
}

fn is_held_recipe_path(path: &str) -> bool {
    let folded = path.to_ascii_lowercase();
    folded.starts_with(".anvil/container/")
        || folded.starts_with(".anvil/")
            && Path::new(&folded)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("just"))
}

fn write_section(out: &mut String, header: &str, items: &[&PlanItem]) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "{header}: {} item(s)", items.len());
    for item in items {
        let _ = writeln!(out, "  - {}", item.target.label());
    }
}

/// Join a repository-relative path to `repo_root` and verify that it resolves
/// inside it.
///
/// `Manifest::ensure_contained` rejects a path that escapes lexically, but a
/// path built entirely from ordinary components still lands outside the
/// repository when one of those components is a symlink pointing out of it.
/// The manifest is committed content, so a checkout can carry both the link and
/// the entry that names it, and the write, delete or proposal below would
/// follow it.
///
/// Resolution stops at the deepest ancestor that exists, because the path
/// itself frequently does not: a file anvil is about to create has nothing on
/// disk to resolve. That is sufficient, since a symlink can only be a component
/// that exists.
///
/// # Errors
///
/// Returns an error if the repository root cannot be resolved, or if the path
/// resolves outside it.
pub(crate) fn contained_path(repo_root: &Path, relpath: &str) -> Result<PathBuf, AppError> {
    let abs = repo_root.join(relpath);
    let root = repo_root
        .canonicalize()
        .into_app_err_with(|| format!("failed to resolve the repository root {}", repo_root.display()))?;

    let mut probe = abs.as_path();
    loop {
        match probe.canonicalize() {
            Ok(resolved) => {
                if !resolved.starts_with(&root) {
                    bail!(
                        "manifest path '{relpath}' resolves to {}, outside the repository at {}",
                        resolved.display(),
                        root.display()
                    );
                }
                return Ok(abs);
            }
            // Absent is the ordinary case: the path is a file anvil is about to
            // create, so the walk continues to whatever does exist above it.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // Anything else -- a directory that cannot be traversed, most of
            // all -- means the answer is unknown, not "absent". Treating it as
            // absent would step over the component that could not be resolved
            // and clear a path this function exists to check.
            Err(error) => {
                return Err(error).into_app_err_with(|| format!("failed to resolve {} while checking containment", probe.display()));
            }
        }
        // #[gamma::skip(stmt.delete_assign, reason = "without advancing to the parent, a missing target path is canonicalized forever")]
        probe = probe
            .parent()
            .expect("the walk reaches a filesystem root, which always resolves, before running out of components");
    }
}

pub(crate) fn write_file(path: &Path, content: &str) -> Result<(), AppError> {
    write_file_with(path, content, write_temporary_file)
}

fn write_file_with(path: &Path, content: &str, write_temporary: impl FnOnce(&Path, &str) -> Result<(), AppError>) -> Result<(), AppError> {
    let parent = path
        .parent()
        .expect("write_file targets are always repo-root-joined paths, which always have a parent");
    std::fs::create_dir_all(parent).into_app_err_with(|| format!("failed to create parent directory {}", parent.display()))?;
    let tmp = make_temp_path(path);
    // The destination was checked for containment, but the write lands on this
    // sibling first and it never was. A checkout can carry `Justfile.anvil-tmp`
    // as a link out of the tree just as easily as `Justfile`, and `fs::write`
    // opens with create+truncate, which follows one. Removing it first turns a
    // followed link into a replaced link; the name is anvil's own, so nothing
    // that belongs to the repository is at stake.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).into_app_err_with(|| format!("failed to clear the temporary file {}", tmp.display()));
        }
    }
    write_temporary(&tmp, content)?;
    std::fs::rename(&tmp, path).into_app_err_with(|| format!("failed to rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

fn write_temporary_file(path: &Path, content: &str) -> Result<(), AppError> {
    // Keep the raw write as a separate boundary so its failure context can be
    // tested deterministically without filesystem fault injection.
    fs::write(path, content).into_app_err_with(|| format!("failed to write {}", path.display()))
}

fn make_temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(std::ffi::OsString::from).unwrap_or_default();
    name.push(".anvil-tmp");
    path.with_file_name(name)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use ohno::app_err;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn ordinary_plan_items_never_claim_structural_json_ownership() {
        let target = || Target::Region {
            host: "settings.json".to_owned(),
            id: "ordinary".to_owned(),
        };
        for item in [
            PlanItem::repair_region("settings.json", "ordinary", "repaired".to_owned()),
            PlanItem::noop(target(), Decision::LeaveAlone),
            PlanItem::insync(target(), "checksum".to_owned()),
            PlanItem::write_file("owned.json", "{}".to_owned(), "checksum".to_owned()),
            PlanItem::patch_file("repository.json", "{}".to_owned()),
            PlanItem::propose_file("owned.json", "{}".to_owned(), "checksum".to_owned()),
            PlanItem::write_region(
                "settings.json",
                "ordinary",
                "body".to_owned(),
                "host".to_owned(),
                "checksum".to_owned(),
            ),
            PlanItem::remove_file("owned.json"),
            PlanItem::remove_region("settings.json", "ordinary", "remaining".to_owned()),
            PlanItem::orphaned_kept(target()),
        ] {
            assert_eq!(item.json_array_path, None, "{item:?}");
            assert!(!item.json_scanner, "{item:?}");
            let mut plan = Plan::default();
            plan.push(item);
            let next = plan.projected_manifest(&Manifest::default());
            assert!(next.json_array_paths.is_empty());
            assert!(next.json_scanner_hosts.is_empty());
        }
    }

    #[test]
    fn scanner_provenance_survives_an_ordinary_in_sync_region() {
        let mut plan = Plan::default();
        plan.push(
            PlanItem::insync(
                Target::Region {
                    host: "settings.json".to_owned(),
                    id: "ordinary".to_owned(),
                },
                "checksum".to_owned(),
            )
            .with_json_scanner(),
        );
        let next = plan.projected_manifest(&Manifest::default());
        assert_eq!(next.json_scanner_hosts, BTreeSet::from(["settings.json".to_owned()]));
        assert!(next.json_array_paths.is_empty());
        assert_eq!(next.region_checksum("settings.json", "ordinary"), Some("checksum"));
    }

    #[test]
    fn checksum_update_requires_a_matching_region_with_a_rendered_checksum() {
        let mut plan = Plan::default();
        plan.push(PlanItem::repair_region("config.json", "settings", "{}".to_owned()));
        plan.push(PlanItem::insync(
            Target::Region {
                host: "config.json".to_owned(),
                id: "other".to_owned(),
            },
            "checksum".to_owned(),
        ));

        assert!(!plan.region_has_checksum_update("config.json", "settings"));
        assert!(plan.region_has_checksum_update("config.json", "other"));
    }

    /// Only owned files propose: a managed region's proposal would be a sidecar
    /// nobody can apply, because moving it over the host would replace the
    /// repository's own content around the region as well. The arm that says so
    /// is a real invariant, and a test that fires it is what keeps it from
    /// being quietly relaxed into a silent no-op.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    #[should_panic(expected = "only owned files can propose")]
    fn a_region_that_proposes_is_refused_rather_than_written() {
        let tmp = TempDir::new().unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem {
            target: Target::Region {
                host: "deny.toml".to_owned(),
                id: "anvil-deny-advisories".to_owned(),
            },
            decision: Decision::Propose,
            rendered: Some("[advisories]\n".to_owned()),
            spliced_host: None,
            rendered_checksum: None,
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        });

        drop(plan.apply_files(tmp.path()));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn an_existing_temporary_sibling_is_cleared_and_the_write_proceeds() {
        // The removal succeeding is its own case: an ordinary run finds nothing
        // there and takes the NotFound arm instead. Only the unix symlink test
        // reached this one, so it was uncovered on Windows and the coverage
        // gate caught it.
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("Justfile");
        std::fs::write(tmp.path().join("Justfile.anvil-tmp"), "stale").unwrap();

        write_file(&target, "written").unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "written");
        assert!(
            !tmp.path().join("Justfile.anvil-tmp").exists(),
            "the temporary file must not survive the rename"
        );
    }
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_temporary_sibling_that_cannot_be_cleared_stops_the_write() {
        // Only a missing temporary file is absorbed. Anything else means the
        // name is occupied by something the write cannot go through, and
        // continuing would report the failure against the wrong path. A
        // directory occupies it here because `remove_file` refuses one on every
        // platform, without needing a permission the test may not have.
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("Justfile");
        std::fs::create_dir(tmp.path().join("Justfile.anvil-tmp")).unwrap();

        let err = write_file(&target, "written").unwrap_err();

        assert!(
            format!("{err}").contains("failed to clear the temporary file"),
            "the failure must name the step that could not proceed, got: {err}"
        );
        assert!(!target.exists(), "the destination must be left untouched");
    }
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_linked_temporary_sibling_is_replaced_rather_than_followed() {
        // The destination is containment-checked, but the write lands on
        // `<path>.anvil-tmp` first. `fs::write` opens with create+truncate,
        // which follows a link, so a checkout carrying that name as a link out
        // of the tree would have the content written wherever it points.
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "untouched").unwrap();
        let target = tmp.path().join("Justfile");
        std::os::unix::fs::symlink(&outside, tmp.path().join("Justfile.anvil-tmp")).unwrap();

        write_file(&target, "written").unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "written");
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "untouched",
            "the write followed the link out of the tree"
        );
    }
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_path_inside_the_repository_is_joined_as_given() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("a")).unwrap();
        std::fs::write(tmp.path().join("a/b.txt"), "x").unwrap();

        assert_eq!(contained_path(tmp.path(), "a/b.txt").unwrap(), tmp.path().join("a/b.txt"));
        // A file anvil is about to create has nothing on disk to resolve, so
        // the walk has to fall back to the deepest ancestor that does.
        assert_eq!(
            contained_path(tmp.path(), "a/new/deeper/c.txt").unwrap(),
            tmp.path().join("a/new/deeper/c.txt")
        );
    }

    #[cfg_attr(miri, ignore = "canonicalizes a missing path; miri isolation forbids it")]
    #[test]
    fn a_missing_repository_root_returns_an_error() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("missing-repository");
        let err = contained_path(&missing, "file.txt").unwrap_err();
        assert!(err.to_string().contains("failed to resolve the repository root"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_path_that_resolves_outside_the_repository_is_refused() {
        // The last line of defence, so it must hold on its own rather than
        // assuming the manifest's lexical guard has already run.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(tmp.path().join("outside")).unwrap();

        let err = contained_path(&root, "../outside").unwrap_err();
        assert!(
            format!("{err}").contains("outside the repository"),
            "expected a containment error, got: {err}"
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_component_that_cannot_be_resolved_is_an_error_not_an_absence() {
        // Absent means "keep walking up"; anything else means the answer is
        // unknown. Treating a traversal failure as absence would step over the
        // component that could not be resolved and clear a path this function
        // exists to check. A regular file standing where a directory is
        // expected produces that failure on every platform, and needs no
        // permission the test may not have.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();

        // The two platforms reach the same state by different routes: a regular
        // file standing where a directory is expected on unix, which fails with
        // ENOTDIR, and a name the filesystem rejects outright on Windows, where
        // that same shape reports NotFound instead.
        //
        // Neither depends on a permission. An earlier version used a directory
        // with no search bit, which root ignores -- so it passed for an ordinary
        // user and failed inside the container, where the run is often root.
        #[cfg(unix)]
        let relative = {
            std::fs::write(root.join("notadir"), "regular file").unwrap();
            "notadir/inner/file.txt"
        };
        #[cfg(windows)]
        let relative = "in|valid/file.txt";

        let err = contained_path(&root, relative).expect_err("an unresolvable component must not read as absent");

        assert!(
            format!("{err}").contains("checking containment"),
            "the failure must name what it was doing, got: {err}"
        );
    }
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_symlinked_component_cannot_carry_a_write_out_of_the_repository() {
        // The manifest is committed content, so one commit can add both a link
        // that leaves the tree and an entry naming a path through it. Every
        // component here is ordinary, so the lexical guard passes it.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

        let err = contained_path(&root, "escape/victim.txt").unwrap_err();
        assert!(
            format!("{err}").contains("outside the repository"),
            "expected a containment error, got: {err}"
        );
    }

    #[test]
    fn empty_plan_is_in_sync() {
        let plan = Plan::default();
        assert!(!plan.has_changes());
        assert_eq!(plan.dry_run_exit_code(), 0);
        assert_eq!(plan.summary(None), "cargo-anvil plan: 0 item(s)\n");
    }

    #[test]
    fn repository_file_patches_apply_without_claiming_ownership() {
        let mut plan = Plan::default();
        plan.push(PlanItem::patch_file(".github/dependabot.yml", "patched".to_owned()));
        assert_eq!(plan.dry_run_exit_code(), 1);
        assert_eq!(
            plan.summary(None),
            "cargo-anvil plan: 1 item(s)\nWill update: 1 item(s)\n  - .github/dependabot.yml\n"
        );
        assert_eq!(plan.projected_manifest(&Manifest::default()), Manifest::default());

        let root = Path::new("memory");
        let mut written = false;
        plan.apply_files_with(
            root,
            (
                |_, path| Ok(path.to_owned()),
                |root, path| Ok(root.join(path)),
                |path, text| {
                    assert_eq!(path, root.join(".github/dependabot.yml"));
                    assert_eq!(text, "patched");
                    written = true;
                    Ok(())
                },
                |_| panic!("patching a repository file must never delete anything"),
            ),
        )
        .unwrap();
        assert!(written);
    }

    #[test]
    fn survivor_repository_patches_and_untracked_region_repairs_have_distinct_summaries() {
        let mut plan = Plan::default();
        plan.push(PlanItem::patch_file(".github/dependabot.yml", "patched".to_owned()));
        plan.push(PlanItem::repair_region("config.toml", "settings", "repaired".to_owned()));
        assert_eq!(
            plan.summary(None),
            concat!(
                "cargo-anvil plan: 2 item(s)\n",
                "Will create: 1 item(s)\n  - config.toml [settings]\n",
                "Will update: 1 item(s)\n  - .github/dependabot.yml\n",
            )
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table keeps every constructor's complete state contract comparable"
    )]
    fn plan_item_constructors_set_only_their_documented_payloads() {
        let cases = [
            PlanItem::repair_region("host", "id", "spliced".to_owned()),
            PlanItem::noop(Target::File { path: "noop".to_owned() }, Decision::LeaveAlone),
            PlanItem::insync(Target::File { path: "sync".to_owned() }, "sync-sum".to_owned()),
            PlanItem::write_file("write", "body".to_owned(), "body-sum".to_owned()),
            PlanItem::write_missing_file("missing-tracked", "body".to_owned(), "sum".to_owned(), true, true),
            PlanItem::write_missing_file("missing-new", "body".to_owned(), "sum".to_owned(), false, false),
            PlanItem::patch_file("repository", "patch".to_owned()),
            PlanItem::propose_file("propose", "proposal".to_owned(), "proposal-sum".to_owned()),
            PlanItem::write_region(
                "host",
                "id",
                "region-body".to_owned(),
                "region-splice".to_owned(),
                "region-sum".to_owned(),
            ),
            PlanItem::remove_file("remove"),
            PlanItem::remove_region("host", "id", "removed-splice".to_owned()),
            PlanItem::orphaned_kept(Target::File { path: "orphan".to_owned() }),
        ];
        assert!(cases.iter().all(|item| item.proposal_tracking == ProposalTracking::Ordinary));
        let actual: Vec<_> = cases
            .iter()
            .map(|item| {
                (
                    item.decision,
                    item.rendered.as_deref(),
                    item.spliced_host.as_deref(),
                    item.rendered_checksum.as_deref(),
                    item.file_has_pending_template_update,
                    item.missing_file,
                    item.proposal_pending,
                )
            })
            .collect();
        assert_eq!(
            actual,
            [
                (
                    Decision::Write,
                    None,
                    Some("spliced"),
                    None,
                    false,
                    MissingFile::PresentTracked,
                    false
                ),
                (Decision::LeaveAlone, None, None, None, false, MissingFile::PresentTracked, false),
                (
                    Decision::InSync,
                    None,
                    None,
                    Some("sync-sum"),
                    false,
                    MissingFile::PresentTracked,
                    false
                ),
                (
                    Decision::Write,
                    Some("body"),
                    None,
                    Some("body-sum"),
                    true,
                    MissingFile::PresentTracked,
                    false
                ),
                (Decision::Write, Some("body"), None, Some("sum"), true, MissingFile::Tracked, false),
                (
                    Decision::Write,
                    Some("body"),
                    None,
                    Some("sum"),
                    false,
                    MissingFile::Untracked,
                    false
                ),
                (
                    Decision::Write,
                    Some("patch"),
                    None,
                    None,
                    false,
                    MissingFile::PresentTracked,
                    false
                ),
                (
                    Decision::Propose,
                    Some("proposal"),
                    None,
                    Some("proposal-sum"),
                    false,
                    MissingFile::PresentTracked,
                    false
                ),
                (
                    Decision::Write,
                    Some("region-body"),
                    Some("region-splice"),
                    Some("region-sum"),
                    false,
                    MissingFile::PresentTracked,
                    false,
                ),
                (Decision::Remove, None, None, None, false, MissingFile::PresentTracked, false),
                (
                    Decision::Remove,
                    None,
                    Some("removed-splice"),
                    None,
                    false,
                    MissingFile::PresentTracked,
                    false
                ),
                (Decision::OrphanedKept, None, None, None, false, MissingFile::PresentTracked, false),
            ]
        );
    }

    #[test]
    fn zz_coupling_uses_only_coupled_file_state() {
        let mut plan = Plan::default();
        plan.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/checks.just".into(),
                },
                Decision::LeaveAlone,
            )
            .with_owned_file_state(false, true),
        );
        plan.push(PlanItem::write_file(".anvil/groups.just", "groups\n".into(), "groups-sum".into()));
        plan.push(PlanItem::write_file("outside.txt", "outside\n".into(), "outside-sum".into()));
        let mut requested = Vec::new();

        plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/groups.just"], |path| {
            requested.push(path.to_owned());
            Ok(path == ".anvil/checks.just")
        })
        .unwrap();

        assert_eq!(requested, [".anvil/checks.just"]);
        assert!(plan.recipe_set_is_held());
        assert!(plan.items[0].proposal_pending);
        assert_eq!(plan.items[1].decision, Decision::Propose);
        assert_eq!(plan.items[1].rendered_checksum.as_deref(), Some("groups-sum"));
        assert_eq!(plan.items[2].decision, Decision::Write);
    }

    #[test]
    fn zz_one_pending_proposal_holds_the_set_without_a_pending_write() {
        let mut plan = Plan::default();
        for path in [".anvil/checks.just", ".anvil/groups.just"] {
            plan.push(PlanItem::noop(Target::File { path: path.into() }, Decision::LeaveAlone).with_owned_file_state(false, true));
        }

        plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/groups.just"], |path| {
            Ok(path.ends_with("checks.just"))
        })
        .unwrap();

        assert!(plan.items[0].proposal_pending);
        assert!(!plan.items[1].proposal_pending);
        assert!(plan.recipe_set_is_held());
    }

    #[test]
    fn zz_persisted_blocking_proposal_holds_without_a_sidecar() {
        let mut plan = Plan::default();
        plan.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/checks.just".into(),
                },
                Decision::LeaveAlone,
            )
            .with_deferred_proposal(),
        );

        plan.couple_owned_file_updates(&[".anvil/checks.just"], |_| Ok(false)).unwrap();

        assert!(plan.recipe_set_is_held());
    }

    #[test]
    fn zz_held_set_defers_an_untracked_missing_file_even_when_its_template_is_not_changed() {
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file(".anvil/checks.just", "checks\n".into(), "checks-sum".into()).with_owned_file_state(false, true));
        plan.push(PlanItem::write_missing_file(
            ".anvil/setup.just",
            "setup\n".into(),
            "setup-sum".into(),
            false,
            false,
        ));

        plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/setup.just"], |_| Ok(false))
            .unwrap();

        assert_eq!(plan.items[1].decision, Decision::Propose);
        assert_eq!(plan.items[1].proposal_tracking, ProposalTracking::DeferredSibling);
    }

    #[test]
    fn zz_coupling_propagates_proposal_lookup_errors() {
        let mut plan = Plan::default();
        plan.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/checks.just".into(),
                },
                Decision::LeaveAlone,
            )
            .with_owned_file_state(false, true),
        );

        let error = plan
            .couple_owned_file_updates(&[".anvil/checks.just"], |_| Err(app_err!("proposal lookup failed")))
            .unwrap_err();

        assert_eq!(error.to_string(), "proposal lookup failed");
    }

    #[test]
    fn zz_coupling_rejects_only_partial_untracked_recipe_adoption() {
        let proposal =
            PlanItem::propose_file(".anvil/checks.just", "checks\n".into(), "checks-sum".into()).with_owned_file_state(false, false);
        let missing = PlanItem::write_missing_file(".anvil/setup.just", "setup\n".into(), "setup-sum".into(), true, false);
        let mut unsafe_plan = Plan::default();
        unsafe_plan.push(proposal.clone());
        unsafe_plan.push(missing.clone());
        assert!(
            unsafe_plan
                .couple_owned_file_updates(&[".anvil/checks.just", ".anvil/setup.just"], |_| Ok(false))
                .is_err()
        );

        let mut noncoupled_plan = Plan::default();
        noncoupled_plan.push(proposal);
        noncoupled_plan.push(missing);
        noncoupled_plan
            .couple_owned_file_updates(&[".anvil/checks.just"], |_| Ok(false))
            .unwrap();
        assert!(noncoupled_plan.recipe_set_is_held());
    }

    #[test]
    fn zz_coupling_does_not_use_noncoupled_state() {
        let mut plan = Plan::default();
        plan.push(
            PlanItem::noop(
                Target::File {
                    path: "outside-custom".into(),
                },
                Decision::LeaveAlone,
            )
            .with_owned_file_state(false, true)
            .with_deferred_proposal(),
        );
        plan.push(
            PlanItem::noop(
                Target::File {
                    path: "outside-ordinary".into(),
                },
                Decision::LeaveAlone,
            )
            .with_owned_file_state(false, true),
        );
        plan.push(PlanItem::write_file("outside-write", "outside\n".into(), "outside-sum".into()));
        let mut callback_called = false;
        plan.couple_owned_file_updates(&[".anvil/checks.just"], |_| {
            callback_called = true;
            Err(app_err!("non-coupled lookup"))
        })
        .unwrap();
        assert!(!plan.recipe_set_is_held());
        assert!(!callback_called);

        let mut plan = Plan::default();
        plan.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/checks.just".into(),
                },
                Decision::LeaveAlone,
            )
            .with_owned_file_state(false, true),
        );
        plan.push(PlanItem::noop(
            Target::File {
                path: ".anvil/groups.just".into(),
            },
            Decision::InSync,
        ));
        plan.push(PlanItem::write_file(".anvil/setup.just", "setup\n".into(), "setup-sum".into()));
        plan.items[2].file_has_pending_template_update = true;
        plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/groups.just", ".anvil/setup.just"], |_| Ok(false))
            .unwrap();
        assert!(plan.recipe_set_is_held());
        assert_eq!(plan.items[2].decision, Decision::Propose);
    }

    #[test]
    fn zz_hold_does_not_mark_ordinary_leave_alone_siblings_as_deferred_blockers() {
        let mut previous = Manifest::default();
        previous.deferred_files.insert(
            ".anvil/groups.just".into(),
            DeferredFile {
                checksum: "stale".into(),
                blocks_set: true,
            },
        );
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file(".anvil/checks.just", "checks\n".into(), "checks-sum".into()).with_owned_file_state(false, true));
        plan.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/groups.just".into(),
                },
                Decision::LeaveAlone,
            )
            .with_owned_file_state(false, true),
        );

        plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/groups.just"], |_| Ok(false))
            .unwrap();
        let manifest = plan.projected_manifest(&previous);

        assert!(manifest.deferred_files.contains_key(".anvil/checks.just"));
        assert!(!manifest.deferred_files.contains_key(".anvil/groups.just"));
    }

    #[test]
    fn zz_coupling_checks_untracked_adoption_state_per_item() {
        let tracked_proposal =
            PlanItem::propose_file(".anvil/checks.just", "checks\n".into(), "sum".into()).with_owned_file_state(false, true);
        let untracked_proposal =
            PlanItem::propose_file(".anvil/checks.just", "checks\n".into(), "sum".into()).with_owned_file_state(false, false);
        let tracked_missing = PlanItem::write_missing_file(".anvil/setup.just", "setup\n".into(), "sum".into(), true, true);
        let untracked_missing = PlanItem::write_missing_file(".anvil/setup.just", "setup\n".into(), "sum".into(), true, false);

        for (proposal, missing, should_fail) in [
            (tracked_proposal, untracked_missing.clone(), false),
            (untracked_proposal.clone(), tracked_missing, false),
            (untracked_proposal, untracked_missing, true),
        ] {
            let mut plan = Plan::default();
            plan.push(proposal);
            plan.push(missing);
            let result = plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/setup.just"], |_| Ok(false));
            assert_eq!(result.is_err(), should_fail);
        }

        let mut nonproposal = Plan::default();
        nonproposal.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/checks.just".into(),
                },
                Decision::InSync,
            )
            .with_owned_file_state(false, false),
        );
        nonproposal.push(PlanItem::write_missing_file(
            ".anvil/setup.just",
            "setup\n".into(),
            "sum".into(),
            true,
            false,
        ));
        nonproposal
            .couple_owned_file_updates(&[".anvil/checks.just", ".anvil/setup.just"], |_| Ok(false))
            .unwrap();

        let mut nonwrite = Plan::default();
        nonwrite.push(PlanItem::propose_file(".anvil/checks.just", "checks\n".into(), "sum".into()).with_owned_file_state(false, false));
        nonwrite.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/setup.just".into(),
                },
                Decision::InSync,
            )
            .with_owned_file_state(true, false),
        );
        nonwrite
            .couple_owned_file_updates(&[".anvil/checks.just", ".anvil/setup.just"], |_| Ok(false))
            .unwrap();

        let mut noncoupled_proposal = Plan::default();
        noncoupled_proposal.push(PlanItem::propose_file("outside", "outside\n".into(), "sum".into()).with_owned_file_state(false, false));
        noncoupled_proposal.push(PlanItem::write_missing_file(
            ".anvil/setup.just",
            "setup\n".into(),
            "sum".into(),
            true,
            false,
        ));
        noncoupled_proposal
            .couple_owned_file_updates(&[".anvil/setup.just"], |_| Ok(false))
            .unwrap();
    }

    #[test]
    fn zz_coupling_ignores_noncoupled_proposals_and_pending_writes() {
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file("outside-proposal", "outside\n".into(), "outside-sum".into()));
        plan.push(PlanItem::write_file(
            "outside-write",
            "outside\n".into(),
            "outside-write-sum".into(),
        ));
        plan.items[1].file_has_pending_template_update = true;
        plan.push(PlanItem::noop(
            Target::File {
                path: ".anvil/checks.just".into(),
            },
            Decision::InSync,
        ));

        plan.couple_owned_file_updates(&[".anvil/checks.just"], |_| Ok(false)).unwrap();

        assert!(!plan.recipe_set_is_held());
        assert_eq!(plan.items[1].decision, Decision::Write);
    }

    #[test]
    fn zz_coupling_pending_update_requires_a_coupled_pending_write() {
        let customized = || {
            PlanItem::noop(
                Target::File {
                    path: ".anvil/checks.just".into(),
                },
                Decision::LeaveAlone,
            )
            .with_owned_file_state(false, true)
        };

        for item in [
            {
                let mut item = PlanItem::write_file("outside", "outside\n".into(), "sum".into());
                item.file_has_pending_template_update = true;
                item
            },
            {
                let mut item = PlanItem::noop(
                    Target::File {
                        path: ".anvil/groups.just".into(),
                    },
                    Decision::InSync,
                );
                item.file_has_pending_template_update = true;
                item
            },
            {
                let mut item = PlanItem::write_file(".anvil/groups.just", "groups\n".into(), "sum".into());
                item.file_has_pending_template_update = false;
                item
            },
        ] {
            let mut plan = Plan::default();
            plan.push(customized());
            plan.push(item);
            plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/groups.just"], |_| Ok(false))
                .unwrap();
            assert!(!plan.recipe_set_is_held());
            assert_ne!(plan.items[1].decision, Decision::Propose);
        }
    }

    #[test]
    fn zz_coupling_continues_after_noncoupled_items() {
        let mut plan = Plan::default();
        plan.push(PlanItem::write_file("outside", "outside\n".into(), "outside-sum".into()));
        plan.push(PlanItem::propose_file(".anvil/checks.just", "checks\n".into(), "checks-sum".into()));
        plan.push(PlanItem::write_file(".anvil/groups.just", "groups\n".into(), "groups-sum".into()));

        plan.couple_owned_file_updates(&[".anvil/checks.just", ".anvil/groups.just"], |_| Ok(false))
            .unwrap();

        assert_eq!(plan.items[0].decision, Decision::Write);
        assert_eq!(plan.items[2].decision, Decision::Propose);
    }

    #[test]
    fn zz_owned_file_planning_records_disk_and_manifest_state() {
        let root = Path::new("repo");
        let existing = crate::emit::owned_file::plan_owned_file(root, &Manifest::default(), "file", "template\n", |_| {
            Ok(Some("custom\n".to_owned()))
        })
        .unwrap();
        assert_eq!(existing.decision, Decision::Propose);
        assert_eq!(existing.missing_file, MissingFile::PresentUntracked);

        let mut manifest = Manifest::default();
        manifest.set_file("file", "old-sum");
        let missing = crate::emit::owned_file::plan_owned_file(root, &manifest, "file", "template\n", |_| Ok(None)).unwrap();
        assert_eq!(missing.decision, Decision::Write);
        assert_eq!(missing.missing_file, MissingFile::Tracked);
    }

    #[test]
    fn zz_file_was_missing_requires_missing_state_and_exact_path() {
        let mut plan = Plan::default();
        plan.push(PlanItem::write_missing_file("tracked", "body".into(), "sum".into(), true, true));
        plan.push(PlanItem::write_missing_file("untracked", "body".into(), "sum".into(), true, false));
        plan.push(PlanItem::write_file("present", "body".into(), "sum".into()));

        assert!(plan.file_was_missing("tracked"));
        assert!(plan.file_was_missing("untracked"));
        assert!(!plan.file_was_missing("present"));
        assert!(!plan.file_was_missing("other"));
    }

    #[test]
    fn plan_with_write_is_out_of_sync() {
        let mut plan = Plan::default();
        plan.push(PlanItem::write_file("a.txt", "x".into(), "sha256:1".into()));
        assert!(plan.has_changes());
        assert_eq!(plan.dry_run_exit_code(), 1);
    }

    #[test]
    fn plan_with_only_in_sync_items_is_in_sync() {
        let mut plan = Plan::default();
        plan.push(PlanItem::noop(Target::File { path: "a.txt".into() }, Decision::InSync));
        plan.push(PlanItem::noop(
            Target::Region {
                host: "Justfile".into(),
                id: "x".into(),
            },
            Decision::LeaveAlone,
        ));
        assert!(!plan.has_changes());
    }

    #[test]
    fn zz_coupling_skips_non_recipe_items_without_reporting_deferral() {
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file(
            ".anvil/checks.just",
            "checks new\n".into(),
            "checks-sum".into(),
        ));
        plan.push(PlanItem::write_file("outside.txt", "outside\n".into(), "outside-sum".into()));

        plan.couple_owned_file_updates(&[".anvil/checks.just"], |_| Ok(false)).unwrap();

        assert!(plan.recipe_set_is_held());
        assert_eq!(plan.items[1].decision, Decision::Write);
        assert_eq!(plan.notes(), &[] as &[String]);
    }

    #[test]
    fn manifest_only_update_is_reported_as_a_change() {
        let mut plan = Plan::default();
        plan.set_manifest_update_required(true);

        assert!(plan.has_changes());
        assert_eq!(plan.dry_run_exit_code(), 1);
        assert!(plan.summary(None).contains(".anvil/manifest.toml"));
    }

    #[test]
    fn summary_categorizes_items() {
        let mut plan = Plan::default();
        // A fresh write (no prior manifest entry).
        plan.push(PlanItem::write_file("a.txt", "x".into(), "sha256:1".into()));
        // An item that was previously rendered and is now in sync.
        plan.push(PlanItem::noop(Target::File { path: "b.txt".into() }, Decision::InSync));
        // No previous manifest → no "Will update" distinction, but the
        // categories still render.
        let s = plan.summary(Some(&Manifest::default()));
        assert!(s.contains("Will create: 1 item(s)"), "summary:\n{s}");
        assert!(s.contains("- a.txt"));
        assert!(s.contains("Unchanged: 1 item(s)"));
        // b.txt is in-sync — listed in the unchanged count, not enumerated by path.
        assert!(!s.contains("- b.txt"));
    }

    #[test]
    fn summary_lists_planning_notes() {
        let mut plan = Plan::default();
        plan.note("remove the repository key to adopt the managed value");

        let summary = plan.summary(None);

        assert!(summary.contains("Notes: 1 item(s)"));
        assert!(summary.contains("- remove the repository key to adopt the managed value"));
    }

    #[test]
    fn refusal_is_distinct_and_fails_dry_run() {
        let mut plan = Plan::default();
        plan.refusal("could not safely inspect .delta.toml");

        assert!(!plan.has_changes());
        assert_eq!(plan.refusals(), ["could not safely inspect .delta.toml"]);
        assert_eq!(plan.dry_run_exit_code(), 1);
        let summary = plan.summary(None);
        assert!(summary.contains("Refused: 1 item(s)"));
        assert!(summary.contains("- could not safely inspect .delta.toml"));
        assert!(!summary.contains("Notes:"));
    }

    #[test]
    fn summary_distinguishes_create_from_update() {
        let mut plan = Plan::default();
        plan.push(PlanItem::write_file("new.txt", "x".into(), "sha256:1".into()));
        plan.push(PlanItem::write_file("existing.txt", "y".into(), "sha256:2".into()));
        let mut prev = Manifest::default();
        prev.set_file("existing.txt", "sha256:old");
        let s = plan.summary(Some(&prev));
        assert!(s.contains("Will create: 1 item(s)"), "summary:\n{s}");
        assert!(s.contains("- new.txt"));
        assert!(s.contains("Will update: 1 item(s)"));
        assert!(s.contains("- existing.txt"));
    }

    #[test]
    fn summary_lists_removal_and_orphan_sections() {
        // Plan items with the new Remove / OrphanedKept decisions surface
        // in dedicated summary sections — they replaced the older
        // implicit "Stale manifest entries" footer because removal is
        // now an explicit plan action rather than a side effect of
        // apply().
        let mut plan = Plan::default();
        plan.push(PlanItem::remove_file("dropped.txt"));
        plan.push(PlanItem::orphaned_kept(Target::Region {
            host: "Justfile".into(),
            id: "anvil-old".into(),
        }));
        let s = plan.summary(None);
        assert!(s.contains("Will remove: 1 item(s)"));
        assert!(s.contains("- dropped.txt"));
        assert!(s.contains("No longer managed (left in place; ownership transferred): 1 item(s)"));
        assert!(s.contains("- Justfile [anvil-old]"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_writes_owned_file() {
        let tmp = TempDir::new().unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::write_file("subdir/a.txt", "hello\n".into(), "sha256:abcd".into()));
        let m = plan.apply(tmp.path(), &Manifest::default()).unwrap();
        let written = std::fs::read_to_string(tmp.path().join("subdir/a.txt")).unwrap();
        assert_eq!(written, "hello\n");
        assert_eq!(m.files.get("subdir/a.txt").map(String::as_str), Some("sha256:abcd"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_carries_provenance_forward() {
        // apply preserves the previous lock's provenance fields; run_update
        // is what stamps the current tool's identity on save.
        let tmp = TempDir::new().unwrap();
        let plan = Plan::default();
        let prev = Manifest {
            tool: Some("forge2".into()),
            tool_version: Some("1.2.3".into()),
            catalog_checksum: Some("sha256:feed".into()),
            ..Manifest::default()
        };
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert_eq!(next.tool.as_deref(), Some("forge2"));
        assert_eq!(next.tool_version.as_deref(), Some("1.2.3"));
        assert_eq!(next.catalog_checksum.as_deref(), Some("sha256:feed"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_writes_ordinary_proposed_file_sibling_and_bumps_manifest() {
        let tmp = TempDir::new().unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file("a.txt", "new content\n".into(), "sha256:newt".into()));
        let m = plan.apply(tmp.path(), &Manifest::default()).unwrap();
        assert!(tmp.path().join("a.txt.anvil-proposed").is_file());
        assert!(!tmp.path().join("a.txt").exists());
        assert_eq!(m.files.get("a.txt").map(String::as_str), Some("sha256:newt"));
        assert!(m.deferred_files.is_empty());
    }

    #[test]
    fn projected_manifest_distinguishes_ordinary_and_deferred_proposals() {
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file("ordinary", "ordinary\n".into(), "ordinary-sum".into()));
        plan.push(PlanItem::propose_file("deferred", "deferred\n".into(), "deferred-sum".into()));
        plan.items[1].proposal_tracking = ProposalTracking::DeferredBlocking;

        let manifest = plan.projected_manifest(&Manifest::default());

        assert_eq!(manifest.files.get("ordinary").map(String::as_str), Some("ordinary-sum"));
        let deferred = manifest.deferred_files.get("deferred").unwrap();
        assert_eq!(deferred.checksum, checksum_str("deferred\n"));
    }

    #[test]
    fn projected_manifest_clears_stale_deferred_state_for_ordinary_decisions() {
        let mut previous = Manifest::default();
        for path in ["ORDINARY", "LEFT-ALONE", "REMOVED", "DEFERRED"] {
            previous.deferred_files.insert(
                path.into(),
                DeferredFile {
                    checksum: "stale".into(),
                    blocks_set: true,
                },
            );
        }
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file("ordinary", "body\n".into(), "current".into()));
        plan.push(PlanItem::noop(Target::File { path: "left-alone".into() }, Decision::LeaveAlone));
        plan.push(PlanItem::remove_file("removed"));
        plan.push(PlanItem::propose_file("deferred", "deferred\n".into(), "deferred".into()));
        plan.items[3].proposal_tracking = ProposalTracking::DeferredSibling;

        let manifest = plan.projected_manifest(&previous);

        assert_eq!(manifest.deferred_files.len(), 1);
        assert!(manifest.deferred_files.contains_key("deferred"));
        assert_eq!(manifest.files.get("ordinary").map(String::as_str), Some("current"));
    }

    #[test]
    fn projected_manifest_transfers_deferred_state_to_the_case_renamed_key() {
        let state = DeferredFile {
            checksum: "deferred".into(),
            blocks_set: false,
        };
        let mut previous = Manifest::default();
        previous.deferred_files.insert("Groups".into(), state.clone());
        previous.deferred_files.insert(
            "other".into(),
            DeferredFile {
                checksum: "other".into(),
                blocks_set: true,
            },
        );
        let mut plan = Plan::default();
        plan.retain_deferred_file("groups".into(), Some(state.clone()));
        plan.push_case_renamed_checksum_transfer("groups".into(), "live".into());
        plan.push(PlanItem::orphaned_kept(Target::File { path: "Groups".into() }));

        let manifest = plan.projected_manifest(&previous);

        assert_eq!(manifest.deferred_files.get("groups"), Some(&state));
        assert!(!manifest.deferred_files.contains_key("Groups"));
        assert!(!manifest.deferred_files.contains_key("other"));

        let mut superseded = Plan::default();
        superseded.retain_deferred_file("groups".into(), Some(state));
        superseded.retain_deferred_file(
            "other-new".into(),
            Some(DeferredFile {
                checksum: "other-transfer".into(),
                blocks_set: true,
            }),
        );
        superseded.push(PlanItem::propose_file("groups", "fresh\n".into(), "fresh".into()));
        superseded.items[0].proposal_tracking = ProposalTracking::DeferredSibling;
        superseded.push(PlanItem::orphaned_kept(Target::File { path: "Groups".into() }));
        superseded.push_case_renamed_checksum_transfer("other-new".into(), "other-live".into());

        let manifest = superseded.projected_manifest(&previous);

        assert_eq!(
            manifest.deferred_files.get("groups"),
            Some(&DeferredFile {
                checksum: checksum_str("fresh\n"),
                blocks_set: false,
            })
        );
        assert!(!manifest.deferred_files.contains_key("Groups"));
    }

    #[test]
    fn projected_manifest_preserves_deferred_only_for_marked_checksum_transfers() {
        let previous = || {
            let mut manifest = Manifest::default();
            manifest.deferred_files.insert(
                "file".into(),
                DeferredFile {
                    checksum: "deferred".into(),
                    blocks_set: false,
                },
            );
            manifest
        };

        let mut write = Plan::default();
        write.deferred_file_transfers.insert("file".into(), None);
        write.push(PlanItem::write_file("file", "new".into(), "new".into()));
        assert!(write.projected_manifest(&previous()).deferred_files.is_empty());

        let mut ordinary_insync = Plan::default();
        ordinary_insync.deferred_file_transfers.insert("file".into(), None);
        ordinary_insync.push(PlanItem::insync(Target::File { path: "file".into() }, "live".into()));
        assert!(ordinary_insync.projected_manifest(&previous()).deferred_files.is_empty());

        let mut transfer = Plan::default();
        transfer.deferred_file_transfers.insert("file".into(), None);
        transfer.push_case_renamed_checksum_transfer("file".into(), "live".into());
        assert!(transfer.projected_manifest(&previous()).deferred_files.contains_key("file"));
    }

    #[test]
    fn ordinary_leave_alone_lookup_requires_all_item_properties() {
        let mut plan = Plan::default();
        plan.push(PlanItem::noop(Target::File { path: "match".into() }, Decision::LeaveAlone));
        plan.push(PlanItem::noop(Target::File { path: "deferred".into() }, Decision::LeaveAlone).with_deferred_proposal());
        plan.push(PlanItem::insync(Target::File { path: "insync".into() }, "sum".into()));

        assert!(plan.file_is_ordinary_leave_alone("match"));
        assert!(!plan.file_is_ordinary_leave_alone("other"));
        assert!(!plan.file_is_ordinary_leave_alone("deferred"));
        assert!(!plan.file_is_ordinary_leave_alone("insync"));
    }

    #[test]
    fn ordinary_proposal_clears_same_path_deferred_state() {
        let mut previous = Manifest::default();
        previous.deferred_files.insert(
            "file".into(),
            DeferredFile {
                checksum: "stale".into(),
                blocks_set: true,
            },
        );
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file("file", "fresh".into(), "fresh".into()));

        assert!(plan.projected_manifest(&previous).deferred_files.is_empty());
    }

    #[test]
    fn normal_write_clears_deferred_state_on_a_registered_rename() {
        let mut previous = Manifest::default();
        previous.deferred_files.insert(
            "file".into(),
            DeferredFile {
                checksum: "stale".into(),
                blocks_set: true,
            },
        );
        let mut plan = Plan::default();
        plan.deferred_file_transfers.insert("file".into(), None);
        plan.push(PlanItem::write_file("file", "fresh".into(), "fresh".into()));

        assert!(plan.projected_manifest(&previous).deferred_files.is_empty());
    }

    #[test]
    fn retired_item_is_not_live_deferred_ownership() {
        let orphan = PlanItem::orphaned_kept(Target::File { path: "file".into() });
        assert!(!should_keep_deferred_file("file", &[orphan], false));
    }

    #[test]
    fn retired_recipe_is_not_preserved_by_the_hold_fallback() {
        let remove = PlanItem::remove_file(".anvil/retired.just");
        assert!(!should_keep_deferred_file(".anvil/retired.just", &[remove], true));
    }

    #[test]
    fn projected_manifest_retires_deferred_only_files_unless_the_recipe_set_is_held() {
        let mut previous = Manifest::default();
        for (path, checksum) in [
            (".anvil/extra.just", "extra"),
            (".anvil/orphan.just", "orphan-recipe"),
            (".anvil/removed.just", "removed-recipe"),
            ("unrelated.txt", "unrelated"),
            ("live.txt", "live"),
            ("REMOVED.TXT", "removed"),
            ("orphan.txt", "orphan"),
        ] {
            previous.deferred_files.insert(
                path.into(),
                DeferredFile {
                    checksum: checksum.into(),
                    blocks_set: false,
                },
            );
        }
        assert!(Plan::default().projected_manifest(&previous).deferred_files.is_empty());

        let mut removed = Plan::default();
        removed.push(PlanItem::remove_file("removed.txt"));
        removed.push(PlanItem::orphaned_kept(Target::File { path: "orphan.txt".into() }));
        assert!(!removed.projected_manifest(&previous).deferred_files.contains_key("removed.txt"));
        assert!(!removed.projected_manifest(&previous).deferred_files.contains_key("orphan.txt"));

        let mut held = Plan::default();
        held.push(
            PlanItem::noop(
                Target::File {
                    path: ".anvil/checks.just".into(),
                },
                Decision::LeaveAlone,
            )
            .with_deferred_proposal(),
        );
        held.push(PlanItem::noop(Target::File { path: "live.txt".into() }, Decision::LeaveAlone).with_deferred_proposal());
        held.push(PlanItem::remove_file(".anvil/removed.just"));
        held.push(PlanItem::orphaned_kept(Target::File {
            path: ".anvil/orphan.just".into(),
        }));
        held.couple_owned_file_updates(&[".anvil/checks.just"], |_| Ok(false)).unwrap();

        let projected = held.projected_manifest(&previous);
        assert!(projected.deferred_files.contains_key(".anvil/extra.just"));
        assert!(!projected.deferred_files.contains_key(".anvil/orphan.just"));
        assert!(!projected.deferred_files.contains_key(".anvil/removed.just"));
        assert!(projected.deferred_files.contains_key("live.txt"));
        assert!(!projected.deferred_files.contains_key("unrelated.txt"));
    }

    #[test]
    fn projected_manifest_orphan_removes_region_selector_provenance() {
        let key = RegionKey {
            host: "host.json".into(),
            id: "region".into(),
        };
        let mut previous = Manifest::default();
        previous.regions.insert(key.clone(), "sum".into());
        previous.json_array_paths.insert(key.clone(), vec!["items".into()]);
        let mut plan = Plan::default();
        plan.push(PlanItem::orphaned_kept(Target::Region {
            host: key.host.clone(),
            id: key.id.clone(),
        }));

        let manifest = plan.projected_manifest(&previous);

        assert!(!manifest.regions.contains_key(&key));
        assert!(!manifest.json_array_paths.contains_key(&key));
    }

    #[test]
    fn held_recipe_paths_are_scoped_to_anvil_recipes_and_container_inputs() {
        for path in [
            ".anvil/checks.just",
            ".ANVIL/SETUP.JUST",
            ".anvil/container/Dockerfile",
            ".anvil/container/nested/input",
        ] {
            assert!(is_held_recipe_path(path), "{path}");
        }
        for path in [
            "checks.just",
            ".anvil/checks.txt",
            "prefix/.anvil/container/input",
            ".anvil-container/input",
        ] {
            assert!(!is_held_recipe_path(path), "{path}");
        }
    }

    #[test]
    fn deferred_file_retention_follows_live_retired_and_hold_precedence() {
        let live = PlanItem::noop(
            Target::File {
                path: ".anvil/live.just".into(),
            },
            Decision::LeaveAlone,
        );
        let unrelated = PlanItem::noop(Target::File { path: "unrelated".into() }, Decision::LeaveAlone);
        let remove = PlanItem::remove_file(".anvil/removed.just");
        let orphan = PlanItem::orphaned_kept(Target::File {
            path: ".anvil/orphan.just".into(),
        });
        let case_distinct_orphan = PlanItem::orphaned_kept(Target::File {
            path: ".anvil/ORPHAN.just".into(),
        });

        assert!(should_keep_deferred_file(".anvil/live.just", &[unrelated.clone(), live], false));
        assert!(!should_keep_deferred_file(
            ".anvil/removed.just",
            &[unrelated.clone(), remove],
            true
        ));
        assert!(should_keep_deferred_file(
            ".anvil/removed.just",
            &[PlanItem::remove_file(".ANVIL/REMOVED.JUST")],
            true
        ));
        assert!(!should_keep_deferred_file(".anvil/orphan.just", &[unrelated.clone(), orphan], true));
        assert!(!should_keep_deferred_file(
            ".anvil/orphan.just",
            std::slice::from_ref(&case_distinct_orphan),
            false
        ));
        assert!(should_keep_deferred_file(
            ".anvil/orphan.just",
            &[
                unrelated,
                case_distinct_orphan,
                PlanItem::propose_file(".anvil/orphan.just", "fresh".into(), "fresh".into()),
            ],
            false
        ));
        assert!(should_keep_deferred_file(".anvil/extra.just", &[], true));
        assert!(should_keep_deferred_file(".anvil/container/input", &[], true));
        assert!(!should_keep_deferred_file("outside.just", &[], true));
        assert!(!should_keep_deferred_file(".anvil/extra.just", &[], false));
    }

    #[test]
    fn projected_manifest_ignores_a_proposal_without_a_generated_checksum() {
        let mut item = PlanItem::propose_file("proposal", "body\n".into(), "sum".into());
        item.rendered_checksum = None;
        let mut plan = Plan::default();
        plan.push(item);

        let manifest = plan.projected_manifest(&Manifest::default());

        assert!(manifest.files.is_empty());
        assert!(manifest.deferred_files.is_empty());
    }

    #[test]
    fn projected_manifest_ignores_an_invalid_region_proposal() {
        let mut plan = Plan::default();
        plan.push(PlanItem {
            target: Target::Region {
                host: "host".into(),
                id: "region".into(),
            },
            decision: Decision::Propose,
            rendered: Some("body\n".into()),
            spliced_host: None,
            rendered_checksum: Some("sum".into()),
            proposal_tracking: ProposalTracking::Ordinary,
            file_has_pending_template_update: false,
            missing_file: MissingFile::PresentTracked,
            proposal_pending: false,
            json_array_path: None,
            json_scanner: false,
        });

        let manifest = plan.projected_manifest(&Manifest::default());

        assert!(manifest.files.is_empty());
        assert!(manifest.regions.is_empty());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_region_write_splices_host() {
        let tmp = TempDir::new().unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::write_region(
            "Justfile",
            "anvil-imports",
            "import 'foo'\n".into(),
            "user content\n# >>> anvil-managed: anvil-imports\nimport 'foo'\n# <<< anvil-managed: anvil-imports\n".into(),
            "sha256:body".into(),
        ));
        let m = plan.apply(tmp.path(), &Manifest::default()).unwrap();
        let written = std::fs::read_to_string(tmp.path().join("Justfile")).unwrap();
        assert!(written.contains("# >>> anvil-managed: anvil-imports"));
        let key = RegionKey {
            host: "Justfile".into(),
            id: "anvil-imports".into(),
        };
        assert_eq!(m.regions.get(&key).map(String::as_str), Some("sha256:body"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn marker_repair_preserves_the_recorded_checksum() {
        let tmp = TempDir::new().unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::repair_region(
            "Justfile",
            "anvil-imports",
            "spliced host content\n".into(),
        ));
        let mut previous = Manifest::default();
        previous.set_region("Justfile", "anvil-imports", "sha256:original");
        let m = plan.apply(tmp.path(), &previous).unwrap();
        assert!(!tmp.path().join("Justfile.anvil-proposed").exists());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("Justfile")).unwrap(),
            "spliced host content\n"
        );
        let key = RegionKey {
            host: "Justfile".into(),
            id: "anvil-imports".into(),
        };
        assert_eq!(m.regions.get(&key).map(String::as_str), Some("sha256:original"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_insync_refreshes_stale_manifest_l() {
        // Regression test: when an older binary recorded an L using
        // a different hash function (e.g. pre-line-ending-normalization),
        // and the current binary observes F == T (InSync), the manifest
        // L gets self-healed to the current T. Without this refresh,
        // the next template change would misclassify as Propose
        // because the algorithm would see F ≠ L and assume user
        // customization.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "current content\n").unwrap();
        let mut prev = Manifest::default();
        prev.set_file("a.txt", "sha256:stale-from-older-binary");
        let mut plan = Plan::default();
        plan.push(PlanItem::insync(
            Target::File { path: "a.txt".into() },
            "sha256:current-template".into(),
        ));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert_eq!(
            next.files.get("a.txt").map(String::as_str),
            Some("sha256:current-template"),
            "InSync must refresh the manifest L to the current template checksum",
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_leave_alone_does_not_refresh_manifest_l() {
        // Dual of the above: LeaveAlone explicitly preserves L. The
        // user has diverged from the template; bumping L = T would
        // make the next run see F ≠ L (true), L == T (true) → Write,
        // which would silently overwrite the user's customization.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "user edited\n").unwrap();
        let mut prev = Manifest::default();
        prev.set_file("a.txt", "sha256:original");
        let mut plan = Plan::default();
        plan.push(PlanItem::noop(Target::File { path: "a.txt".into() }, Decision::LeaveAlone));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert_eq!(
            next.files.get("a.txt").map(String::as_str),
            Some("sha256:original"),
            "LeaveAlone must preserve the manifest L unchanged",
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_remove_deletes_file_and_purges_manifest() {
        // A Remove plan item deletes the file from disk and drops
        // the manifest entry. This is the path the new plan_removals
        // hook takes for an untouched orphan (replacing the old
        // safety-net purge that only touched the manifest).
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("dropped.txt"), "old content\n").unwrap();
        let mut prev = Manifest::default();
        prev.set_file("dropped.txt", "sha256:old");
        let mut plan = Plan::default();
        plan.push(PlanItem::remove_file("dropped.txt"));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert!(!tmp.path().join("dropped.txt").exists(), "Remove must delete the file from disk");
        assert!(next.files.is_empty(), "Remove must drop the manifest entry: {:?}", next.files);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_remove_region_splices_out_markers_and_body() {
        // A Region Remove plan item replaces the host file with
        // its spliced-out content (markers + body excised), and
        // drops the manifest entry. The spliced_host payload is
        // computed by the plan builder via region::remove_region.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("Justfile"),
            "before\n\n# >>> anvil-managed: r\nbody\n# <<< anvil-managed: r\nafter\n",
        )
        .unwrap();
        let mut prev = Manifest::default();
        prev.set_region("Justfile", "r", "sha256:body");
        let mut plan = Plan::default();
        plan.push(PlanItem::remove_region("Justfile", "r", "before\nafter\n".to_string()));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        let host = std::fs::read_to_string(tmp.path().join("Justfile")).unwrap();
        assert_eq!(host, "before\nafter\n");
        assert!(next.regions.is_empty());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_orphaned_kept_preserves_disk_and_drops_manifest() {
        // An OrphanedKept plan item leaves the file/region alone and
        // drops the manifest entry — transferring ownership to the
        // user.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("custom.txt"), "user edited\n").unwrap();
        let mut prev = Manifest::default();
        prev.set_file("custom.txt", "sha256:original");
        let mut plan = Plan::default();
        plan.push(PlanItem::orphaned_kept(Target::File { path: "custom.txt".into() }));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        let live = std::fs::read_to_string(tmp.path().join("custom.txt")).unwrap();
        assert_eq!(live, "user edited\n");
        assert!(next.files.is_empty());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_remove_missing_file_is_idempotent() {
        // Race: the file is already gone (someone deleted it
        // externally between the plan build and apply). Remove must
        // still complete cleanly and purge the manifest.
        let tmp = TempDir::new().unwrap();
        let mut prev = Manifest::default();
        prev.set_file("absent.txt", "sha256:old");
        let mut plan = Plan::default();
        plan.push(PlanItem::remove_file("absent.txt"));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert!(next.files.is_empty());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_preserves_in_plan_manifest_entries() {
        // The dual of the purging test: a manifest entry whose target IS
        // in the plan (even as InSync/LeaveAlone) survives.
        let tmp = TempDir::new().unwrap();
        let mut prev = Manifest::default();
        prev.set_file("kept.txt", "sha256:k");
        let mut plan = Plan::default();
        plan.push(PlanItem::noop(Target::File { path: "kept.txt".into() }, Decision::LeaveAlone));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert_eq!(next.files.get("kept.txt").map(String::as_str), Some("sha256:k"));
    }

    #[test]
    fn target_label_for_files() {
        let t = Target::File { path: "a.txt".into() };
        assert_eq!(t.label(), "a.txt");
    }

    #[test]
    fn target_label_for_regions() {
        let t = Target::Region {
            host: "Justfile".into(),
            id: "x".into(),
        };
        assert_eq!(t.label(), "Justfile [x]");
    }

    #[test]
    fn summary_lists_propose_and_leave_alone_sections() {
        // Covers the Propose and LeaveAlone categorization arms of summary().
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file("p.txt", "x".into(), "sha256:1".into()));
        plan.push(PlanItem::noop(Target::File { path: "l.txt".into() }, Decision::LeaveAlone));
        let s = plan.summary(None);
        assert!(s.contains("Will propose: 1 item(s)"), "summary:\n{s}");
        assert!(s.contains("- p.txt"), "summary:\n{s}");
        assert!(s.contains("Will leave alone (silent): 1 item(s)"), "summary:\n{s}");
        assert!(s.contains("- l.txt"), "summary:\n{s}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_orphaned_kept_region_preserves_host_and_drops_manifest() {
        // OrphanedKept for a Region target: the host file and its in-region
        // content are left untouched; only the manifest entry is dropped.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("Justfile"),
            "# >>> anvil-managed: r\nuser edited\n# <<< anvil-managed: r\n",
        )
        .unwrap();
        let mut prev = Manifest::default();
        prev.set_region("Justfile", "r", "sha256:original");
        let mut plan = Plan::default();
        plan.push(PlanItem::orphaned_kept(Target::Region {
            host: "Justfile".into(),
            id: "r".into(),
        }));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        // Host file untouched.
        let host = std::fs::read_to_string(tmp.path().join("Justfile")).unwrap();
        assert!(host.contains("user edited"));
        // Manifest region entry dropped.
        assert!(next.regions.is_empty(), "{:?}", next.regions);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_insync_region_refreshes_stale_manifest_l() {
        // InSync for a Region target with a rendered checksum: the manifest
        // region L is self-healed to the current template checksum (covers
        // the Region arm of the InSync refresh).
        let tmp = TempDir::new().unwrap();
        let key = RegionKey {
            host: "Justfile".into(),
            id: "r".into(),
        };
        let mut prev = Manifest::default();
        prev.set_region("Justfile", "r", "sha256:stale");
        let mut plan = Plan::default();
        plan.push(PlanItem::insync(
            Target::Region {
                host: "Justfile".into(),
                id: "r".into(),
            },
            "sha256:current".into(),
        ));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert_eq!(
            next.regions.get(&key).map(String::as_str),
            Some("sha256:current"),
            "InSync must refresh the region L to the current template checksum",
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_insync_without_checksum_preserves_manifest_entry() {
        // An InSync item built via `noop` carries no rendered checksum, so
        // the self-heal `if let Some(..)` takes its empty else branch and
        // the previous manifest entry is preserved verbatim.
        let tmp = TempDir::new().unwrap();
        let mut prev = Manifest::default();
        prev.set_file("a.txt", "sha256:k");
        let mut plan = Plan::default();
        plan.push(PlanItem::noop(Target::File { path: "a.txt".into() }, Decision::InSync));
        let next = plan.apply(tmp.path(), &prev).unwrap();
        assert_eq!(next.files.get("a.txt").map(String::as_str), Some("sha256:k"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_remove_file_propagates_non_not_found_error() {
        // A directory occupies the target path, so `remove_file` fails with
        // a non-NotFound error that must propagate (not be absorbed like the
        // idempotent already-gone case).
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("blocked")).unwrap();
        let mut prev = Manifest::default();
        prev.set_file("blocked", "sha256:old");
        let mut plan = Plan::default();
        plan.push(PlanItem::remove_file("blocked"));
        let err = plan.apply(tmp.path(), &prev).unwrap_err();
        assert!(err.to_string().contains("failed to remove"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn write_file_propagates_create_dir_all_error() {
        // A regular file occupies what would be the parent directory, so
        // `create_dir_all` fails and the error propagates.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("occupied"), "x").unwrap();
        let target = tmp.path().join("occupied").join("child.txt");
        let err = write_file(&target, "data").unwrap_err();
        assert!(err.to_string().contains("failed to create parent directory"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn apply_returns_a_write_failure_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("blocked")).unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::write_file("blocked", "data".to_owned(), "sha256:data".to_owned()));

        let err = plan.apply(tmp.path(), &Manifest::default()).unwrap_err();
        assert!(err.to_string().contains("failed to rename"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn owned_file_write_propagates_containment_failure() {
        let tmp = TempDir::new().unwrap();
        let missing_root = tmp.path().join("missing");
        let mut plan = Plan::default();
        plan.push(PlanItem::write_file("file.txt", "data".to_owned(), "sha256:data".to_owned()));

        let err = plan.apply_files(&missing_root).unwrap_err();
        assert!(err.to_string().contains("failed to resolve the repository root"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn proposed_file_propagates_containment_failure() {
        let tmp = TempDir::new().unwrap();
        let missing_root = tmp.path().join("missing");
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file(
            "file.txt",
            "proposal".to_owned(),
            "sha256:proposal".to_owned(),
        ));

        let err = plan.apply_files(&missing_root).unwrap_err();
        assert!(err.to_string().contains("failed to resolve the repository root"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn proposed_file_propagates_write_failure() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("file.txt.anvil-proposed.anvil-tmp")).unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::propose_file(
            "file.txt",
            "proposal".to_owned(),
            "sha256:proposal".to_owned(),
        ));

        let err = plan.apply_files(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("failed to clear the temporary file"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn region_write_propagates_write_failure() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("Justfile.anvil-tmp")).unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::write_region(
            "Justfile",
            "anvil-imports",
            "body".to_owned(),
            "spliced".to_owned(),
            "sha256:body".to_owned(),
        ));

        let err = plan.apply_files(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("failed to clear the temporary file"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn region_removal_propagates_write_failure() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("Justfile.anvil-tmp")).unwrap();
        let mut plan = Plan::default();
        plan.push(PlanItem::remove_region("Justfile", "anvil-imports", "spliced".to_owned()));

        let err = plan.apply_files(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("failed to clear the temporary file"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn temporary_write_failure_is_returned_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        let err = write_temporary_file(tmp.path(), "data").unwrap_err();
        assert!(err.to_string().contains("failed to write"), "{err}");
    }

    #[test]
    fn region_and_removal_plans_preserve_resolution_and_containment_failures() {
        let root = Path::new("scripted-repository");
        for resolution_failure in [false, true] {
            for (item, path, resolves) in [
                (
                    PlanItem::write_region("host", "id", "body".into(), "spliced".into(), "checksum".into()),
                    "host",
                    false,
                ),
                (PlanItem::remove_region("host", "id", "spliced".into()), "host", true),
                (PlanItem::remove_file("file"), "file", true),
            ] {
                if resolution_failure && !resolves {
                    continue;
                }
                let expected = if resolution_failure {
                    "scripted case-resolution failure"
                } else {
                    "scripted containment failure"
                };
                let kind = if resolution_failure {
                    std::io::ErrorKind::NotFound
                } else {
                    std::io::ErrorKind::PermissionDenied
                };
                let mut calls = Vec::new();
                let mut plan = Plan::default();
                plan.push(item);
                let error = plan
                    .apply_files_with(
                        root,
                        (
                            |actual_root, actual_path| {
                                assert!(resolves, "region writes must not resolve existing paths");
                                assert_eq!(actual_root, root);
                                assert_eq!(actual_path, path);
                                calls.push("resolve");
                                if resolution_failure {
                                    Err(AppError::new(std::io::Error::new(kind, expected)))
                                } else {
                                    Ok(format!("resolved-{path}"))
                                }
                            },
                            |actual_root, actual_path| {
                                assert!(!resolution_failure, "a resolution failure must stop containment checks");
                                assert_eq!(actual_root, root);
                                assert_eq!(actual_path, if resolves { format!("resolved-{path}") } else { path.to_owned() });
                                Err(AppError::new(std::io::Error::new(kind, expected)))
                            },
                            |_, _| panic!("resolution or containment failure must stop writes"),
                            |_| panic!("resolution or containment failure must stop removals"),
                        ),
                    )
                    .expect_err("invalid repository roots return errors instead of panicking");
                assert_eq!(error.message(), expected);
                assert_eq!(
                    error
                        .find_source::<std::io::Error>()
                        .expect("the injected cause is retained")
                        .kind(),
                    kind
                );
                assert_eq!(calls, if resolves { vec!["resolve"] } else { Vec::new() });
            }
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn temporary_write_error_stops_atomic_replacement_and_preserves_destination() {
        let tmp = TempDir::new().expect("repository fixture exists");
        let destination = tmp.path().join("owned.txt");
        fs::write(&destination, "original").expect("owned destination exists");
        let error = write_file_with(&destination, "replacement", |path, contents| {
            assert_eq!(path, make_temp_path(&destination));
            assert_eq!(contents, "replacement");
            Err(ohno::app_err!("injected temporary write failure"))
        })
        .expect_err("temporary write errors return instead of panicking");
        assert!(error.to_string().contains("injected temporary write failure"), "{error}");
        assert_eq!(fs::read_to_string(&destination).expect("destination remains readable"), "original");
    }
    #[test]
    fn regression_structural_provenance_and_tracking_are_projected_without_io() {
        let target = Target::Region {
            host: "config.json".to_owned(),
            id: "entries".to_owned(),
        };
        let item = PlanItem::insync(target.clone(), "checksum".to_owned()).with_json_array_path(vec!["items".to_owned()]);
        assert!(item.json_scanner);
        assert_eq!(item.json_array_path, Some(vec!["items".to_owned()]));
        let mut previous = Manifest::default();
        previous.json_scanner_hosts.insert("previous.json".to_owned());
        let mut plan = Plan::default();
        plan.push(item);
        assert_eq!(
            plan.projected_manifest(&previous).json_scanner_hosts,
            BTreeSet::from(["config.json".to_owned(), "previous.json".to_owned()])
        );
        assert!(!plan.region_tracking_removed("config.json", "entries"));
        plan.push(PlanItem::orphaned_kept(target));
        assert!(plan.region_tracking_removed("config.json", "entries"));
        assert!(!plan.region_tracking_removed("other.json", "entries"));
        assert!(!plan.region_tracking_removed("config.json", "other"));
        plan.set_json_scanner_hosts(BTreeSet::new());
        assert_eq!(
            plan.projected_manifest(&previous).json_scanner_hosts,
            BTreeSet::from(["config.json".to_owned()])
        );
    }
}
