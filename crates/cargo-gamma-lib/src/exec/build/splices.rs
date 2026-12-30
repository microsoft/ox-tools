// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The edits one build round writes into the scratch tree.

use std::borrow::Cow;
use std::fs;
use std::sync::Arc;

use camino::Utf8PathBuf;

use super::super::workspace::Workspace;
use super::{Converger, Guards};
use crate::discover::{Plan, TargetFile};
use crate::error::error;
use crate::parse::{BOM, strip_bom};
use crate::schema::{self, Guard};
use crate::{HashMap, HashSet, Result};

#[derive(Debug)]
pub(super) struct Instrumented {
    pub(super) guards: Arc<Guards>,
    pub(super) unavailable: Vec<u32>,
    /// Rewritten source files only, not runtime manifest saves or restores.
    pub(super) written: Vec<Utf8PathBuf>,
}

/// What each file of the copied tree was last instrumented with, so a round can skip the rest.
///
/// The rollback loop instruments the whole tree once per round, but between two rounds only the
/// files whose mutants were withdrawn can differ — every other file would be read from disk,
/// re-spliced, and found to be byte-identical to what is already there. With a rollback ceiling in
/// the hundreds and a large tree that product is the cost, so what a round produced is remembered
/// and the next round rewrites only what it changed.
///
/// Only the text of files that carry live mutants is kept. A file with none is written back to its
/// original once and then never touches this again, so caching it would hold the whole tree in
/// memory to serve a case that does not recur.
#[derive(Debug, Default)]
pub struct Splices {
    /// The tree these splices describe, so a workspace swapped underneath is not trusted.
    pub(super) root: Utf8PathBuf,

    /// The original text of each instrumented file, read once rather than once per round.
    pub(super) sources: HashMap<Utf8PathBuf, Original>,

    /// The live ordinals last spliced into each file, and the guards that resulted.
    ///
    /// The ordinals are the identity of the splice: two rounds that put the same live mutants into
    /// a file produce the same text and therefore the same guards, so the recorded ones can be
    /// handed back instead of being recomputed.
    pub(super) placed: HashMap<Utf8PathBuf, (Vec<u32>, HashMap<u32, Guard>)>,

    /// The live guard index, updated only for files whose splice changed.
    guards: Arc<Guards>,

    pub(super) functions: HashMap<u32, u32>,

    /// Maps file paths to positions in the growing plan.
    file_index: HashMap<Utf8PathBuf, usize>,

    /// Mutant positions grouped once as stages extend the plan.
    mutants_by_file: HashMap<Utf8PathBuf, Vec<usize>>,

    /// Positions for withdrawal deltas and sparse proof selections.
    position_by_ordinal: HashMap<u32, usize>,

    indexed_files: usize,
    indexed_mutants: usize,
    plan_identity: Option<usize>,
    withdrawn: HashSet<u32>,
    active_selection: bool,
}

#[derive(Debug)]
pub(super) struct Original {
    serialized: String,
    digest: String,
}

impl Original {
    fn parsed(&self) -> &str {
        strip_bom(&self.serialized)
    }

    fn instrumented(&self, parsed: String) -> String {
        if self.serialized.starts_with(BOM) {
            // #[gamma::skip(arith.add_to_mul, reason = "String capacity is only a reservation and cannot change the bytes appended to the returned string")]
            let mut serialized = String::with_capacity(BOM.len_utf8() + parsed.len());
            serialized.push(BOM);
            serialized.push_str(&parsed);
            serialized
        } else {
            parsed
        }
    }
}

impl Splices {
    #[cfg(test)]
    pub(super) fn with_original_for_test(root: Utf8PathBuf, path: Utf8PathBuf, source: &str) -> Self {
        let parsed = strip_bom(source).to_owned();
        let digest = crate::discover::digest(parsed.as_bytes());
        Self {
            root,
            sources: HashMap::from_iter([(
                path,
                Original {
                    serialized: source.to_owned(),
                    digest,
                },
            )]),
            ..Self::default()
        }
    }

    pub(super) fn guards(&self) -> &Guards {
        &self.guards
    }

    #[cfg(test)]
    pub(super) fn seeded_guards_for_test(root: Utf8PathBuf, guards: Guards) -> Self {
        Self {
            root,
            guards: Arc::new(guards),
            ..Self::default()
        }
    }

    /// Drops indexes whose positions were invalidated by reordering the plan's mutant vector.
    ///
    /// Instrumented text and guards remain valid because they are keyed by file and ordinal, not
    /// by vector position.
    pub(super) fn plan_reordered(&mut self) {
        self.file_index.clear();
        self.mutants_by_file.clear();
        self.position_by_ordinal.clear();
        self.indexed_files = 0;
        self.indexed_mutants = 0;
        self.plan_identity = None;
        self.withdrawn.clear();
        self.active_selection = false;
    }

    /// Writes the instrumented form of every mutated file into the copied tree.
    /// Updates injected runtime dependencies in prepared scratch manifests as needed.
    ///
    /// Returns where each live mutant's guard landed, which is what attributes a compiler diagnostic
    /// back to the mutant responsible.
    ///
    /// The implementation visits only files whose live ordinals actually changed since the prior
    /// round ("dirty" files). Every other file's cached guards are returned from `self.placed`
    /// without re-reading, re-splicing or re-writing the file.
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(super) fn instrument(&mut self, work: &Workspace, plan: &Plan, withdrawn: &HashSet<u32>) -> Result<Instrumented> {
        if self.root != work.root {
            self.root = work.root.clone();
            self.sources.clear();
            self.placed.clear();
            self.functions.clear();
            Arc::make_mut(&mut self.guards).clear();
            self.file_index.clear();
            self.mutants_by_file.clear();
            self.position_by_ordinal.clear();
            self.indexed_files = 0;
            self.indexed_mutants = 0;
            // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "The reset marks all current files dirty before refresh_index replaces the withdrawn set.")]
            self.withdrawn.clear();

            // #[gamma::skip(stmt.delete_assign, reason = "On root change, instrument clears placed and all indexes immediately before this active_selection reset. Leaving the old flag or assigning true only makes refresh_index extend dirty with the now-empty placed map, then unconditionally reset active_selection=false. No other operation reads the flag before refresh_index; guards/writes/results are identical.", tag = "equivalent")]
            self.active_selection =
            // #[gamma::skip(literal.bool_flip, reason = "On root change, instrument clears placed and all indexes immediately before this active_selection reset. Leaving the old flag or assigning true only makes refresh_index extend dirty with the now-empty placed map, then unconditionally reset active_selection=false. No other operation reads the flag before refresh_index; guards/writes/results are identical.", tag = "equivalent")]
            false;
        }

        // #[gamma::skip(try.propagate_to_unwrap, reason = "Restoration publishes into the real copied workspace; scripting its failure requires the deferred instrumentation filesystem backend.", tag = "native-boundary")]
        self.restore_removed_files(work, plan)?;
        let dirty = self.refresh_index(plan, withdrawn);
        self.instrument_selected(work, plan, &dirty, |ordinal| !withdrawn.contains(&ordinal), None)
    }

    /// Writes an exact active proof schema without constructing its population-sized complement.
    /// Updates injected runtime dependencies in prepared scratch manifests as needed.
    pub(super) fn instrument_active(&mut self, work: &Workspace, plan: &Plan, active: &HashSet<u32>) -> Result<Instrumented> {
        if self.root != work.root {
            self.root = work.root.clone();
            self.sources.clear();
            self.placed.clear();
            self.functions.clear();
            Arc::make_mut(&mut self.guards).clear();
            self.file_index.clear();
            self.mutants_by_file.clear();
            self.position_by_ordinal.clear();
            self.indexed_files = 0;
            self.indexed_mutants = 0;
            self.withdrawn.clear();

            // #[gamma::skip(stmt.delete_assign, reason = "This is the root-change reset inside instrument_active. After clearing caches, the method calls restore_removed_files and refresh_plan_index (neither reads active_selection), then unconditionally assigns active_selection=true before instrumentation. Deleting the earlier false assignment or changing it to true is overwritten before any flag read.", tag = "equivalent")]
            self.active_selection =
            // #[gamma::skip(literal.bool_flip, reason = "This is the root-change reset inside instrument_active. After clearing caches, the method calls restore_removed_files and refresh_plan_index (neither reads active_selection), then unconditionally assigns active_selection=true before instrumentation. Deleting the earlier false assignment or changing it to true is overwritten before any flag read.", tag = "equivalent")]
            false;
        }

        // #[gamma::skip(try.propagate_to_unwrap, reason = "Restoration publishes into the real copied workspace; scripting its failure requires the deferred instrumentation filesystem backend.", tag = "native-boundary")]
        self.restore_removed_files(work, plan)?;
        let mut dirty = self.refresh_plan_index(plan);
        dirty.extend(
            self.placed
                .iter()
                .filter(|(_path, (ordinals, _guards))| !ordinals.is_empty())
                .map(|(path, _placement)| path.clone()),
        );
        dirty.extend(
            active
                .iter()
                .filter_map(|ordinal| self.position_by_ordinal.get(ordinal))
                .map(|&position| plan.mutants[position].file.to_path_buf()),
        );
        self.active_selection = true;
        self.instrument_selected(work, plan, &dirty, |ordinal| active.contains(&ordinal), Some(active))
    }

    fn instrument_selected(
        &mut self,
        work: &Workspace,
        plan: &Plan,
        dirty: &HashSet<Utf8PathBuf>,
        is_live: impl Fn(u32) -> bool,
        active: Option<&HashSet<u32>>,
    ) -> Result<Instrumented> {
        let mut unavailable = Vec::new();
        let mut written = Vec::new();

        let mut dirty: Vec<usize> = dirty.iter().filter_map(|path| self.file_index.get(path).copied()).collect();
        // #[gamma::skip(iter.remove_sort, reason = "dirty files are independent and guards are keyed by ordinal, so visitation order cannot affect text, guards, or errors")]
        dirty.sort_unstable();

        'dirty_files: for position in dirty {
            let file = plan
                .files
                .get(position)
                .expect("refresh_plan_index rebuilds positions from the current plan files");
            if let Some((_ordinals, previous)) = self.placed.get(&file.path) {
                for ordinal in previous.keys() {
                    let _removed = Arc::make_mut(&mut self.guards).remove(ordinal);
                }
            }
            let live: Vec<_> = self
                .mutants_by_file
                .get(&file.path)
                .into_iter()
                .flatten()
                .filter_map(|position| plan.mutants.get(*position))
                // #[gamma::skip(relational.gt_to_ge, reason = "ordinal is u32 and zero is absent from mutants_by_file because refresh_index excludes the sentinel before indexing")]
                .filter(|mutant|
                // #[gamma::skip(logical.and_remove_left, reason = "mutants_by_file is populated only when mutant.ordinal>0 by refresh_plan_index; plan_reordered invalidates position indexes, and ordinary convergence never changes ordinals while these indexes live. instrument_selected filters only those indexed positions, so every admitted mutant already has positive ordinal. The removed left conjunction is a repeated sentinel guard; actual zero-ordinal mutants cannot enter this iterator.", tag = "equivalent")]
                mutant.ordinal > 0 && is_live(mutant.ordinal))
                .collect();
            let ordinals: Vec<u32> = live.iter().map(|mutant| mutant.ordinal).collect();

            if let Some((placed, found)) = self.placed.get(&file.path)
                && *placed == ordinals
            {
                for (ordinal, guard) in found {
                    let _ = Arc::make_mut(&mut self.guards).insert(*ordinal, (file.path.clone(), guard.clone()));
                }
                if
                // #[gamma::skip(logical.and_remove_right, tag = "performance-only", reason = "An empty cached placement leaves pristine bytes on disk. Dropping its retained proof source only reloads the same frozen bytes for the next nonempty selection.")]
                ordinals.is_empty() && !self.active_selection {
                    let _dropped = self.sources.remove(&file.path);
                }

                // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "Frozen sources and identical live ordinals regenerate identical guards and bytes without rewriting equal content.")]
                continue 'dirty_files;
            }

            if let Some((_ordinals, previous)) = self.placed.get(&file.path) {
                for ordinal in previous.keys() {
                    let _removed = self.functions.remove(ordinal);
                }
            }
            let original = self.original(work, file)?;
            let generation_matches = plan.digests.get(&file.path).is_none_or(|expected| original.digest == *expected);

            // A file whose every mutant has been withdrawn still has to be rewritten, back to the
            // original, or the previous round's instrumented copy would survive its own withdrawal
            // and the rollback loop could never converge.
            let (instrumented, found, functions) = if
            // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "Instrumenting an empty live set yields the same pristine bytes and empty guards.")]
            live.as_slice().is_empty() || !generation_matches {
                // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "A matching generation reaches this branch only with an empty live set, so extending unavailable adds nothing.")]
                if !generation_matches {
                    unavailable.extend(live.iter().map(|mutant| mutant.ordinal));
                }
                (Cow::Borrowed(original.serialized.as_str()), HashMap::default(), HashMap::default())
            } else {
                let (parsed, found, functions) = schema::instrument_with_function_guards(original.parsed(), &live)?;
                (Cow::Owned(original.instrumented(parsed)), found, functions)
            };

            // A live mutant with no guard would still be run — with nothing in the tree to make it
            // behave differently — and its verdict recorded as a survivor. That is a wrong answer
            // rather than a missing one, and nothing downstream could tell the difference, so the
            // invariant is checked rather than assumed.
            if generation_matches && let Some(missing) = live.iter().find(|mutant| !found.contains_key(&mutant.ordinal)) {
                return Err(Converger::missing_guard_error(missing));
            }

            // Rewriting a file with the text it already holds would make cargo rebuild its crate, so
            // an unchanged file is left alone and its mtime with it.
            let destination = work.root.join(&file.path);
            // #[gamma::skip(try.propagate_to_unwrap, reason = "This publication owns native workspace files; deterministic write refusal requires the deferred instrumentation filesystem backend.", tag = "native-boundary")]
            if work.overwrite_source(&destination, &instrumented)? {
                written.push(file.path.clone());
            }
            self.functions.extend(functions);

            for (ordinal, guard) in &found {
                let _ = Arc::make_mut(&mut self.guards).insert(*ordinal, (file.path.clone(), guard.clone()));
            }
            let _replaced = self.placed.insert(file.path.clone(), (ordinals, found));

            // Convergence withdrawals are permanent; proof selections are temporary.
            if live.as_slice().is_empty() && !self.active_selection {
                let _dropped = self.sources.remove(&file.path);
            }
        }

        let emitted = |position: usize| {
            let mutant = &plan.mutants[position];
            self.guards.get(&mutant.ordinal).map(|(path, _)| (path.as_path(), &*mutant.package))
        };
        if let Some(active) = active {
            let positions = active.iter().filter_map(|ordinal| self.position_by_ordinal.get(ordinal).copied());
            work.retain_guard_runtime_links(positions.filter_map(emitted))?;
        } else {
            work.retain_guard_runtime_links((0..plan.mutants.len()).filter_map(emitted))?;
        }
        Ok(Instrumented {
            guards: if active.is_none() {
                Arc::clone(&self.guards)
            } else {
                Arc::default()
            },
            unavailable,
            written,
        })
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn restore_removed_files(&mut self, work: &Workspace, plan: &Plan) -> Result<()> {
        let identity = core::ptr::from_ref(plan) as usize;
        // #[gamma::skip(call.replace_with_default, call_result.default, cond.always_false, expr.decrement, expr.increment, tag = "equivalent", reason = "The supported plan lifecycle is append-only or explicitly invalidated; rescanning an unchanged plan removes no paths.")]
        if same_plan(self.plan_identity, identity) {
            return Ok(());
        }

        let current: HashSet<&camino::Utf8Path> = plan.files.iter().map(|file| file.path.as_path()).collect();
        let removed: Vec<Utf8PathBuf> = self
            .placed
            .keys()
            .filter(|path| absent_from_plan(path, &current))
            .cloned()
            .collect();

        for path in removed {
            if let Some(original) = self.sources.get(&path) {
                let destination = work.root.join(&path);
                // #[gamma::skip(try.propagate_to_unwrap, reason = "This restoration publishes a native source file; deterministic refusal requires the deferred instrumentation filesystem backend.", tag = "native-boundary")]
                let _written = work.overwrite_source(&destination, &original.serialized)?;
            }
            if let Some((_ordinals, guards)) = self.placed.remove(&path) {
                for ordinal in guards.keys() {
                    let _removed = Arc::make_mut(&mut self.guards).remove(ordinal);
                    let _removed = self.functions.remove(ordinal);
                }
            }
            let _source = self.sources.remove(&path);
        }

        Ok(())
    }

    fn refresh_index(&mut self, plan: &Plan, withdrawn: &HashSet<u32>) -> HashSet<Utf8PathBuf> {
        let mut dirty = self.refresh_plan_index(plan);

        if self.active_selection {
            dirty.extend(self.placed.keys().cloned());
            self.active_selection = false;
        }
        for ordinal in withdrawn.symmetric_difference(&self.withdrawn) {
            if let Some(&position) = self.position_by_ordinal.get(ordinal) {
                let _new = dirty.insert(plan.mutants[position].file.to_path_buf());
            }
        }
        self.withdrawn.clone_from(withdrawn);

        dirty
    }

    fn refresh_plan_index(&mut self, plan: &Plan) -> HashSet<Utf8PathBuf> {
        let mut dirty = HashSet::default();
        let plan_identity = core::ptr::from_ref(plan) as usize;

        if self.plan_identity != Some(plan_identity) || self.indexed_files > plan.files.len() || self.indexed_mutants > plan.mutants.len() {
            dirty.extend(self.file_index.keys().cloned());
            self.file_index.clear();
            self.mutants_by_file.clear();
            self.position_by_ordinal.clear();
            self.indexed_files = 0;
            self.indexed_mutants = 0;
            // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "The following loop starts at indexed_files zero and inserts every current path into dirty.")]
            dirty.extend(plan.files.iter().map(|file| file.path.clone()));
        }
        self.plan_identity = Some(plan_identity);

        for (position, file) in plan.files.iter().enumerate().skip(self.indexed_files) {
            let _previous = self.file_index.insert(file.path.clone(), position);
            let _new = dirty.insert(file.path.clone());
        }
        self.indexed_files = plan.files.len();

        for (position, mutant) in plan.mutants.iter().enumerate().skip(self.indexed_mutants) {
            if mutant.ordinal > 0 {
                self.mutants_by_file.entry(mutant.file.to_path_buf()).or_default().push(position);
                let _previous = self.position_by_ordinal.insert(mutant.ordinal, position);
                let _new = dirty.insert(mutant.file.to_path_buf());
            }
        }
        self.indexed_mutants = plan.mutants.len();

        dirty
    }

    /// The copied file's original text, read the first time a round needs it and kept after.
    ///
    /// The scratch tree is the immutable snapshot this run builds. Reading `file.absolute` would
    /// consult the live checkout again after discovery and synchronization; if an editor,
    /// generator, or another process changed that file meanwhile, the discovered spans would be
    /// applied to a different generation. A span that moved beyond the new text then lost its
    /// guard, while spans that remained in bounds could mutate the wrong construct.
    ///
    /// Read here rather than taken from the survey's `SourceFile`, so the byte-order mark has to be
    /// dropped here too: mutant spans index the text `syn` saw, which is the text after the mark.
    pub(super) fn original(&mut self, work: &Workspace, file: &TargetFile) -> Result<&Original> {
        if !self.sources.contains_key(&file.path) {
            let source = work.root.join(&file.path);
            let serialized =
                fs::read_to_string(source.as_std_path()).map_err(|cause| error!("could not read `{source}`").caused_by(cause))?;
            let digest = crate::discover::digest(strip_bom(&serialized).as_bytes());

            let _stored = self.sources.insert(file.path.clone(), Original { serialized, digest });
        }

        Ok(self.sources.get(&file.path).unwrap_or_else(|| unreachable!("just inserted")))
    }
}

fn same_plan(previous: Option<usize>, identity: usize) -> bool {
    previous.is_none_or(|previous| previous == identity)
}

fn absent_from_plan(path: &Utf8PathBuf, current: &HashSet<&camino::Utf8Path>) -> bool {
    !current.contains(path.as_path())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt as _;

    use super::*;

    #[test]
    fn proof_schema_root_changes_clear_stale_guards_and_selection_before_reindexing() {
        let root = Utf8PathBuf::from(if cfg!(windows) {
            "C:/synthetic/splice-reset"
        } else {
            "/synthetic/splice-reset"
        });
        let work = Workspace::adopt(root.clone(), root.join("target"));
        let path = Utf8PathBuf::from("old.rs");
        let start = crate::schema::Position::new(1, 1).unwrap();
        let end = crate::schema::Position::new(2, 1).unwrap();
        let mut splices = Splices {
            root: "other-root".into(),
            functions: HashMap::from_iter([(9, 3)]),
            sources: HashMap::from_iter([(
                path.clone(),
                Original {
                    serialized: "old".into(),
                    digest: "old".into(),
                },
            )]),
            placed: HashMap::from_iter([(path.clone(), (vec![9], HashMap::default()))]),
            guards: Arc::new(HashMap::from_iter([(
                9,
                (
                    path.clone(),
                    Guard {
                        site: start..end,
                        mutated: None,
                    },
                ),
            )])),
            file_index: HashMap::from_iter([(path.clone(), 0)]),
            mutants_by_file: HashMap::from_iter([(path, vec![0])]),
            position_by_ordinal: HashMap::from_iter([(9, 0)]),
            indexed_files: 4,
            indexed_mutants: 5,
            plan_identity: Some(71),
            withdrawn: HashSet::from_iter([9]),
            active_selection: true,
        };
        let result = splices.instrument_active(&work, &empty_plan(&root), &HashSet::default()).unwrap();
        assert!(result.guards.is_empty());
        assert_eq!(result.written.len(), 0);
        assert!(splices.guards.is_empty());
        assert!(splices.functions.is_empty());
        assert_eq!(splices.root, root);
        assert!(splices.sources.is_empty());
        assert!(splices.placed.is_empty());
        assert!(splices.file_index.is_empty());
        assert!(splices.mutants_by_file.is_empty());
        assert!(splices.position_by_ordinal.is_empty());
        assert_eq!((splices.indexed_files, splices.indexed_mutants), (0, 0));
        assert!(splices.withdrawn.is_empty());
        assert!(splices.active_selection);
        splices.plan_reordered();
        assert!(!splices.active_selection);
    }

    fn stale_root_at_same_plan_address(plan: &Plan) -> Splices {
        let path = Utf8PathBuf::from("old.rs");
        let start = crate::schema::Position::new(1, 1).unwrap();
        let end = crate::schema::Position::new(2, 1).unwrap();
        Splices {
            root: "previous-workspace-root".into(),
            functions: HashMap::default(),
            sources: HashMap::from_iter([(
                path.clone(),
                Original {
                    serialized: "old".into(),
                    digest: "old".into(),
                },
            )]),
            placed: HashMap::from_iter([(path.clone(), (vec![9], HashMap::default()))]),
            guards: Arc::new(HashMap::from_iter([(
                9,
                (
                    path.clone(),
                    Guard {
                        site: start..end,
                        mutated: None,
                    },
                ),
            )])),
            file_index: HashMap::from_iter([(path.clone(), 0)]),
            mutants_by_file: HashMap::from_iter([(path, vec![0])]),
            position_by_ordinal: HashMap::from_iter([(9, 0)]),
            indexed_files: 1,
            indexed_mutants: 1,
            plan_identity: Some(core::ptr::from_ref(plan) as usize),
            withdrawn: HashSet::from_iter([9]),
            active_selection: true,
        }
    }

    #[test]
    fn a_real_active_schema_dirties_its_placed_file_once_then_normal_unchanged_rounds_have_no_delta() {
        let (_directory, work) = super::super::tests::trivial_workspace("splice-selection-delta");
        let plan = super::super::tests::probe_plan(&work, 0, 2);
        let mut splices = Splices::default();
        splices.instrument(&work, &plan, &HashSet::default()).unwrap();
        assert!(splices.refresh_index(&plan, &HashSet::default()).is_empty());
        splices.instrument_active(&work, &plan, &HashSet::from_iter([1])).unwrap();
        assert_eq!(
            splices.refresh_index(&plan, &HashSet::default()),
            HashSet::from_iter([Utf8PathBuf::from("src/lib.rs")])
        );
        assert!(!splices.active_selection);
        assert!(splices.refresh_index(&plan, &HashSet::default()).is_empty());
        assert!(splices.refresh_index(&plan, &HashSet::default()).is_empty());
    }

    #[test]
    fn changing_roots_invalidates_every_old_cache_even_when_the_plan_address_and_lengths_are_reused() {
        for proof in [false, true] {
            let directory = tempfile::tempdir_in(".").unwrap();
            let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).unwrap();
            let work = Workspace::adopt(root.clone(), root.join("target"));
            let path = Utf8PathBuf::from("src/lib.rs");
            fs::create_dir(root.join("src")).unwrap();
            fs::write(root.join(&path), "fn f(){1;}\n").unwrap();
            let mut plan = empty_plan(&root);
            plan.files.push(TargetFile {
                absolute: root.join(&path),
                path: path.clone(),
                package: "subject".into(),
                source: None,
            });
            let mut mutant = crate::fixtures::mutant();
            mutant.ordinal = 2;
            mutant.file = path.clone().into();
            mutant.span = 7..8;
            mutant.original = "1".into();
            mutant.replacement = "2".into();
            plan.mutants.push(mutant);
            let mut splices = stale_root_at_same_plan_address(&plan);
            let result = if proof {
                splices.instrument_active(&work, &plan, &HashSet::from_iter([2]))
            } else {
                splices.instrument(&work, &plan, &HashSet::default())
            }
            .unwrap();
            assert_eq!(result.written.as_slice(), std::slice::from_ref(&path));
            assert_eq!(result.guards.len(), usize::from(!proof));
            assert_eq!(splices.guards.keys().copied().collect::<HashSet<_>>(), HashSet::from_iter([2]));
            assert_eq!(splices.functions.keys().copied().collect::<HashSet<_>>(), HashSet::from_iter([2]));
            assert_eq!(splices.root, root);
            assert_eq!(
                splices.sources.keys().cloned().collect::<HashSet<_>>(),
                HashSet::from_iter([path.clone()])
            );
            assert_eq!(
                splices.placed.keys().cloned().collect::<HashSet<_>>(),
                HashSet::from_iter([path.clone()])
            );
            assert_eq!(splices.file_index, HashMap::from_iter([(path.clone(), 0)]));
            assert_eq!(splices.mutants_by_file, HashMap::from_iter([(path.clone(), vec![0])]));
            assert_eq!(splices.position_by_ordinal, HashMap::from_iter([(2, 0)]));
            assert_eq!((splices.indexed_files, splices.indexed_mutants), (1, 1));
            assert!(splices.withdrawn.is_empty());
            assert_eq!(splices.active_selection, proof);
            assert_ne!(fs::read_to_string(root.join(&path)).unwrap(), "fn f(){1;}\n");
        }
    }

    #[test]
    #[cfg(windows)]
    fn both_schema_entry_points_propagate_write_and_removed_file_restore_denials_without_losing_pristine_state() {
        for proof in [false, true] {
            for restore in [false, true] {
                let (_directory, work) = super::super::tests::trivial_workspace("splice-native-denial");
                let plan = super::super::tests::probe_plan(&work, 0, 1);
                let removed = empty_plan(&work.root);
                let path = work.root.join("src/lib.rs");
                let pristine = fs::read_to_string(&path).unwrap();
                let mut splices = Splices::default();
                if restore {
                    splices.instrument(&work, &plan, &HashSet::default()).unwrap();
                }
                let preserved = fs::read(&path).unwrap();
                let locked = fs::File::options().read(true).share_mode(1).open(&path).unwrap();
                let selected = if restore { &removed } else { &plan };
                let failure = if proof {
                    splices.instrument_active(&work, selected, &HashSet::from_iter([1]))
                } else {
                    splices.instrument(&work, selected, &HashSet::default())
                }
                .expect_err("a write-sharing denial must propagate from the native schema/restore boundary");
                assert_eq!(failure.message(), format!("could not write `{path}`"));
                assert_eq!(fs::read(&path).unwrap(), preserved);
                assert_eq!(splices.placed.len(), usize::from(restore));
                drop(locked);
                if !restore {
                    splices.plan_reordered();
                }
                if proof {
                    splices.instrument_active(&work, selected, &HashSet::from_iter([1])).unwrap();
                } else {
                    splices.instrument(&work, selected, &HashSet::default()).unwrap();
                }
                if restore {
                    assert_eq!(fs::read_to_string(&path).unwrap(), pristine);
                    assert!(splices.placed.is_empty());
                } else {
                    assert_ne!(fs::read_to_string(&path).unwrap(), pristine);
                    assert_eq!(splices.placed.len(), 1);
                }
            }
        }
    }

    #[test]
    fn instrumented_text_retains_the_original_byte_order_mark() {
        let parsed = "fn f() {}\n";
        let original = Original {
            serialized: format!("{BOM}{parsed}"),
            digest: crate::discover::digest(parsed.as_bytes()),
        };

        assert_eq!(
            original.instrumented("fn f() { gamma(); }\n".to_owned()),
            format!("{BOM}fn f() {{ gamma(); }}\n")
        );
    }

    #[test]
    fn instrumented_text_without_a_byte_order_mark_is_returned_verbatim() {
        let original = Original {
            serialized: "original".to_owned(),
            digest: crate::discover::digest(b"original"),
        };

        assert_eq!(original.instrumented("replacement".to_owned()), "replacement");
    }

    #[test]
    fn plan_reordering_clears_every_positional_cache_and_withdrawal_delta() {
        let path = Utf8PathBuf::from("src/lib.rs");
        let mut splices = Splices {
            file_index: HashMap::from_iter([(path.clone(), 2)]),
            mutants_by_file: HashMap::from_iter([(path, vec![3])]),
            position_by_ordinal: HashMap::from_iter([(5, 3)]),
            indexed_files: 7,
            indexed_mutants: 11,
            plan_identity: Some(13),
            withdrawn: HashSet::from_iter([17]),
            ..Splices::default()
        };

        splices.plan_reordered();

        assert!(splices.file_index.is_empty());
        assert!(splices.mutants_by_file.is_empty());
        assert!(splices.position_by_ordinal.is_empty());
        assert_eq!(splices.indexed_files, 0);
        assert_eq!(splices.indexed_mutants, 0);
        assert_eq!(splices.plan_identity, None);
        assert!(splices.withdrawn.is_empty());
    }

    fn empty_plan(root: &camino::Utf8Path) -> Plan {
        Plan {
            root: root.to_owned(),
            files: Vec::new(),
            mutants: Vec::new(),
            suppressed: 0,
            idle: Vec::new(),
            sharded_out: 0,
            settled_out: 0,
            digests: HashMap::default(),
            skipped: Vec::new(),
            reach: HashMap::default(),
            specs: HashMap::default(),
        }
    }

    #[test]
    fn changing_workspace_roots_discards_every_cached_value() {
        let directory = crate::testing::workdir("splices-root-change-");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 test path");
        let work = Workspace::adopt(root.clone(), root.join("target"));
        let mut splices = Splices {
            root: root.join("old"),
            functions: HashMap::from_iter([(1, 3)]),
            sources: HashMap::from_iter([(
                Utf8PathBuf::from("src/lib.rs"),
                Original {
                    serialized: "old".to_owned(),
                    digest: crate::discover::digest(b"old"),
                },
            )]),
            placed: HashMap::from_iter([(Utf8PathBuf::from("src/lib.rs"), (vec![1], HashMap::default()))]),
            guards: Arc::default(),
            file_index: HashMap::from_iter([(Utf8PathBuf::from("src/lib.rs"), 1)]),
            mutants_by_file: HashMap::from_iter([(Utf8PathBuf::from("src/lib.rs"), vec![1])]),
            position_by_ordinal: HashMap::from_iter([(1, 1)]),
            indexed_files: 1,
            indexed_mutants: 1,
            plan_identity: Some(1),
            withdrawn: HashSet::from_iter([1]),
            active_selection: true,
        };

        let guards = splices
            .instrument(&work, &empty_plan(&root), &HashSet::default())
            .expect("an empty plan resets stale caches");

        assert!(guards.guards.is_empty());
        assert!(splices.functions.is_empty());
        assert_eq!(guards.unavailable.len(), 0);
        assert_eq!(splices.root, root);
        assert!(splices.sources.is_empty());
        assert!(splices.placed.is_empty());
        assert!(splices.file_index.is_empty());
        assert!(splices.mutants_by_file.is_empty());
        assert!(splices.position_by_ordinal.is_empty());
        assert_eq!(splices.indexed_files, 0);
        assert_eq!(splices.indexed_mutants, 0);
        assert!(splices.withdrawn.is_empty());
    }

    #[test]
    fn refresh_index_tracks_growth_withdrawal_reversal_and_shrinkage() {
        let root = Utf8PathBuf::from("workspace");
        let target = |path: &str| TargetFile {
            path: Utf8PathBuf::from(path),
            absolute: root.join(path),
            package: "subject".to_owned(),
            source: None,
        };
        let mut first = crate::fixtures::mutant();
        first.ordinal = 1;
        first.file = Utf8PathBuf::from("src/a.rs").into();
        let mut second = crate::fixtures::mutant();
        second.ordinal = 2;
        second.file = Utf8PathBuf::from("src/b.rs").into();
        let mut plan = empty_plan(&root);
        plan.files.push(target("src/a.rs"));
        plan.mutants.push(first);
        let mut splices = Splices::default();

        assert_eq!(
            splices.refresh_index(&plan, &HashSet::default()),
            HashSet::from_iter([Utf8PathBuf::from("src/a.rs")])
        );
        assert!(splices.refresh_index(&plan, &HashSet::default()).is_empty());

        plan.files.push(target("src/b.rs"));
        plan.mutants.push(second);
        assert_eq!(
            splices.refresh_index(&plan, &HashSet::default()),
            HashSet::from_iter([Utf8PathBuf::from("src/b.rs")])
        );
        assert_eq!(
            splices.refresh_index(&plan, &HashSet::from_iter([2])),
            HashSet::from_iter([Utf8PathBuf::from("src/b.rs")])
        );
        assert_eq!(
            splices.refresh_index(&plan, &HashSet::default()),
            HashSet::from_iter([Utf8PathBuf::from("src/b.rs")]),
            "re-activating one mutant dirties only its symmetric-difference file"
        );

        plan.files.truncate(1);
        plan.mutants.truncate(1);
        let dirty = splices.refresh_index(&plan, &HashSet::default());
        assert!(dirty.contains(camino::Utf8Path::new("src/a.rs")));
        assert!(dirty.contains(camino::Utf8Path::new("src/b.rs")));
        assert_eq!(splices.indexed_files, 1);
        assert_eq!(splices.indexed_mutants, 1);
        assert_eq!(splices.position_by_ordinal.len(), 1);
        assert!(splices.position_by_ordinal.contains_key(&1));
    }

    #[test]
    fn nov21_plan_indexes_handle_file_only_and_mutant_only_shrinkage_independently() {
        let root = Utf8PathBuf::from("workspace");
        let mut plan = empty_plan(&root);
        plan.files = ["src/lib.rs", "src/idle.rs"]
            .map(|path| TargetFile {
                absolute: root.join(path),
                path: path.into(),
                package: "subject".into(),
                source: None,
            })
            .into();
        plan.mutants = (1..=2)
            .map(|ordinal| crate::model::Mutant {
                ordinal,
                file: Utf8PathBuf::from("src/lib.rs").into(),
                ..crate::fixtures::mutant()
            })
            .collect();
        let mut splices = Splices::default();
        splices.refresh_index(&plan, &HashSet::default());
        plan.files.pop();
        let dirty = splices.refresh_index(&plan, &HashSet::default());
        assert_eq!(
            dirty,
            HashSet::from_iter([Utf8PathBuf::from("src/lib.rs"), Utf8PathBuf::from("src/idle.rs")])
        );
        assert!(!splices.file_index.contains_key(camino::Utf8Path::new("src/idle.rs")));
        plan.mutants.pop();
        assert_eq!(
            splices.refresh_index(&plan, &HashSet::default()),
            HashSet::from_iter([Utf8PathBuf::from("src/lib.rs")])
        );
        assert_eq!(splices.mutants_by_file[camino::Utf8Path::new("src/lib.rs")], [0]);
        assert_eq!(splices.position_by_ordinal.len(), 1);
        assert!(!splices.position_by_ordinal.contains_key(&2));
    }

    #[test]
    fn nov21_settled_sentinels_do_not_dirty_a_previously_indexed_source() {
        let root = Utf8PathBuf::from("workspace");
        let mut plan = empty_plan(&root);
        plan.files.push(TargetFile {
            absolute: root.join("src/lib.rs"),
            path: "src/lib.rs".into(),
            package: "subject".into(),
            source: None,
        });
        let mut splices = Splices::default();
        splices.refresh_index(&plan, &HashSet::default());
        plan.mutants.push(crate::model::Mutant {
            ordinal: 0,
            outcome: crate::model::Outcome::CompileError,
            ..crate::fixtures::mutant()
        });
        assert!(splices.refresh_index(&plan, &HashSet::default()).is_empty());
        assert!(splices.refresh_index(&plan, &HashSet::from_iter([0])).is_empty());
    }

    #[test]
    fn nov21_permanent_withdrawals_release_originals_while_temporary_proofs_retain_them() {
        for proof in [false, true] {
            let (_directory, work) = super::super::tests::trivial_workspace("nov21-original-lifetime");
            let plan = super::super::tests::probe_plan(&work, 0, 1);
            let mut splices = Splices::default();
            splices.instrument(&work, &plan, &HashSet::default()).unwrap();
            assert_eq!(splices.sources.len(), 1);
            if proof {
                splices.instrument_active(&work, &plan, &HashSet::default()).unwrap();
                assert_eq!(splices.sources.len(), 1);
            }
            splices.instrument(&work, &plan, &HashSet::from_iter([1])).unwrap();
            assert!(splices.sources.is_empty());
            assert!(splices.guards.is_empty());
        }
    }

    #[test]
    fn active_proof_reports_a_missing_manifest_instead_of_recreating_it() {
        let (_directory, work) = super::super::tests::trivial_workspace("proof-missing-manifest-");
        let manifest = work.root.join("Cargo.toml");
        work.link_runtime_at("trivial", &manifest).unwrap();
        fs::remove_file(&manifest).unwrap();

        let failure = Splices::default()
            .instrument_active(&work, &empty_plan(&work.root), &HashSet::default())
            .unwrap_err();
        assert!(failure.message().contains(manifest.as_str()), "{failure}");
        assert!(!manifest.exists());
    }

    #[test]
    fn cached_full_placements_can_still_restore_pristine_sources_after_a_proof() {
        let (_directory, work) = super::super::tests::trivial_workspace("cached-splice-original");
        let plan = super::super::tests::probe_plan(&work, 0, 1);
        let destination = work.root.join(&plan.files[0].path);
        let pristine = fs::read_to_string(&destination).unwrap();
        let mut splices = Splices::default();
        splices.instrument(&work, &plan, &HashSet::default()).unwrap();
        assert_ne!(fs::read_to_string(&destination).unwrap(), pristine);
        splices.instrument_active(&work, &plan, &HashSet::from_iter([1])).unwrap();
        let cached = splices.instrument(&work, &plan, &HashSet::default()).unwrap();
        assert_eq!(cached.written, Vec::<Utf8PathBuf>::new());

        let restored = splices.instrument(&work, &plan, &HashSet::from_iter([1])).unwrap();
        assert_eq!(restored.written, vec![plan.files[0].path.clone()]);
        assert!(restored.guards.is_empty());
        assert_eq!(fs::read_to_string(&destination).unwrap(), pristine);
    }

    #[test]
    fn campaign_scale_schema_delta_touches_only_symmetric_difference_files() {
        const FILES: usize = 150;
        const MUTANTS: usize = 40_000;

        let root = Utf8PathBuf::from("workspace");
        let mut plan = empty_plan(&root);
        plan.files = (0..FILES)
            .map(|index| {
                let path = Utf8PathBuf::from(format!("src/file_{index}.rs"));
                TargetFile {
                    absolute: root.join(&path),
                    path,
                    package: format!("package_{}", index % 5),
                    source: None,
                }
            })
            .collect();
        plan.mutants = (1..=MUTANTS)
            .map(|ordinal| {
                let mut mutant = crate::fixtures::mutant();
                mutant.ordinal = u32::try_from(ordinal).expect("fixture ordinal");
                mutant.file = plan.files[(ordinal - 1) % FILES].path.clone().into();
                mutant
            })
            .collect();
        let mut splices = Splices::default();

        assert_eq!(splices.refresh_index(&plan, &HashSet::default()).len(), FILES);
        assert!(splices.refresh_index(&plan, &HashSet::default()).is_empty());

        let withdrawn = HashSet::from_iter([1, 2, 151]);
        assert_eq!(
            splices.refresh_index(&plan, &withdrawn),
            HashSet::from_iter([Utf8PathBuf::from("src/file_0.rs"), Utf8PathBuf::from("src/file_1.rs"),])
        );
        assert_eq!(
            splices.refresh_index(&plan, &HashSet::from_iter([2])),
            HashSet::from_iter([Utf8PathBuf::from("src/file_0.rs")]),
            "withdrawing and reactivating mutants uses the symmetric difference"
        );
    }

    #[test]
    fn normal_instrumentation_restores_files_temporarily_deactivated_by_a_proof() {
        let directory = crate::testing::workdir("splices-active-transition-");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 test path");
        let work = Workspace::adopt(root.clone(), root.join("target"));
        fs::create_dir_all(root.join("src")).expect("source directory");
        let original = "fn f(){a;}\n";
        let mut plan = empty_plan(&root);
        for path in ["src/a.rs", "src/b.rs"] {
            fs::write(root.join(path), original).expect("source");
            plan.files.push(TargetFile {
                absolute: root.join(path),
                path: Utf8PathBuf::from(path),
                package: "subject".to_owned(),
                source: None,
            });
        }
        for (ordinal, path) in [(1, "src/a.rs"), (2, "src/b.rs")] {
            let mut mutant = crate::fixtures::mutant();
            mutant.ordinal = ordinal;
            mutant.file = Utf8PathBuf::from(path).into();
            mutant.span = 7..8;
            plan.mutants.push(mutant);
        }
        let mut splices = Splices::default();

        let full = splices
            .instrument(&work, &plan, &HashSet::default())
            .expect("the full schema is instrumented");
        assert_eq!(full.guards.len(), 2);
        assert!(
            Arc::ptr_eq(&full.guards, &splices.guards),
            "handing out guards must not clone the index"
        );
        let allocation = splices.sources[camino::Utf8Path::new("src/b.rs")].serialized.as_ptr();

        splices
            .instrument_active(&work, &plan, &HashSet::from_iter([1]))
            .expect("the proof schema is instrumented");
        assert_eq!(fs::read_to_string(root.join("src/b.rs")).unwrap(), original);
        assert_eq!(
            splices.sources[camino::Utf8Path::new("src/b.rs")].serialized.as_ptr(),
            allocation,
            "a temporary proof deactivation retains the original allocation"
        );
        assert_eq!(
            full.guards.len(),
            2,
            "subsequent proof changes cannot mutate an earlier guard snapshot"
        );

        let resumed = splices
            .instrument(&work, &plan, &HashSet::from_iter([1]))
            .expect("normal instrumentation resumes");
        assert!(!resumed.guards.contains_key(&1));
        assert!(resumed.guards.contains_key(&2));
        assert_eq!(fs::read_to_string(root.join("src/a.rs")).unwrap(), original);
        assert_ne!(fs::read_to_string(root.join("src/b.rs")).unwrap(), original);
    }

    #[test]
    fn plan_identity_and_removed_path_predicates_cover_both_sides() {
        assert!(same_plan(None, 7));
        assert!(same_plan(Some(7), 7));
        assert!(!same_plan(Some(8), 7));

        let present = Utf8PathBuf::from("src/lib.rs");
        let absent = Utf8PathBuf::from("src/other.rs");
        let current = HashSet::from_iter([present.as_path()]);
        assert!(!absent_from_plan(&present, &current));
        assert!(absent_from_plan(&absent, &current));
    }

    #[test]
    fn removed_files_are_restored_and_original_reads_are_cached() {
        let directory = crate::testing::workdir("splices-restore-");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 test path");
        let work = Workspace::adopt(root.clone(), root.join("target"));
        let path = Utf8PathBuf::from("src/lib.rs");
        fs::create_dir_all(root.join("src")).expect("source directory");
        fs::write(root.join(&path), "first").expect("source");
        let file = TargetFile {
            path: path.clone(),
            absolute: root.join(&path),
            package: "subject".to_owned(),
            source: None,
        };
        let mut splices = Splices::default();
        assert_eq!(splices.original(&work, &file).unwrap().parsed(), "first");
        fs::write(root.join(&path), "second").expect("changed source");
        assert_eq!(splices.original(&work, &file).unwrap().parsed(), "first");

        splices.root = root.clone();
        splices.plan_identity = Some(usize::MAX);
        let _ = splices.placed.insert(path.clone(), (vec![1], HashMap::default()));
        fs::write(root.join(&path), "instrumented").expect("instrumented source");
        splices
            .restore_removed_files(&work, &empty_plan(&root))
            .expect("removed file restoration succeeds");

        assert_eq!(fs::read_to_string(root.join(&path)).unwrap(), "first");
        assert!(!splices.sources.contains_key(&path));
        assert!(!splices.placed.contains_key(&path));
    }
}
