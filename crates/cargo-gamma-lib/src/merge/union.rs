// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The union that turns per-shard reports into one score.

use core::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ptr::from_ref;

use super::merged::Merged;
use super::status::{NEVER_RUN, RetainedRole, classify_retained};
use super::verdict::Verdict;
use crate::elements::{
    FileResult, MergeProvenance, MutantResult, Report, RunInfo, SourceProvenance, VerdictProvenance, is_not_built_status,
};
use crate::merge::lineage::Lineage;
use crate::model::MUTANT_ID_VERSION;

fn population_is_authoritative(source: (u64, &str, &str), population: (u64, &str, &str)) -> bool {
    // Equal rank means both sightings describe the same generation, so the selected population is
    // authoritative about which identities that generation contains.
    source <= population
}

/// Merges reports, keeping the most recent verdict per mutant ID.
///
/// `now` and `window` are passed in rather than read from the clock so that the freshness rule is
/// testable and so that re-merging the same inputs twice gives the same answer.
#[must_use]
#[cfg_attr(coverage_nightly, coverage(off))]
#[expect(
    clippy::too_many_lines,
    reason = "the merge keeps one ordered pass over report populations and winning verdicts"
)]
pub fn merge(reports: &[(String, Report)], now: u64, window: Option<u64>) -> Merged {
    // Hashed rather than ordered. Every one of these is a lookup table — is this id withdrawn, what
    // is this file's selected source, which verdict is currently winning — and none of them decides
    // what the merged document says, because the document's order is re-established where it is
    // written: files by the ordered map the report holds them in, mutants by an explicit sort on
    // line and id, and provenance by the ordered maps it is recorded in. The distinction matters at
    // the scale this is built for, where thousands of reports each contribute their mutants and
    // every one of them costs several string comparisons down a tree.
    //
    // `std`'s hasher, deliberately, and not the fast one used elsewhere in this crate: these keys
    // are mutant ids and paths read out of report files this tool did not write, so a hasher chosen
    // for speed over collision resistance would let whoever wrote them decide how long a merge
    // takes.
    let mut latest: HashMap<&str, Verdict<'_>> = HashMap::new();
    let mut sightings: HashMap<&str, Sighting<'_>> = HashMap::new();
    let mut out = Merged::default();
    let mut lineages = Lineages::default();
    let selected_identity_version = reports
        .iter()
        .map(|(_, report)| identity_version(report))
        .max()
        .unwrap_or(MUTANT_ID_VERSION);
    let compatible: Vec<&(String, Report)> = reports
        .iter()
        .filter(|(_, report)| identity_version(report) == selected_identity_version)
        .collect();

    out.identity_incompatible = reports
        .iter()
        .filter(|(_, report)| identity_version(report) != selected_identity_version)
        .map(|(name, _report)| name.clone())
        .collect();

    let current = populations(&compatible, &mut lineages);
    let sources = sources(&compatible, &mut lineages);

    out.unchecked = compatible
        .iter()
        .flat_map(|(_name, report)| report.files.keys())
        .filter(|path| !current.contains_key(path.as_str()))
        .collect::<HashSet<_>>()
        .len();

    out.shard_count = rotation(&compatible);
    let weights = compatible
        .iter()
        .filter_map(|(_, report)| report.config.as_ref()?.shard.as_ref())
        .map(|shard| (shard.count, shard.effective_weights()))
        .max();

    for (name, report) in compatible.iter().copied() {
        let input_name = name.as_str();

        if let Some(shard) = report.config.as_ref().and_then(|config| config.shard.as_ref()) {
            let _ = out.shards_seen.insert(shard.index);

            if weights
                .as_ref()
                .is_some_and(|(count, weights)| *count != shard.count || *weights != shard.effective_weights())
            {
                out.inconsistent.push(name.clone());
            }
        }

        for (path, file) in &report.files {
            let Some(source) = sources.get(path.as_str()) else {
                // #[gamma::skip(loop.continue_to_break, reason = "sources visits every file of every compatible report and inserts one Source for each path; merge then iterates the identical compatible reports and files. sources.get(path) cannot be None, so its let-else continue/break branch is unreachable.", tag = "equivalent")]
                continue;
            };
            let (source_at, source_origin, source_lineage) = source_provenance(input_name, report, path, file, &mut lineages);
            let name_filtered = source_name_filtered(report, path);
            let compatible = file.source == source.file.source && file.language == source.file.language;

            for mutant in &file.mutants {
                let sighting = sighting_provenance(report, mutant, source_at, source_origin, &source_lineage, name_filtered);
                match sightings.entry(mutant.id.as_str()) {
                    Entry::Vacant(slot) => {
                        let _ = slot.insert(sighting);
                    }
                    Entry::Occupied(mut slot) => {
                        let held = slot.get_mut();
                        match rank(sighting.origin, sighting.started_at, &sighting.lineage).cmp(&rank(
                            held.origin,
                            held.started_at,
                            &held.lineage,
                        )) {
                            Ordering::Greater => *held = sighting,
                            // Equal-rank twins can differ only in their filter flag; keep either
                            // one's protection so the outcome does not depend on input order.
                            Ordering::Equal => held.name_filtered |= sighting.name_filtered,
                            Ordering::Less => {}
                        }
                    }
                }

                let (tested_at, origin, lineage, name_filtered) =
                    verdict_provenance(input_name, report, mutant, name_filtered, &mut lineages);

                retain(
                    &mut latest,
                    Candidate {
                        mutant,
                        path,
                        tested_at,
                        origin,
                        lineage,
                        compatible,
                        name_filtered,
                        source_rank: (source.started_at, source.origin, source.lineage.clone()),
                    },
                );
            }
        }
    }

    // Decide withdrawal after collecting all sightings. An older complete population may omit an
    // ID later seen by a filtered run; an earlier compatible presentation is still needed to render
    // that later verdict, even though its own source predates the complete population.
    let mut withdrawn = 0;
    latest.retain(|id, verdict| {
        let sighting = sightings
            .get(id)
            .expect("every retained verdict was inserted alongside a source sighting");
        let removed = current.get(verdict.file).is_some_and(|population| {
            !population.ids.contains(*id)
                && population_is_authoritative(
                    rank(sighting.origin, sighting.started_at, &sighting.lineage),
                    rank(population.origin, population.started_at, &population.lineage),
                )
        });
        withdrawn += usize::from(removed);
        !removed
    });

    let mut files: HashMap<&str, Vec<&Verdict<'_>>> = HashMap::new();

    out.withdrawn = withdrawn;

    // The dissenters are named in whatever order the inputs arrived in, and a shell glob chooses
    // that; sorting is what stops the same rotation reading differently on two machines.
    out.inconsistent.sort();
    out.identity_incompatible.sort();

    for (id, verdict) in &latest {
        if verdict.presentation.is_none() {
            *out.incompatible_files.entry(verdict.file.to_owned()).or_default() += 1;
            if verdict.name_filtered || sightings.get(id).is_some_and(|sighting| sighting.name_filtered) {
                out.unpresentable_filtered += 1;
            }
            continue;
        }

        let role = classify_retained(&verdict.mutant.status, verdict.mutant.status_reason.as_deref());
        if matches!(role, RetainedRole::Pending) {
            out.never_tested += 1;
        } else if window.is_some_and(|window| now.saturating_sub(verdict.tested_at) > window) {
            out.stale += 1;
        } else {
            out.fresh += 1;
        }

        if matches!(role, RetainedRole::Flaky) {
            out.flaky.push(format!(
                "{} in {}: {}",
                crate::report::encode_controls(&verdict.mutant.id),
                crate::report::encode_controls(verdict.file),
                crate::report::encode_controls(verdict.mutant.status_reason.as_deref().unwrap_or("flaky"))
            ));
        }

        match role {
            RetainedRole::Detected => {
                out.valid += 1;
                out.detected += 1;
            }
            RetainedRole::Undetected => out.valid += 1,
            RetainedRole::Ungradeable => out.ungradeable += 1,
            RetainedRole::BenignExclusion | RetainedRole::Pending | RetainedRole::Flaky => {}
        }

        files.entry(verdict.file).or_default().push(verdict);
    }

    out.flaky.sort();

    // A rendered report cannot carry a filtered verdict that has no presentation in its selected
    // source. Publishing this partial result would erase the verdict from every later staged merge.
    if out.unpresentable_filtered == 0 {
        out.report = rebuild(&compatible, &sources, &sightings, files);
    }
    out
}

/// The mutant-identity scheme a report belongs to.
fn identity_version(report: &Report) -> u32 {
    report.identity_version()
}

struct Candidate<'report> {
    mutant: &'report MutantResult,
    path: &'report str,
    tested_at: u64,
    origin: &'report str,
    lineage: Lineage<'report>,
    compatible: bool,
    name_filtered: bool,
    source_rank: (u64, &'report str, Lineage<'report>),
}

/// Retains the newest verdict and the newest presentation that fits the selected source.
fn retain<'report>(latest: &mut HashMap<&'report str, Verdict<'report>>, candidate: Candidate<'report>) {
    let Candidate {
        mutant,
        path,
        tested_at,
        origin,
        lineage,
        compatible,
        name_filtered,
        source_rank,
    } = candidate;
    let entry = latest.entry(mutant.id.as_str());

    match entry {
        Entry::Vacant(slot) => {
            let _ = slot.insert(Verdict {
                mutant,
                file: path,
                tested_at,
                origin,
                lineage,
                name_filtered,
                presentation: compatible.then_some(mutant),
                presentation_rank: compatible.then_some(source_rank),
            });
        }

        // The winner is whichever verdict ranks higher, decided the same way everywhere else in
        // the merge: a real verdict always outranks `Pending`, then the newer run wins, then an
        // equal-timestamp tie falls to the report name. A newer listing cannot blank an older
        // earned verdict, but it can supply its presentation when it fits the selected source.
        Entry::Occupied(mut slot) => {
            let held = slot.get();
            let order = verdict_rank(&mutant.status, origin, tested_at, &lineage).cmp(&verdict_rank(
                &held.mutant.status,
                held.origin,
                held.tested_at,
                &held.lineage,
            ));
            let winner = order.is_gt();
            let newer_presentation = compatible
                && held
                    .presentation_rank
                    .as_ref()
                    .is_none_or(|(at, origin, lineage)| rank(source_rank.1, source_rank.0, &source_rank.2) > rank(origin, *at, lineage));

            if winner {
                let (file, presentation, presentation_rank) = if newer_presentation {
                    (path, Some(mutant), Some(source_rank))
                } else {
                    (held.file, held.presentation, held.presentation_rank.clone())
                };

                let _ = slot.insert(Verdict {
                    mutant,
                    file,
                    tested_at,
                    origin,
                    lineage,
                    name_filtered,
                    presentation,
                    presentation_rank,
                });
            } else {
                let held = slot.get_mut();
                // As with sightings, an equal-rank twin keeps either input's filter protection.
                held.name_filtered |= order.is_eq() && name_filtered;
                if newer_presentation {
                    held.file = path;
                    held.presentation = Some(mutant);
                    held.presentation_rank = Some(source_rank);
                }
            }
        }
    }
}

/// The stable ranking that decides, without ever consulting input order, which of two reports a
/// choice prefers.
///
/// A report ranks first by when its run started and then, when that ties — the collision this whole
/// change exists to make deterministic, and the case of a report with no config, whose start is
/// taken as zero — by its name, then by its persisted lineage. The lineage distinguishes separate
/// reports that happened to use the same name and time before they were staged. Population, base
/// document, and source text all rank by this one key, so an equal-timestamp tie resolves to the
/// same report at every one of them and a merged file's mutants are never rendered over a different
/// report's source.
const fn rank<'name, 'lineage>(name: &'name str, started_at: u64, lineage: &'lineage str) -> (u64, &'name str, &'lineage str) {
    (started_at, name, lineage)
}

/// How strongly a candidate verdict should be preferred, with the greatest winning.
///
/// A real verdict outranks `Pending` however much older it is: the report carrying the `Pending` is
/// usually a listing of what still exists rather than a run, and letting it blank a verdict an
/// actual run earned would make the merged score a report about nothing. Only below that does
/// recency matter, and an equal-timestamp tie falls to [`rank`] so the winner is the same whichever
/// order the inputs arrived in.
fn verdict_rank<'name, 'lineage>(
    status: &str,
    name: &'name str,
    tested_at: u64,
    lineage: &'lineage str,
) -> (bool, (u64, &'name str, &'lineage str)) {
    (status != NEVER_RUN, rank(name, tested_at, lineage))
}

/// The complete set of mutant ids each file currently admits, where an input says so.
///
/// Only an explicitly complete, unsharded, unmerged, unfiltered report can answer this. A partial,
/// name-filtered, or legacy report contributes observations, but reading its silence as withdrawal
/// could erase live mutants.
///
/// Two unsharded, unfiltered reports with the same timestamp describe the same commit, so one is as
/// good as the other; the tie is settled by [`rank`] rather than by which was named first, which
/// keeps the population — and so the whole score — independent of input order.
struct Population<'report> {
    started_at: u64,
    origin: &'report str,
    lineage: Lineage<'report>,
    ids: HashSet<&'report str>,
}

/// A file's source and language as one presentation unit.
#[derive(Clone)]
struct Source<'report> {
    file: &'report FileResult,
    started_at: u64,
    origin: &'report str,
    lineage: Lineage<'report>,
    name_filtered: bool,
}

/// A mutant's latest source sighting, independent of the file source chosen for rendering.
struct Sighting<'report> {
    started_at: u64,
    origin: &'report str,
    lineage: Lineage<'report>,
    name_filtered: bool,
}

fn populations<'report>(
    reports: &[&'report (String, Report)],
    lineages: &mut Lineages<'report>,
) -> HashMap<&'report str, Population<'report>> {
    let mut newest: HashMap<&str, Population<'_>> = HashMap::new();

    for (name, report) in reports.iter().copied() {
        if !report
            .config
            .as_ref()
            .is_some_and(|config| config.population_complete && config.shard.is_none() && !config.merged && !config.name_filtered)
        {
            continue;
        }

        let at = started_at(report);

        for (path, file) in &report.files {
            let ids: HashSet<&str> = file.mutants.iter().map(|mutant| mutant.id.as_str()).collect();

            match newest.entry(path.as_str()) {
                Entry::Vacant(slot) => {
                    let _ = slot.insert(Population {
                        started_at: at,
                        origin: name,
                        lineage: lineages.source(name, file),
                        ids,
                    });
                }

                Entry::Occupied(mut slot) => {
                    let held = slot.get();

                    let lineage = lineages.source(name, file);

                    if rank(name, at, &lineage) > rank(held.origin, held.started_at, &held.lineage) {
                        let _ = slot.insert(Population {
                            started_at: at,
                            origin: name,
                            lineage,
                            ids,
                        });
                    }
                }
            }
        }
    }

    newest
}

/// The shard count the merged rotation is measured against.
///
/// The largest any input claims, which is a choice the argument order cannot reach: first-wins made
/// `merge a.json b.json` and `merge b.json a.json` report different rotation coverage and different
/// missing shards, in a file built end to end around the opposite property — `populations`,
/// `rebuild` and `verdict_rank` all route through [`rank`] for exactly that reason.
///
/// The maximum rather than the newest input's count, because it is the only order-free rule that
/// also keeps coverage a fraction of at most one: every input's index is below its own count, so
/// taking the largest count leaves every index seen inside the rotation being counted up to. Taking
/// the newest input's count could put a shard from a wider rotation past the end of a narrower one,
/// which is how "3 of 2 shards seen, 150% of the rotation" gets printed. Inputs that disagree are
/// still named in [`Merged::inconsistent`], because a merge across two different partitions of the
/// population is a coverage figure nobody should read.
fn rotation(reports: &[&(String, Report)]) -> Option<u32> {
    reports
        .iter()
        .filter_map(|(_, report)| {
            let config = report.config.as_ref()?;

            config.shard.as_ref()
        })
        .map(|shard| shard.count)
        .max()
}

/// When a report's run started, or zero when it does not say.
fn started_at(report: &Report) -> u64 {
    report.config.as_ref().map_or(0, |config| config.started_at)
}

/// Finds the provenance of the source a report renders for one file.
fn source_provenance<'report>(
    name: &'report str,
    report: &'report Report,
    path: &str,
    file: &'report FileResult,
    lineages: &mut Lineages<'report>,
) -> (u64, &'report str, Lineage<'report>) {
    let provenance = report
        .config
        .as_ref()
        .and_then(|config| config.merge_provenance.as_ref())
        .and_then(|provenance| provenance.sources.get(path));

    if let Some(provenance) = provenance {
        let lineage = if provenance.lineage.is_empty() {
            lineages.source(provenance.origin.as_str(), file)
        } else {
            Lineage::Borrowed(&provenance.lineage)
        };

        (provenance.started_at, provenance.origin.as_str(), lineage)
    } else {
        (started_at(report), name, lineages.source(name, file))
    }
}

/// Prefers staged per-file provenance over the report flag; missing run metadata is unfiltered.
fn source_name_filtered(report: &Report, path: &str) -> bool {
    let Some(config) = report.config.as_ref() else {
        return false;
    };

    config
        .merge_provenance
        .as_ref()
        .and_then(|provenance| provenance.sources.get(path))
        .map_or(config.name_filtered, |source| source.name_filtered)
}

/// Prefers persisted mutant sightings over the rendered source generation.
/// Older reports without sightings use the source generation and lineage; empty stored lineages
/// also fall back to the supplied source lineage.
fn sighting_provenance<'report>(
    report: &'report Report,
    mutant: &MutantResult,
    source_at: u64,
    source_origin: &'report str,
    source_lineage: &Lineage<'report>,
    name_filtered: bool,
) -> Sighting<'report> {
    let provenance = report
        .config
        .as_ref()
        .and_then(|config| config.merge_provenance.as_ref())
        .and_then(|provenance| provenance.sightings.get(mutant.id.as_str()));

    provenance.map_or_else(
        || Sighting {
            started_at: source_at,
            origin: source_origin,
            lineage: source_lineage.clone(),
            name_filtered,
        },
        |sighting| Sighting {
            started_at: sighting.started_at,
            origin: sighting.origin.as_str(),
            lineage: if sighting.lineage.is_empty() {
                source_lineage.clone()
            } else {
                Lineage::Borrowed(&sighting.lineage)
            },
            name_filtered: sighting.name_filtered,
        },
    )
}

/// Finds the run that established one verdict.
fn verdict_provenance<'report>(
    name: &'report str,
    report: &'report Report,
    mutant: &MutantResult,
    name_filtered: bool,
    lineages: &mut Lineages<'report>,
) -> (u64, &'report str, Lineage<'report>, bool) {
    let provenance = report
        .config
        .as_ref()
        .and_then(|config| config.merge_provenance.as_ref())
        .and_then(|provenance| provenance.verdicts.get(mutant.id.as_str()));

    if let Some(provenance) = provenance {
        let lineage = if provenance.lineage.is_empty() {
            lineages.verdict(provenance.origin.as_str(), mutant)
        } else {
            Lineage::Borrowed(&provenance.lineage)
        };

        (provenance.started_at, provenance.origin.as_str(), lineage, provenance.name_filtered)
    } else {
        (started_at(report), name, lineages.verdict(name, mutant), name_filtered)
    }
}

/// Gives an original source or verdict a stable identity that survives staged merges.
fn lineage(parts: &[&[u8]]) -> Lineage<'static> {
    let mut hasher = blake3::Hasher::new();

    for part in parts {
        let _ = hasher.update(&(part.len() as u64).to_le_bytes());
        let _ = hasher.update(part);
    }

    let hex = hasher.finalize().to_hex();
    Lineage::Inline(
        hex.as_bytes()
            .try_into()
            .expect("blake3 encodes its 32-byte hash as exactly 64 ASCII hex bytes"),
    )
}

/// The lineages computed so far, and the buffer they are computed in.
///
/// Both halves exist because the same work was being repeated. A file's source lineage is a hash of
/// its entire source text, and the merge asks for it three times over — once choosing the current
/// population, once choosing the source generation, and once per report as the verdicts are walked
/// — so on a workspace of any size the merge spent most of its time hashing source it had already
/// hashed. A verdict's lineage is a hash of the mutant's JSON encoding, and every unprovenanced
/// mutant allocated a fresh vector to hold an encoding that was read once and dropped.
///
/// Neither changes what is hashed. Lineage bytes are written into merged reports and compared
/// against ones written by earlier versions, so the inputs to [`lineage`] are exactly what they
/// were; only the number of times they are assembled has changed.
#[derive(Default)]
struct Lineages<'report> {
    /// Keyed by the file's address as well as its origin name, because a file's lineage depends on
    /// both and one `FileResult` is asked about under several names as provenance is followed. The
    /// address is a key rather than a claim about the file: every `FileResult` here is owned by the
    /// reports, which outlive the merge, so no two live entries can share an address.
    sources: HashMap<(usize, &'report str), Lineage<'report>>,

    /// Reused for every verdict encoding, so the merge allocates one buffer rather than one per
    /// mutant.
    scratch: Vec<u8>,
}

impl<'report> Lineages<'report> {
    /// The lineage of a file's source under one origin name, computed at most once.
    fn source(&mut self, name: &'report str, file: &'report FileResult) -> Lineage<'report> {
        let key = (from_ref(file).addr(), name);

        if let Some(known) = self.sources.get(&key) {
            return known.clone();
        }

        let computed = lineage(&[b"source", name.as_bytes(), file.language.as_bytes(), file.source.as_bytes()]);
        let _ = self.sources.insert(key, computed.clone());

        computed
    }

    /// The lineage of one verdict, encoded through the shared buffer.
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn verdict(&mut self, name: &str, mutant: &MutantResult) -> Lineage<'report> {
        self.scratch.clear();

        // An encoding that failed part way through has left bytes in the buffer that are not the
        // mutant, and hashing them would give a lineage nothing else would ever reproduce. Emptied
        // instead, which is the same input the owned-vector form hashed when it could not encode.
        if serde_json::to_writer(&mut self.scratch, mutant).is_err() {
            // #[gamma::skip(stmt.delete_call, reason = "The clear is in the error arm of serializing concrete derived mutant records to Vec JSON. That concrete encoding has no error path, so this arm is unreachable.", tag = "equivalent")]
            self.scratch.clear();
        }

        lineage(&[b"verdict", name.as_bytes(), &self.scratch])
    }
}

/// Selects one source generation per file before choosing verdicts.
///
/// A name-filtered report lacks presentations for the rest of its file. When an unfiltered source
/// exists, it wins even if an earlier generation supplied it; otherwise a newer filtered
/// source could make every unmatched historical verdict incompatible and erase it from the score.
fn sources<'report>(reports: &[&'report (String, Report)], lineages: &mut Lineages<'report>) -> HashMap<&'report str, Source<'report>> {
    let mut newest = HashMap::new();

    for (name, report) in reports.iter().copied() {
        for (path, file) in &report.files {
            let (started_at, origin, lineage) = source_provenance(name, report, path, file, lineages);
            let name_filtered = source_name_filtered(report, path);
            let candidate = Source {
                file,
                started_at,
                origin,
                lineage,
                name_filtered,
            };

            match newest.entry(path.as_str()) {
                Entry::Vacant(slot) => {
                    let _ = slot.insert(candidate);
                }
                Entry::Occupied(mut slot)
                    if (slot.get().name_filtered && !name_filtered)
                        || (slot.get().name_filtered == name_filtered
                            && rank(origin, started_at, &candidate.lineage)
                                > rank(slot.get().origin, slot.get().started_at, &slot.get().lineage)) =>
                {
                    let _ = slot.insert(candidate);
                }
                Entry::Occupied(_slot) => {}
            }
        }
    }

    newest
}

fn merged_tests(reports: &[&(String, Report)]) -> Option<usize> {
    reports
        .iter()
        .map(|(_, report)| report.config.as_ref()?.tests)
        .try_fold(None, |lowest, tests| {
            tests.map(|tests| Some(lowest.map_or(tests, |lowest: usize| lowest.min(tests))))
        })
        .flatten()
        .filter(|_| !reports.is_empty())
}

fn merged_not_built(files: &std::collections::BTreeMap<String, FileResult>) -> Option<usize> {
    let count = files
        .values()
        .flat_map(|file| &file.mutants)
        .filter(|mutant| is_not_built_status(&mutant.status, mutant.status_reason.as_deref()))
        .count();

    (count > 0).then_some(count)
}

fn merged_dropped_test_packages(reports: &[&(String, Report)]) -> Vec<String> {
    reports
        .iter()
        .filter_map(|(_, report)| report.config.as_ref())
        .flat_map(|config| config.dropped_test_packages.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Rebuilds a report document from the merged verdicts.
///
/// Source text is taken from an unfiltered input when available; otherwise the newest filtered
/// input supplies it. A file's source can differ between commits, so freshness accounting shows
/// how much to trust verdicts from other revisions. Equally recent inputs are ordered by [`rank`]
/// so the choice is independent of argument order.
fn rebuild(
    reports: &[&(String, Report)],
    sources: &HashMap<&str, Source<'_>>,
    sightings: &HashMap<&str, Sighting<'_>>,
    files: HashMap<&str, Vec<&Verdict<'_>>>,
) -> Option<Report> {
    let base = reports
        .iter()
        .max_by(|left, right| {
            rank(&left.0, started_at(&left.1), "").cmp(&rank(
                &right.0,
                started_at(&right.1),
                // #[gamma::skip(literal.str_to_xyzzy, reason = "Earlier rank fields still dominate. On an exact timestamp/name tie, changing only the right lineage from empty to xyzzy changes Equal to Less; max_by selects the same right-hand report in either case.", tag = "equivalent")]
                "",
            ))
        })
        .map(|(_, report)| report)?;

    let mut provenance = MergeProvenance::default();
    let mut newest = u64::MIN;

    let merged_files = files
        .into_iter()
        .filter_map(|(path, mutants)| {
            let source =
            // #[gamma::skip(try.propagate_to_unwrap, reason = "Private rebuild is called only by merge with the sources map covering every compatible file path. Its files map receives only Verdicts originating from those compatible file paths. Therefore sources.get(path) is always Some and panic_on_failure cannot observe a None.", tag = "equivalent")]
            sources.get(path)?;
            let _ = provenance.sources.insert(
                path.to_owned(),
                SourceProvenance {
                    started_at: source.started_at,
                    origin: source.origin.to_owned(),
                    lineage: source.lineage.to_string(),
                    name_filtered: source.name_filtered,
                },
            );
            newest = newest.max(source.started_at);

            let mut mutants: Vec<MutantResult> = mutants
                .into_iter()
                .filter_map(|verdict| rebuild_mutant(verdict, sightings, &mut provenance, &mut newest))
                .collect();

            mutants.sort_by(|left, right| (left.location.start.line, &left.id).cmp(&(right.location.start.line, &right.id)));

            Some((
                path.to_owned(),
                FileResult {
                    source: source.file.source.clone(),
                    language: source.file.language.clone(),
                    mutants,
                },
            ))
        })
        .collect();

    let not_built = merged_not_built(&merged_files);
    Some(Report {
        schema_version: base.schema_version.clone(),
        thresholds: base.thresholds,
        project_root: base.project_root.clone(),
        framework: base.framework.clone(),
        files: merged_files,
        config: Some(RunInfo {
            started_at: newest,
            mutant_id_version: Some(identity_version(base)),
            merged: true,
            population_complete: false,
            name_filtered: false,
            shard: None,
            tests: merged_tests(reports),
            not_built,
            dropped_test_packages: merged_dropped_test_packages(reports),
            merge_provenance: Some(provenance),
        }),
    })
}

fn rebuild_mutant(
    verdict: &Verdict<'_>,
    sightings: &HashMap<&str, Sighting<'_>>,
    provenance: &mut MergeProvenance,
    newest: &mut u64,
) -> Option<MutantResult> {
    let presentation =
    // #[gamma::skip(try.propagate_to_unwrap, reason = "Private rebuild receives files assembled in merge only after if verdict.presentation.is_none(){continue}. No mutation of presentation occurs between that check and rebuild, so the propagated Option is always Some and wrapping panic_on_failure is inert.", tag = "equivalent")]
    verdict.presentation?;
    *newest = (*newest).max(verdict.tested_at);

    // The winning verdict supplies the identity and outcome fields; the selected presentation
    // supplies the rendering ones. Cloning `verdict.mutant` wholesale and then overwriting four
    // of its fields from `presentation` cloned each of those fields twice — once into the
    // throwaway copy, once for real — so the fields are picked from their real source directly
    // instead.
    let mutant = MutantResult {
        id: verdict.mutant.id.clone(),
        mutator_name: presentation.mutator_name.clone(),
        location: presentation.location,
        status: verdict.mutant.status.clone(),
        replacement: presentation.replacement.clone(),
        description: presentation.description.clone(),
        status_reason: verdict.mutant.status_reason.clone(),
        duration: verdict.mutant.duration,
        killed_by: verdict.mutant.killed_by.clone(),
        timeout_recheck: verdict.mutant.timeout_recheck,
    };

    let _ = provenance.verdicts.insert(
        mutant.id.to_string(),
        VerdictProvenance {
            started_at: verdict.tested_at,
            origin: verdict.origin.to_owned(),
            lineage: verdict.lineage.to_string(),
            name_filtered: verdict.name_filtered,
        },
    );
    let sighting = sightings
        .get(mutant.id.as_str())
        .expect("every retained verdict was inserted alongside a source sighting");
    *newest = (*newest).max(sighting.started_at);
    let _ = provenance.sightings.insert(
        mutant.id.to_string(),
        SourceProvenance {
            started_at: sighting.started_at,
            origin: sighting.origin.to_owned(),
            lineage: sighting.lineage.to_string(),
            name_filtered: sighting.name_filtered,
        },
    );

    Some(mutant)
}
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #[test]
    fn weighted_rotation_mismatch_is_not_hidden_by_matching_physical_counts() {
        let weighted = |index, weights| {
            let mut input = report(Some((index, 2)), 1, Vec::new());
            input.config.as_mut().unwrap().shard.as_mut().unwrap().weights = weights;
            input
        };
        let inputs = vec![("a".into(), weighted(0, vec![3, 1])), ("b".into(), weighted(1, vec![1, 3]))];
        let forward = merge(&inputs, 1, None);
        let backward = merge(&inputs.into_iter().rev().collect::<Vec<_>>(), 1, None);
        assert_eq!(forward.inconsistent, ["b"]);
        assert_eq!(forward.inconsistent, backward.inconsistent);
        let equal = merge(
            &[("a".into(), weighted(0, vec![1, 1])), ("b".into(), weighted(1, Vec::new()))],
            1,
            None,
        );
        assert_eq!(equal.inconsistent, [] as [String; 0]);
        assert_eq!(equal.shards_seen.len(), 2);
    }

    use serde_json::{Value, from_str, from_value, to_value, to_vec};

    use super::*;
    use crate::elements::{Location, Position};
    use crate::fixtures;
    use crate::fixtures::{mutant_result_at as mutant, report_with as report};

    /// One day, in seconds.
    const DAY: u64 = 86_400;

    #[test]
    fn oct29_filtered_pending_sightings_protect_unfiltered_verdicts_from_loss() {
        let old = report_with_source(Some((0, 2)), 100, "old source\n", vec![mutant("site", 1, "Killed")]);
        let mut filtered = report_with_source(None, 200, "old source\n", vec![mutant("site", 1, "Pending")]);
        filtered.config.as_mut().unwrap().name_filtered = true;
        let current = report_with_source(Some((1, 2)), 300, "current source\n", vec![mutant("other", 1, "Survived")]);
        for inputs in [
            vec![
                ("old".into(), old.clone()),
                ("filtered".into(), filtered.clone()),
                ("current".into(), current.clone()),
            ],
            vec![("current".into(), current), ("filtered".into(), filtered), ("old".into(), old)],
        ] {
            let merged = merge(&inputs, 400, None);
            assert_eq!((merged.incompatible(), merged.unpresentable_filtered), (1, 1));
            assert!(merged.report.is_none(), "staging must not erase the latest filtered sighting");
        }
    }

    /// Holds provenance identities and sighting time fixed while varying verdict time and filter protection.
    fn staged_protection(verdict_filtered: bool, sighting_filtered: bool, tested_at: u64) -> Report {
        let mut staged = report_with_source(None, 200, "old source\n", vec![mutant("site", 1, "Killed")]);
        let config = staged.config.as_mut().unwrap();
        config.merged = true;
        config.population_complete = false;
        let mut provenance = MergeProvenance::default();
        provenance.sources.insert(
            "src/lib.rs".into(),
            SourceProvenance {
                started_at: 200,
                origin: "source".into(),
                lineage: "a".repeat(64),
                name_filtered: false,
            },
        );
        provenance.verdicts.insert(
            "site".into(),
            VerdictProvenance {
                started_at: tested_at,
                origin: "verdict".into(),
                lineage: "b".repeat(64),
                name_filtered: verdict_filtered,
            },
        );
        provenance.sightings.insert(
            "site".into(),
            SourceProvenance {
                started_at: 250,
                origin: "sighting".into(),
                lineage: "c".repeat(64),
                name_filtered: sighting_filtered,
            },
        );
        config.merge_provenance = Some(provenance);
        staged
    }

    #[test]
    fn oct29_equal_rank_sightings_keep_either_twins_filter_protection_independently_of_verdicts() {
        let protected = staged_protection(false, true, 100);
        let unprotected = staged_protection(false, false, 100);
        let current = report_with_source(Some((1, 2)), 300, "current source\n", vec![mutant("other", 1, "Survived")]);
        for twins in [[&protected, &unprotected], [&unprotected, &protected]] {
            let merged = merge(
                &[
                    ("first".into(), twins[0].clone()),
                    ("second".into(), twins[1].clone()),
                    ("current".into(), current.clone()),
                ],
                400,
                None,
            );
            assert_eq!((merged.incompatible(), merged.unpresentable_filtered), (1, 1));
            assert!(merged.report.is_none());
        }
    }

    #[test]
    fn oct29_only_equal_rank_verdict_twins_combine_their_filter_protection() {
        for (left_filtered, right_filtered, left_time, right_time, expected) in [
            (false, true, 100, 100, true),
            (true, false, 100, 100, true),
            (false, false, 100, 100, false),
            (true, false, 90, 100, false),
            (false, true, 100, 90, false),
        ] {
            let inputs = [
                ("left".into(), staged_protection(left_filtered, false, left_time)),
                ("right".into(), staged_protection(right_filtered, false, right_time)),
            ];
            let document = merge(&inputs, 400, None).report.unwrap();
            let wire = to_value(&document).unwrap();
            assert_eq!(
                wire["config"]["mergeProvenance"]["verdicts"]["site"]["nameFiltered"],
                if expected { Value::Bool(true) } else { Value::Null }
            );
            assert!(
                !document.config.as_ref().unwrap().name_filtered,
                "merged reports carry per-origin, not global, filter protection"
            );
        }
    }

    #[test]
    fn oct29_legacy_empty_sighting_lineage_inherits_the_source_generation_in_the_published_protocol() {
        let mut staged = staged_protection(false, true, 100);
        staged
            .config
            .as_mut()
            .unwrap()
            .merge_provenance
            .as_mut()
            .unwrap()
            .sightings
            .get_mut("site")
            .unwrap()
            .lineage
            .clear();
        let document = merge(&[("legacy-stage".into(), staged)], 400, None).report.unwrap();
        let provenance = document.config.as_ref().unwrap().merge_provenance.as_ref().unwrap();
        assert_eq!(provenance.sightings["site"].lineage, "a".repeat(64));
        assert!(provenance.sightings["site"].name_filtered);
        let wire = crate::elements::to_json(&document).unwrap();
        let decoded: Report = from_str(&wire).unwrap();
        let restaged = merge(&[("stage".into(), decoded)], 400, None).report.unwrap();
        let provenance = restaged.config.as_ref().unwrap().merge_provenance.as_ref().unwrap();
        assert_eq!(provenance.sightings["site"].lineage, "a".repeat(64));
    }

    #[test]
    fn oct29_two_filtered_sources_still_choose_the_newest_source_in_either_order() {
        let mut older = report_with_source(None, 100, "older source\n", vec![mutant("site", 1, "Killed")]);
        let mut newer = report_with_source(None, 200, "newer source\n", vec![mutant("site", 1, "Killed")]);
        older.config.as_mut().unwrap().name_filtered = true;
        newer.config.as_mut().unwrap().name_filtered = true;
        for reports in [
            [("older".into(), older.clone()), ("newer".into(), newer.clone())],
            [("newer".into(), newer.clone()), ("older".into(), older.clone())],
        ] {
            let merged = merge(&reports, 300, None);
            assert_eq!(merged.unpresentable_filtered, 0);
            let document = merged.report.unwrap();
            assert_eq!(document.files["src/lib.rs"].source, "newer source\n");
            let config = document.config.unwrap();
            assert!(!config.name_filtered);
            assert!(config.merge_provenance.unwrap().sources["src/lib.rs"].name_filtered);
        }
    }

    fn assert_schema_valid(report: &Report) {
        let report = to_value(report).expect("concrete report fixtures serialize");
        crate::elements::validate_schema(&report).expect("these report fixtures are accepted by the actual input schema");
    }

    #[test]
    fn survivor_cached_lineage_bytes_match_the_uncached_persistent_protocol() {
        let report = report(None, 17, vec![mutant("site", 1, "Killed")]);
        let file = &report.files["src/lib.rs"];
        let mut cached = Lineages::default();
        let source_identity = lineage(&[b"source", b"origin.json", file.language.as_bytes(), file.source.as_bytes()]);
        let owned_encoding = to_vec(&file.mutants[0]).expect("the concrete mutant serializes");
        let verdict_identity = lineage(&[b"verdict", b"origin.json", &owned_encoding]);
        assert_eq!(cached.source("origin.json", file), source_identity);
        assert_eq!(cached.verdict("origin.json", &file.mutants[0]), verdict_identity);
    }

    #[test]
    fn inline_and_borrowed_lineages_compare_by_the_persisted_text_not_the_storage_variant() {
        let computed = lineage(&[b"verdict", b"origin", b"payload"]);
        let text = computed.to_string();
        let borrowed = Lineage::Borrowed(&text);
        assert_eq!(computed, borrowed);
        assert_eq!(computed.cmp(&borrowed), Ordering::Equal);
        for opaque in ["", "not-a-hex-lineage", "zzzz"] {
            let held = Lineage::Borrowed(opaque);
            assert_eq!(computed.cmp(&held), text.as_str().cmp(opaque));
        }
    }

    #[test]
    fn survivor_legacy_empty_and_retained_opaque_provenance_lineages_have_distinct_preservation_rules() {
        for retained in [false, true] {
            let mut report = report(None, 17, vec![mutant("site", 1, "Killed")]);
            let source_lineage = if retained { "a".repeat(64) } else { String::new() };
            let verdict_lineage = if retained { "b".repeat(64) } else { String::new() };
            let mut provenance = MergeProvenance::default();
            let _source = provenance.sources.insert(
                "src/lib.rs".to_owned(),
                SourceProvenance {
                    started_at: 11,
                    origin: "original-source.json".to_owned(),
                    lineage: source_lineage.clone(),
                    name_filtered: false,
                },
            );
            let _verdict = provenance.verdicts.insert(
                "site".to_owned(),
                VerdictProvenance {
                    started_at: 13,
                    origin: "original-verdict.json".to_owned(),
                    lineage: verdict_lineage.clone(),
                    name_filtered: false,
                },
            );
            report.config.as_mut().expect("fixture run metadata exists").merge_provenance = Some(provenance);
            assert_schema_valid(&report);
            let file = &report.files["src/lib.rs"];
            let mut cached = Lineages::default();
            let expected_source = if retained {
                Lineage::Borrowed(&source_lineage)
            } else {
                cached.source("original-source.json", file)
            };
            let expected_verdict = if retained {
                Lineage::Borrowed(&verdict_lineage)
            } else {
                cached.verdict("original-verdict.json", &file.mutants[0])
            };
            assert_eq!(
                source_provenance("outer.json", &report, "src/lib.rs", file, &mut cached),
                (11, "original-source.json", expected_source)
            );
            assert_eq!(
                verdict_provenance("outer.json", &report, &file.mutants[0], false, &mut cached),
                (13, "original-verdict.json", expected_verdict, false)
            );
        }
    }

    #[test]
    fn survivor_winning_compatible_verdicts_keep_their_newer_presentation_generation_for_later_inputs() {
        let old = mutant("site", 1, "Killed");
        let new = mutant("site", 2, "Survived");
        let mut held = HashMap::default();
        for (result, generation) in [(&old, 1), (&new, 2), (&old, 1)] {
            retain(
                &mut held,
                Candidate {
                    mutant: result,
                    path: "src/lib.rs",
                    tested_at: generation,
                    origin: "run.json",
                    lineage: lineage(&[&generation.to_le_bytes()]),
                    compatible: true,
                    name_filtered: false,
                    source_rank: (generation, "run.json", lineage(&[&generation.to_le_bytes()])),
                },
            );
        }
        let retained = &held["site"];
        assert_eq!(retained.mutant.status, "Survived");
        assert_eq!(
            retained
                .presentation
                .expect("the winning compatible presentation must remain")
                .location
                .start
                .line,
            2
        );
        assert_eq!(
            retained.presentation_rank.as_ref().expect("its generation must remain tracked").0,
            2
        );
    }

    #[test]
    fn survivor_language_mismatch_is_not_compatible_even_when_the_source_bytes_match() {
        let old = report(Some((0, 2)), 10, vec![mutant("site", 1, "Killed")]);
        let mut current = report(Some((1, 2)), 20, Vec::new());
        current.files.get_mut("src/lib.rs").expect("fixture source exists").language = "typescript".to_owned();
        assert_schema_valid(&old);
        assert_schema_valid(&current);
        let result = merge(&[("old.json".to_owned(), old), ("current.json".to_owned(), current)], 20, None);
        assert_eq!(result.incompatible(), 1);
        assert_eq!((result.valid, result.detected), (0, 0));
        assert!(result.report.expect("an empty merged report still exists").files.is_empty());
    }

    #[test]
    fn survivor_flaky_diagnostics_are_sorted_independently_of_mutant_hash_iteration_order() {
        let results = [7, 2, 5, 0, 6, 1, 4, 3]
            .into_iter()
            .map(|index| {
                let mut result = mutant(&format!("case{index:02}"), 1, "Ignored");
                result.status_reason = Some("flaky: unresolved baseline".to_owned());
                result
            })
            .collect();
        let merged = merge(&[("run.json".to_owned(), report(None, 10, results))], 10, None);
        let expected: Vec<_> = (0..8)
            .map(|index| format!("case{index:02} in src/lib.rs: flaky: unresolved baseline"))
            .collect();
        assert_eq!(merged.flaky, expected);
    }

    #[test]
    fn survivor_equal_named_population_ranks_keep_the_first_population_but_the_last_base_document() {
        let mut first = report(None, 10, vec![mutant("first", 1, "Killed")]);
        let mut last = report(None, 10, vec![mutant("last", 1, "Survived")]);
        first.framework.version = "first-version".to_owned();
        last.framework.version = "last-version".to_owned();
        let merged = merge(&[("same.json".to_owned(), first), ("same.json".to_owned(), last)], 10, None);
        assert_eq!((merged.valid, merged.detected), (1, 1));
        let document = merged.report.expect("the retained first population can be rendered");
        assert_eq!(document.framework.version, "last-version");
        assert_eq!(document.files["src/lib.rs"].mutants[0].id, "first");
    }

    #[test]
    fn survivor_equal_retained_verdict_generations_do_not_replace_the_first_accepted_outcome() {
        let mut first = report(Some((0, 2)), 10, vec![mutant("site", 1, "Killed")]);
        let mut second = report(Some((1, 2)), 10, vec![mutant("site", 1, "Survived")]);
        for document in [&mut first, &mut second] {
            let mut provenance = MergeProvenance::default();
            let _previous = provenance.verdicts.insert(
                "site".to_owned(),
                VerdictProvenance {
                    started_at: 7,
                    origin: "retained.json".to_owned(),
                    lineage: "a".repeat(64),
                    name_filtered: false,
                },
            );
            document.config.as_mut().expect("fixture run metadata exists").merge_provenance = Some(provenance);
            assert_schema_valid(document);
        }
        let merged = merge(&[("first.json".to_owned(), first), ("second.json".to_owned(), second)], 10, None);
        assert_eq!((merged.valid, merged.detected), (1, 1));
        assert_eq!(
            merged.report.expect("a merged document exists").files["src/lib.rs"].mutants[0].status,
            "Killed"
        );
    }

    #[test]
    fn survivor_equal_source_generations_do_not_replace_the_first_compatible_presentation() {
        let mut first_mutant = mutant("site", 1, "Killed");
        first_mutant.description = Some("first producer's presentation".to_owned());
        let mut second_mutant = mutant("site", 1, "Survived");
        second_mutant.description = Some("second producer's presentation".to_owned());
        let first = report(Some((0, 2)), 10, vec![first_mutant]);
        let second = report(Some((1, 2)), 20, vec![second_mutant]);
        assert_schema_valid(&first);
        assert_schema_valid(&second);
        let merged = merge(&[("first.json".to_owned(), first), ("second.json".to_owned(), second)], 20, None);
        let document = merged.report.expect("the compatible source can be rendered");
        let retained = &document.files["src/lib.rs"].mutants[0];
        assert_eq!(retained.status, "Survived", "the later verdict still wins");
        assert_eq!(retained.description.as_deref(), Some("first producer's presentation"));
    }

    #[test]
    fn survivor_maximum_schema_timestamp_is_ordered_without_incrementing_and_overflowing() {
        let old = report(None, u64::MAX - 1, vec![mutant("site", 1, "Killed")]);
        let current = report(None, u64::MAX, vec![mutant("site", 1, "Survived")]);
        assert_schema_valid(&current);
        let merged = merge(
            &[("old.json".to_owned(), old), ("current.json".to_owned(), current)],
            u64::MAX,
            None,
        );
        assert_eq!((merged.valid, merged.detected), (1, 0));
        let document = merged.report.expect("the newer accepted timestamp can be merged");
        assert_eq!(document.files["src/lib.rs"].mutants[0].status, "Survived");
        assert_eq!(document.config.expect("merged provenance is present").started_at, u64::MAX);
    }

    #[test]
    fn survivor_cached_lineages_preserve_repeated_sources_and_reset_between_distinct_verdicts() {
        let report = report(None, 17, vec![mutant("a", 1, "Killed"), mutant("b", 2, "Survived")]);
        let file = &report.files["src/lib.rs"];
        let mut cached = Lineages::default();
        let first = cached.source("first", file);
        assert_eq!(first.len(), 64);
        assert_eq!(cached.source("first", file), first);
        assert_ne!(cached.source("second", file), first);
        let a = cached.verdict("first", &file.mutants[0]);
        let b = cached.verdict("first", &file.mutants[1]);
        assert_ne!(a, b);
        assert_eq!(cached.verdict("first", &file.mutants[0]), a);
        assert_eq!(cached.verdict("first", &file.mutants[1]), b);
        assert_eq!(Lineages::default().verdict("first", &file.mutants[1]), b);
    }

    #[test]
    fn recovered_lineage_scratch_contains_only_the_current_verdict_serialization() {
        let report = report(None, 17, vec![mutant("long-first-id", 1, "Killed"), mutant("b", 2, "Survived")]);
        let file = &report.files["src/lib.rs"];
        let mut lineages = Lineages::default();
        for index in [0, 1, 0, 1] {
            let mutant = &file.mutants[index];
            let expected = to_vec(mutant).unwrap();
            let actual = lineages.verdict("origin", mutant);
            assert_eq!(lineages.scratch, expected);
            assert_eq!(actual, lineage(&[b"verdict", b"origin", &expected]));
        }
    }

    #[test]
    fn recovered_source_generation_must_remain_strictly_newer_than_the_old_population() {
        let old = report_with_source(None, 1, "fn old() {}\n", vec![mutant("old", 1, "Killed")]);
        let mut newer = report_with_source(None, 2, "fn new() {}\n", vec![mutant("new", 1, "Survived")]);
        newer.config.as_mut().unwrap().population_complete = false;
        let merged = merge(&[("z-old".to_owned(), old), ("a-new".to_owned(), newer)], 2, None);
        assert_eq!((merged.withdrawn, merged.valid, merged.incompatible()), (0, 1, 1));
        let report = merged.report.unwrap();
        assert_eq!(report.files["src/lib.rs"].source, "fn new() {}\n");
        assert_eq!(report.files["src/lib.rs"].mutants[0].id, "new");
    }

    #[test]
    fn recovered_equal_opaque_source_ranks_keep_the_first_selected_bytes() {
        let mut first = report_with_source(None, 3, "fn first() {}\n", Vec::new());
        let mut second = report_with_source(None, 3, "fn second() {}\n", Vec::new());
        for report in [&mut first, &mut second] {
            let mut provenance = MergeProvenance::default();
            provenance.sources.insert(
                "src/lib.rs".to_owned(),
                SourceProvenance {
                    started_at: 1,
                    origin: "same".to_owned(),
                    lineage: "a".repeat(64),
                    name_filtered: false,
                },
            );
            report.config.as_mut().unwrap().merge_provenance = Some(provenance);
        }
        let inputs = [("first".to_owned(), first), ("second".to_owned(), second)];
        let references = inputs.iter().collect::<Vec<_>>();
        let selected = sources(&references, &mut Lineages::default());
        assert_eq!(selected["src/lib.rs"].file.source, "fn first() {}\n");
    }

    #[test]
    fn recovered_inconsistent_names_sort_and_not_built_reasons_require_ignored_status() {
        let merged = merge(
            &[
                ("z".to_owned(), report(Some((0, 2)), 1, Vec::new())),
                ("a".to_owned(), report(Some((0, 3)), 1, Vec::new())),
                ("widest".to_owned(), report(Some((0, 4)), 1, Vec::new())),
            ],
            1,
            None,
        );
        assert_eq!(merged.inconsistent, ["a", "z"]);
        for status in ["Killed", "Survived", "Pending", "Ignored"] {
            let mut entry = mutant("site", 1, status);
            entry.status_reason = Some("not built: scripted".to_owned());
            let report = report(None, 1, vec![entry]);
            assert_eq!(merged_not_built(&report.files), (status == "Ignored").then_some(1));
        }
    }

    #[test]
    fn retained_statuses_classify_ungradeable_evidence_and_vacuous_gate_success() {
        for (status, reason, ungradeable, vacuous) in [
            ("CompileError", None, 0, true),
            ("Ignored", None, 0, true),
            ("Ignored", Some("not built: script"), 1, false),
            ("RuntimeError", None, 1, false),
            ("Undefined", None, 1, false),
            ("Ignored", Some("flaky: script"), 0, false),
            ("Pending", None, 0, false),
        ] {
            let mut entry = mutant("site", 1, status);
            entry.status_reason = reason.map(str::to_owned);
            let merged = merge(&[("input".into(), report(None, 1, vec![entry]))], 1, None);
            assert_eq!(merged.ungradeable, ungradeable, "{status} {reason:?}");
            assert_eq!(merged.has_vacuous_gate_population(), vacuous, "{status} {reason:?}");
        }

        let merged = merge(&[("input".into(), report(None, 1, Vec::new()))], 1, None);
        assert_eq!(merged.ungradeable, 0);
        assert!(merged.has_vacuous_gate_population());
    }

    #[test]
    fn survivor_missing_config_retains_unknown_metadata_and_merge_selects_the_newest_base_document() {
        let mut unknown = report(None, 0, vec![mutant("a", 1, "Killed")]);
        unknown.config = None;
        let merged = merge(&[("unknown".to_owned(), unknown)], 10, None);
        assert_eq!((merged.valid, merged.detected), (1, 1));
        assert_eq!(merged.shard_count, None);
        let config = merged.report.unwrap().config.unwrap();
        assert_eq!(config.tests, None);
        assert_eq!(config.not_built, None);
        assert_eq!(config.started_at, 0);
        let mut old = report(None, 0, vec![mutant("a", 1, "Killed")]);
        let mut new = report(None, 1, vec![mutant("a", 1, "Killed")]);
        old.framework.version = "old".into();
        new.framework.version = "new".into();
        let mut reports = [("z-old".into(), old), ("a-new".into(), new)];
        for _ in 0..2 {
            assert_eq!(merge(&reports, 2, None).report.unwrap().framework.version, "new");
            reports.reverse();
        }
    }

    #[test]
    fn survivor_presentation_retention_does_not_regress_on_older_or_incompatible_candidates() {
        let first = mutant("id", 1, "Killed");
        let later = mutant("id", 8, "Survived");
        let incompatible = mutant("id", 19, "Timeout");
        let mut latest = HashMap::new();
        for (mutant, path, tested_at, compatible, source_at) in [
            (&first, "first.rs", 5, true, 5),
            (&later, "later.rs", 4, true, 8),
            (&first, "first.rs", 3, true, 5),
            (&incompatible, "incompatible.rs", 9, false, 19),
        ] {
            retain(
                &mut latest,
                Candidate {
                    mutant,
                    path,
                    tested_at,
                    origin: "origin",
                    lineage: "verdict".into(),
                    compatible,
                    name_filtered: false,
                    source_rank: (source_at, "origin", "source".into()),
                },
            );
        }
        let held = &latest["id"];
        assert_eq!(held.mutant.status, "Timeout");
        assert_eq!(held.tested_at, 9);
        assert_eq!(held.file, "later.rs");
        assert_eq!(held.presentation.unwrap().location.start.line, 8);
        assert_eq!(held.presentation_rank.as_ref().unwrap().0, 8);
    }

    #[test]
    fn an_equal_rank_population_is_authoritative_for_withdrawals() {
        let rank = (100, "report", "lineage");

        assert!(population_is_authoritative(rank, rank));
    }

    /// Like [`report`], but with a chosen source text, so a test can tell which input a merged
    /// file's source was drawn from.
    fn report_with_source(shard: Option<(u32, u32)>, started_at: u64, source: &str, mutants: Vec<MutantResult>) -> Report {
        let mut built = fixtures::report_with(shard, started_at, mutants);

        built
            .files
            .get_mut("src/lib.rs")
            .expect("the fixture always seeds this file")
            .source = source.to_owned();

        built
    }

    /// The pretty-printed merged document, which reversing the inputs must reproduce byte for byte.
    fn rendered(merged: &Merged) -> String {
        let document = merged.report.as_ref().expect("a merge of real reports produces a document");

        crate::elements::to_json(document).expect("the merged document serializes")
    }

    #[test]
    fn shards_union_into_one_population() {
        let merged = merge(
            &[
                ("a".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("b".to_owned(), report(Some((1, 2)), 200, vec![mutant("bbb", 2, "Survived")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.valid, 2);
        assert_eq!(merged.detected, 1);
        assert!((merged.score() - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn flaky_gate_diagnostics_encode_report_control_characters() {
        let mut flaky = mutant("evil\r\u{1b}[2Kid", 1, "Ignored");
        flaky.status_reason = Some("flaky: test\n\u{1b}]8;;https://example.invalid\u{7}link\u{1b}]8;;\u{7}".to_owned());
        let mut report = report(None, 100, vec![flaky]);
        let file = report.files.remove("src/lib.rs").expect("the fixture seeds its source file");
        let _previous = report.files.insert("src/\u{1b}[2Kfile.rs".to_owned(), file);

        let merged = merge(&[("input".to_owned(), report)], 100, None);

        assert_eq!(merged.flaky.len(), 1);
        assert!(!merged.flaky[0].contains('\r'));
        assert!(!merged.flaky[0].contains('\n'));
        assert!(!merged.flaky[0].contains('\u{1b}'));
        assert!(merged.flaky[0].contains(r"evil\r\e[2Kid"), "{}", merged.flaky[0]);
        assert!(merged.flaky[0].contains(r"src/\e[2Kfile.rs"), "{}", merged.flaky[0]);
        assert!(merged.flaky[0].contains(r"test\n\e]8;;"), "{}", merged.flaky[0]);
    }

    #[test]
    fn explicitly_mixed_identity_schemes_are_isolated_instead_of_unioning_their_ids() {
        let mut legacy = report(Some((0, 2)), 100, vec![mutant("legacy-id", 1, "Survived")]);
        legacy.config.as_mut().expect("config").mutant_id_version = Some(6);
        let current = report(Some((1, 2)), 200, vec![mutant("current-id", 1, "Killed")]);

        let merged = merge(&[("legacy".to_owned(), legacy), ("current".to_owned(), current)], 300, None);

        assert_eq!(merged.identity_incompatible, ["legacy"]);
        assert_eq!(merged.valid, 1);
        assert_eq!(merged.detected, 1);
        assert_eq!(
            merged
                .report
                .as_ref()
                .and_then(|report| report.config.as_ref())
                .and_then(|config| config.mutant_id_version),
            Some(MUTANT_ID_VERSION)
        );
    }

    #[test]
    fn review_unstamped_reports_do_not_share_current_identities() {
        let mut unstamped = report(Some((0, 2)), 100, vec![mutant("unstamped-id", 1, "Survived")]);
        unstamped.config.as_mut().expect("config").mutant_id_version = None;
        let current = report(Some((1, 2)), 200, vec![mutant("current-id", 1, "Killed")]);

        let merged = merge(&[("unstamped".to_owned(), unstamped), ("current".to_owned(), current)], 300, None);

        assert_eq!(merged.identity_incompatible, ["unstamped"]);
        assert_eq!(merged.valid, 1);
        assert_eq!(merged.detected, 1);
    }

    #[test]
    fn review_unstamped_reports_keep_the_historical_identity_version() {
        let unstamped = fixtures::report();

        assert_eq!(identity_version(&unstamped), 5);
    }

    #[test]
    fn review_unstamped_and_explicit_scheme_five_reports_still_merge() {
        let mut unstamped = report(Some((0, 2)), 100, vec![mutant("old", 1, "Survived")]);
        unstamped.config.as_mut().expect("config").mutant_id_version = None;
        let mut stamped = report(Some((1, 2)), 200, vec![mutant("new", 2, "Killed")]);
        stamped.config.as_mut().expect("config").mutant_id_version = Some(5);
        let merged = merge(&[("unstamped".into(), unstamped), ("stamped".into(), stamped)], 300, None);

        assert_eq!(merged.identity_incompatible.len(), 0);
        assert_eq!(merged.valid, 2);
        assert_eq!(merged.detected, 1);
        assert_eq!(identity_version(merged.report.as_ref().unwrap()), 5);
    }

    #[test]
    fn reports_without_run_metadata_are_not_name_filtered() {
        assert!(!source_name_filtered(&fixtures::report(), "src/lib.rs"));
    }

    #[test]
    fn incompatible_input_names_are_reported_in_stable_order() {
        let legacy = |id: &str| {
            let mut report = report(None, 100, vec![mutant(id, 1, "Survived")]);
            report.config.as_mut().expect("config").mutant_id_version = Some(MUTANT_ID_VERSION - 1);
            report
        };
        let current = report(None, 200, vec![mutant("current", 1, "Killed")]);

        let merged = merge(
            &[
                ("zeta".to_owned(), legacy("zeta")),
                ("current".to_owned(), current),
                ("alpha".to_owned(), legacy("alpha")),
            ],
            300,
            None,
        );

        assert_eq!(merged.identity_incompatible, ["alpha", "zeta"]);
    }

    #[test]
    fn the_most_recent_verdict_wins() {
        // The whole point of merging a rotation: last night's answer for a mutant is superseded by
        // tonight's, not averaged with it.
        let merged = merge(
            &[
                ("old".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Survived")])),
                ("new".to_owned(), report(Some((0, 2)), 200, vec![mutant("aaa", 1, "Killed")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.valid, 1);
        assert_eq!(merged.detected, 1);
    }

    #[test]
    fn an_older_report_never_overwrites_a_newer_one() {
        // Argument order is whatever the shell's glob produced, so it must not decide the answer.
        let merged = merge(
            &[
                ("new".to_owned(), report(Some((0, 2)), 200, vec![mutant("aaa", 1, "Killed")])),
                ("old".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Survived")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.detected, 1);
    }

    #[test]
    fn the_source_text_comes_from_the_newest_report_not_the_last_argument() {
        // A glob orders by filename, which has nothing to do with when a run happened. Taking the
        // last one would render fresh verdicts over source from an older commit.
        let mut newer = report(Some((0, 2)), 200, vec![mutant("aaa", 1, "Killed")]);

        newer
            .files
            .get_mut("src/lib.rs")
            .expect("the fixture always seeds this file")
            .source = "fn f() { todo!() }\n".to_owned();

        let merged = merge(
            &[
                ("a-new".to_owned(), newer),
                ("z-old".to_owned(), report(Some((1, 2)), 100, vec![mutant("bbb", 2, "Survived")])),
            ],
            300,
            None,
        );

        let document = merged.report.expect("a merge of two reports produces a document");
        let file = document.files.get("src/lib.rs").expect("the merged file survives");

        assert_eq!(file.source, "fn f() { todo!() }\n");
    }

    #[test]
    fn an_informative_verdict_outranks_a_newer_pending_in_either_order() {
        let older = || {
            let mut old = mutant("aaa", 2, "Killed");
            old.mutator_name = "relational.lt_to_le".into();
            old.replacement = Some("<=".into());
            old.description = Some("changed the old comparison".to_owned());
            old.status_reason = Some("tests::old".to_owned());
            old.duration = Some(17.0);
            old.killed_by = Some(vec!["tests::old".to_owned()]);

            report_with_source(None, 100, "fn old() {}\nfn target() { old < value }\n", vec![old])
        };
        let newer = || {
            let mut current = mutant("aaa", 4, "Pending");
            current.mutator_name = "relational.eq_to_ne".into();
            current.replacement = Some("!=".into());
            current.description = Some("changed the current comparison".to_owned());

            report_with_source(
                None,
                200,
                "fn added() {}\nfn also_added() {}\nfn another() {}\nfn target() { current == value }\n",
                vec![current],
            )
        };

        let forward = merge(&[("older".to_owned(), older()), ("newer".to_owned(), newer())], 300, None);
        let reversed = merge(&[("newer".to_owned(), newer()), ("older".to_owned(), older())], 300, None);

        assert_eq!(forward.detected, 1, "the older Killed must outrank the newer Pending");
        assert_eq!(forward.never_tested, 0, "the earned verdict is not counted as never run");
        assert_eq!(
            rendered(&forward),
            rendered(&reversed),
            "reversing the inputs changed the merged document"
        );

        let document = forward.report.expect("a document");
        let file = document.files.get("src/lib.rs").expect("the merged file survives");

        assert_eq!(file.mutants.len(), 1);
        let mutant = &file.mutants[0];

        assert_eq!(mutant.status, "Killed", "the informative verdict is the one rendered");
        assert_eq!(mutant.status_reason.as_deref(), Some("tests::old"));
        assert_eq!(mutant.duration, Some(17.0));
        assert_eq!(mutant.killed_by.as_deref(), Some(&["tests::old".to_owned()][..]));

        assert_eq!(mutant.location.start.line, 4);
        assert_eq!(mutant.location.end.line, 4);
        assert_eq!(mutant.mutator_name, "relational.eq_to_ne");
        assert_eq!(mutant.replacement.as_deref(), Some("!="));
        assert_eq!(mutant.description.as_deref(), Some("changed the current comparison"));
        assert_eq!(
            file.source, "fn added() {}\nfn also_added() {}\nfn another() {}\nfn target() { current == value }\n",
            "the presentation span and source must come from the same newer listing"
        );
    }

    #[test]
    fn an_equal_timestamp_conflict_resolves_the_same_way_in_either_order() {
        // Two full runs collide on the same one-second timestamp and disagree: different source, a
        // shared mutant with opposite verdicts, and a mutant unique to each. The old fold settled
        // the population by first-wins and the source by last-wins, so reversing the inputs changed
        // the score and rendered one report's mutants over the other report's source. One stable
        // tie-break now decides population, verdict, base, and source together, so the winning
        // report supplies all of them and the two orders agree byte for byte.
        let left = || {
            report_with_source(
                None,
                100,
                "fn left() {}\n",
                vec![mutant("shared", 1, "Killed"), mutant("only_left", 2, "Survived")],
            )
        };
        let right = || {
            report_with_source(
                None,
                100,
                "fn right() {}\n",
                vec![mutant("shared", 1, "Survived"), mutant("only_right", 3, "Killed")],
            )
        };

        let forward = merge(&[("left.json".to_owned(), left()), ("right.json".to_owned(), right())], 300, None);
        let reversed = merge(&[("right.json".to_owned(), right()), ("left.json".to_owned(), left())], 300, None);

        assert_eq!(
            rendered(&forward),
            rendered(&reversed),
            "an equal-timestamp tie must not depend on input order"
        );
        assert_eq!(forward.withdrawn, 1, "the losing report's unique mutant left the denominator");

        let document = forward.report.expect("a document");
        let file = document.files.get("src/lib.rs").expect("the merged file survives");
        let ids: Vec<&str> = file.mutants.iter().map(|found| found.id.as_str()).collect();

        // `right.json` is the greater name at an equal timestamp, so it wins the tie everywhere:
        // its population, its source, and its verdict for the shared mutant. Nothing from
        // `left.json` is rendered over `right.json`'s source.
        assert_eq!(
            file.source, "fn right() {}\n",
            "the source is drawn from the same report the population is"
        );
        assert_eq!(ids, vec!["shared", "only_right"], "only the winning report's population survives");

        let shared = file
            .mutants
            .iter()
            .find(|found| found.id == "shared")
            .expect("the shared mutant survives");

        assert_eq!(
            shared.status, "Survived",
            "the winning report's verdict for the shared mutant is the one kept"
        );
    }

    #[test]
    fn a_verdict_older_than_the_window_is_stale_but_still_counted() {
        // Dropping it would silently shrink the denominator, which raises the score by forgetting.
        let merged = merge(
            &[("a".to_owned(), report(Some((0, 2)), 0, vec![mutant("aaa", 1, "Survived")]))],
            40 * DAY,
            Some(30 * DAY),
        );

        assert_eq!(merged.stale, 1);
        assert_eq!(merged.fresh, 0);
        assert_eq!(merged.valid, 1);
    }

    #[test]
    fn a_verdict_exactly_on_the_freshness_boundary_is_still_fresh() {
        let merged = merge(
            &[("a".to_owned(), report(None, 100, vec![mutant("aaa", 1, "Survived")]))],
            200,
            Some(100),
        );

        assert_eq!(merged.fresh, 1);
        assert_eq!(merged.stale, 0);
    }

    #[test]
    fn a_never_run_mutant_is_counted_separately_and_never_as_killed() {
        // Counting untested code as passing is how a mutation score becomes a decoration.
        let merged = merge(
            &[(
                "a".to_owned(),
                report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed"), mutant("bbb", 2, "Pending")]),
            )],
            200,
            None,
        );

        assert_eq!(merged.never_tested, 1);
        assert_eq!(merged.valid, 1, "a never-run mutant must stay out of the denominator");
        assert!((merged.score() - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn unviable_and_suppressed_mutants_stay_out_of_the_denominator() {
        let merged = merge(
            &[(
                "a".to_owned(),
                report(
                    Some((0, 2)),
                    100,
                    vec![
                        mutant("aaa", 1, "Killed"),
                        mutant("bbb", 2, "CompileError"),
                        mutant("ccc", 3, "Ignored"),
                    ],
                ),
            )],
            200,
            None,
        );

        assert_eq!(merged.valid, 1);
    }

    #[test]
    fn a_timeout_counts_as_undetected() {
        let merged = merge(
            &[("a".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Timeout")]))],
            200,
            None,
        );

        assert_eq!(merged.detected, 0);
        assert_eq!(merged.valid, 1);
    }

    #[test]
    fn a_disagreeing_shard_count_is_reported_rather_than_reconciled() {
        // Two runs at different counts partitioned the population differently, so "shards seen" no
        // longer means what it says, and silently picking one would make the coverage number a lie.
        let merged = merge(
            &[
                ("a".to_owned(), report(Some((0, 4)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("b".to_owned(), report(Some((1, 8)), 200, vec![mutant("bbb", 2, "Killed")])),
            ],
            300,
            None,
        );

        // The rotation is measured against the widest count any input claimed, so every index seen
        // is inside it; the input that partitioned the population differently is named.
        assert_eq!(merged.shard_count, Some(8));
        assert_eq!(merged.inconsistent, vec!["a".to_owned()]);
    }

    /// The rotation a merge reports is a property of the inputs, not of the order they were named.
    ///
    /// Every other choice in this file routes through `rank` so that a shell glob listing the same
    /// reports differently cannot change the answer; the shard count was the one that consulted
    /// argument order, and it decides both figures a team uses to judge whether the merged score
    /// covers the codebase.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn the_rotation_is_the_same_whichever_order_the_inputs_arrive_in() {
        let inputs = || {
            [
                ("a".to_owned(), report(Some((0, 4)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("b".to_owned(), report(Some((1, 8)), 200, vec![mutant("bbb", 2, "Killed")])),
            ]
        };

        let forward = merge(&inputs(), 300, None);
        let mut reversed_inputs = inputs();

        reversed_inputs.reverse();

        let reversed = merge(&reversed_inputs, 300, None);

        assert_eq!(forward.shard_count, reversed.shard_count);
        assert_eq!(forward.missing_shards(), reversed.missing_shards());
        assert_eq!(forward.inconsistent, reversed.inconsistent);
        assert!(
            (forward.coverage() - reversed.coverage()).abs() < f64::EPSILON,
            "{} against {}",
            forward.coverage(),
            reversed.coverage()
        );
    }

    /// Whatever the inputs claim, the rotation cannot be more than fully covered.
    ///
    /// Coverage is what a team reads to decide whether a merged score can be trusted, and a figure
    /// above 100% is a figure that has lost its relationship with the shards it counts.
    #[test]
    fn rotation_coverage_never_exceeds_the_whole_rotation() {
        let merged = merge(
            &[
                ("a".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("b".to_owned(), report(Some((1, 2)), 200, vec![mutant("bbb", 2, "Killed")])),
                ("c".to_owned(), report(Some((7, 8)), 300, vec![mutant("ccc", 3, "Killed")])),
            ],
            400,
            None,
        );

        assert!(merged.coverage() <= 100.0, "{}% of the rotation", merged.coverage());
    }

    /// A withdrawal is one mutant, however many inputs still name it.
    ///
    /// Every other figure on `Merged` counts distinct ids, and this one counted sightings: a
    /// nightly rotation holding three withdrawn ids in ten reports read as thirty withdrawals,
    /// which defeats the only judgement the figure exists to support — whether the inputs span
    /// commits further apart than the reader thinks.
    #[test]
    fn a_withdrawn_mutant_is_counted_once_however_many_inputs_named_it() {
        let stale = |name: &str, at: u64| {
            (
                name.to_owned(),
                report(
                    None,
                    at,
                    vec![
                        mutant("gone-1", 1, "Survived"),
                        mutant("gone-2", 2, "Survived"),
                        mutant("here", 3, "Killed"),
                    ],
                ),
            )
        };

        let merged = merge(
            &[
                stale("a", 100),
                stale("b", 200),
                stale("c", 300),
                ("current".to_owned(), report(None, 400, vec![mutant("here", 3, "Killed")])),
            ],
            500,
            None,
        );

        assert_eq!(merged.withdrawn, 2, "two ids were withdrawn, not six sightings of them");
        assert_eq!(merged.valid, 1);
    }

    /// A status the schema does not define never reaches the denominator.
    ///
    /// `merge` is the one command that reads documents it did not write, so a corrupt or misspelled
    /// status is a real input. Counting it as an undetected mutant charged the score for a word
    /// nothing can interpret; `RuntimeError` did the same while being a status the schema defines
    /// and explicitly keeps out of the denominator, so a single one made the printed score and the
    /// score the viewer computes from the merged document disagree.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_status_the_score_cannot_interpret_stays_out_of_the_fraction() {
        for status in ["RuntimeError", "Kiled"] {
            let merged = merge(
                &[(
                    "a".to_owned(),
                    report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed"), mutant("bbb", 2, status)]),
                )],
                200,
                None,
            );

            assert_eq!(merged.valid, 1, "`{status}` must not be in the denominator");
            assert_eq!(merged.detected, 1);
            assert!(
                (merged.score() - 100.0).abs() < f64::EPSILON,
                "`{status}` scored {}%",
                merged.score()
            );
        }
    }

    #[test]
    fn the_merged_document_holds_every_mutant_in_line_order() {
        let merged = merge(
            &[
                ("a".to_owned(), report(Some((0, 2)), 100, vec![mutant("bbb", 9, "Killed")])),
                ("b".to_owned(), report(Some((1, 2)), 200, vec![mutant("aaa", 2, "Survived")])),
            ],
            300,
            None,
        );

        let report = merged.report.expect("a merge of two reports produces one");
        let mutants = &report.files["src/lib.rs"].mutants;

        assert_eq!(mutants.len(), 2);
        assert_eq!(mutants[0].location.start.line, 2);
        assert_eq!(mutants[1].location.start.line, 9);
    }

    #[test]
    fn merging_nothing_prints_a_perfect_score_but_has_nothing_to_grade() {
        let merged = merge(&[], 0, None);

        assert!(merged.report.is_none());
        assert_eq!(merged.valid, 0);

        // The printable score agrees with the `run` side that nothing scores 100%, but the gradeable
        // score is `None`, so no `--min-score` threshold can be passed by a merge that scored nothing.
        assert!((merged.score() - 100.0).abs() < f64::EPSILON);
        assert_eq!(merged.scored(), None);
    }

    #[test]
    fn a_merged_document_round_trips_through_json() {
        // `merge` reads what `run` wrote, so the two halves have to agree about the format. This is
        // the only test that exercises both directions.
        let merged = merge(
            &[("a".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")]))],
            200,
            None,
        );

        let text = crate::elements::to_json(&merged.report.expect("a report")).expect("serializes");
        let parsed: Report = from_str(&text).expect("the document must read back");

        assert_eq!(parsed.files["src/lib.rs"].mutants[0].id, "aaa");
        let config = parsed.config.expect("merge info survives");
        assert_eq!(config.started_at, 100);
        assert!(config.merged);
        assert!(config.shard.is_none());
        assert_eq!(
            config
                .merge_provenance
                .as_ref()
                .and_then(|provenance| provenance.verdicts.get("aaa"))
                .map(|provenance| provenance.started_at),
            Some(100)
        );
    }

    #[test]
    fn repeated_merges_keep_each_verdicts_original_freshness() {
        let first = || report(Some((0, 3)), 100, vec![mutant("old", 1, "Killed")]);
        let newest = || report(Some((1, 3)), 300, vec![mutant("new", 2, "Killed")]);
        let middle = || report(Some((2, 3)), 200, vec![mutant("old", 1, "Survived")]);

        let direct = merge(
            &[
                ("first".to_owned(), first()),
                ("newest".to_owned(), newest()),
                ("middle".to_owned(), middle()),
            ],
            400,
            None,
        );
        let staged_input = merge(&[("first".to_owned(), first()), ("newest".to_owned(), newest())], 400, None)
            .report
            .expect("the first stage writes a report");
        let staged = merge(&[("stage".to_owned(), staged_input), ("middle".to_owned(), middle())], 400, None);

        assert_eq!(rendered(&staged), rendered(&direct), "staging changed the selected verdict");
        assert_eq!(
            staged.report.as_ref().expect("a report").files["src/lib.rs"]
                .mutants
                .iter()
                .find(|mutant| mutant.id == "old")
                .map(|mutant| mutant.status.as_str()),
            Some("Survived")
        );
    }

    #[test]
    fn run_metadata_is_aggregated_and_survives_staging() {
        let configured = |id: &str, tests: Option<usize>, not_built: Option<usize>, dropped: &[&str]| {
            let mut result = mutant(id, 1, if not_built.is_some() { "Ignored" } else { "Killed" });
            result.status_reason = not_built.map(|_| "not built: compiler budget exhausted".to_owned());
            let mut report = report(Some((0, 2)), 100, vec![result]);
            let config = report.config.as_mut().expect("run info");

            config.tests = tests;
            config.not_built = not_built;
            config.dropped_test_packages = dropped.iter().map(|package| (*package).to_owned()).collect();
            report
        };
        let merged = merge(
            &[
                ("a".to_owned(), configured("a", Some(12), Some(2), &["slow", "broken"])),
                ("b".to_owned(), configured("b", Some(8), Some(3), &["broken", "extra"])),
            ],
            200,
            None,
        )
        .report
        .expect("report");
        let config = merged.config.as_ref().expect("config");

        assert_eq!(config.tests, Some(8));
        assert_eq!(config.not_built, Some(2));
        assert_eq!(config.dropped_test_packages, ["broken", "extra", "slow"]);

        let staged = merge(
            &[
                ("stage".to_owned(), merged),
                ("unknown".to_owned(), configured("c", None, None, &["later"])),
            ],
            300,
            None,
        )
        .report
        .expect("report");
        let config = staged.config.expect("config");

        assert_eq!(config.tests, None);
        assert_eq!(config.not_built, Some(2));
        assert_eq!(config.dropped_test_packages, ["broken", "extra", "later", "slow"]);
    }

    #[test]
    fn metadata_aggregation_distinguishes_zero_one_and_maximum_values() {
        let configured = |tests, not_built| {
            let mut report = report(None, 0, vec![mutant("id", 1, "Killed")]);
            let config = report.config.as_mut().expect("config");
            config.tests = tests;
            config.not_built = not_built;
            report
        };
        let maximum = configured(Some(usize::MAX), Some(0));
        let maximum_named = ("maximum".to_owned(), maximum);
        let maximum_refs = [&maximum_named];
        assert_eq!(merged_tests(&maximum_refs), Some(usize::MAX));
        assert_eq!(merged_not_built(&maximum_named.1.files), None);

        let one = configured(Some(1), Some(1));
        let one_named = ("one".to_owned(), one);
        let one_refs = [&one_named];
        assert_eq!(merged_tests(&one_refs), Some(1));
        assert_eq!(
            merged_not_built(&one_named.1.files),
            None,
            "metadata alone cannot create a not-built observation"
        );
    }

    #[test]
    fn retained_not_built_counts_deduplicate_supersede_and_survive_staging() {
        let mut not_built = mutant("a", 1, "Ignored");
        not_built.status_reason = Some("not built: unavailable".to_owned());
        let old = report(Some((0, 2)), 100, vec![not_built]);
        let duplicate = merge(&[("a".into(), old.clone()), ("b".into(), old.clone())], 300, None)
            .report
            .unwrap();
        assert_eq!(duplicate.config.as_ref().unwrap().not_built, Some(1));
        let newest = report(Some((0, 2)), 200, vec![mutant("a", 1, "Killed"), mutant("b", 2, "Killed")]);
        let direct = merge(&[("a".into(), old), ("new".into(), newest.clone())], 300, None)
            .report
            .unwrap();
        let staged = merge(&[("stage".into(), duplicate), ("new".into(), newest)], 300, None)
            .report
            .unwrap();
        for merged in [&direct, &staged] {
            assert_eq!(merged.config.as_ref().unwrap().not_built, None);
            assert_eq!(merged.files["src/lib.rs"].mutants.len(), 2);
        }
    }

    #[test]
    fn partial_and_legacy_reports_cannot_withdraw_unchanged_survivors() {
        for complete in [Some(false), None] {
            let old = report(None, 100, vec![mutant("a", 1, "Survived"), mutant("b", 2, "Survived")]);
            let newer = report(None, 200, vec![mutant("a", 1, "Killed")]);
            let mut newer = to_value(newer).unwrap();
            if let Some(complete) = complete {
                newer["config"]["populationComplete"] = complete.into();
            } else {
                newer["config"].as_object_mut().unwrap().remove("populationComplete");
            }
            let newer = from_value(newer).unwrap();
            let merged = merge(&[("old".into(), old), ("partial".into(), newer)], 300, None);
            assert_eq!(merged.withdrawn, 0);
            assert_eq!(merged.valid, 2);
            assert_eq!(merged.detected, 1);
            assert!(!merged.report.unwrap().config.unwrap().population_complete);
        }
    }

    #[test]
    fn a_complete_empty_population_retires_the_last_historical_identity() {
        for complete in [true, false] {
            let old = report(None, 100, vec![mutant("last", 1, "Survived")]);
            let mut empty = report(None, 200, Vec::new());
            empty.files.get_mut("src/lib.rs").unwrap().source = "pub struct Marker;".into();
            empty.config.as_mut().unwrap().population_complete = complete;
            let merged = merge(&[("old".into(), old), ("empty".into(), empty)], 300, None);
            assert_eq!(merged.withdrawn, usize::from(complete));
            assert_eq!(merged.valid, 0);
            assert_eq!(merged.incompatible(), usize::from(!complete));
            assert_eq!(merged.ungradeable, 0);
            if complete {
                assert!(merged.has_vacuous_gate_population());
            }
        }
    }

    #[test]
    fn shard_and_merge_flags_preclude_population_authority_even_with_an_explicit_complete_flag() {
        for sharded in [true, false] {
            let old = report(None, 100, vec![mutant("a", 1, "Survived"), mutant("b", 2, "Survived")]);
            let mut newer = report(None, 200, vec![mutant("a", 1, "Killed")]);
            let config = newer.config.as_mut().unwrap();
            config.population_complete = true;
            config.shard = sharded.then_some(crate::elements::ShardInfo {
                index: 0,
                count: 2,
                weights: Vec::new(),
            });
            config.merged = !sharded;
            let merged = merge(&[("old".into(), old), ("partial".into(), newer)], 300, None);
            assert_eq!((merged.withdrawn, merged.valid, merged.detected), (0, 2, 1));
        }
    }

    #[test]
    fn merged_started_at_is_the_newest_source_or_verdict_provenance() {
        let merged_at = |source_at, verdict_at, sighting_at| {
            let mut input = report(None, 0, vec![mutant("aaa", 1, "Killed")]);
            let config = input.config.as_mut().expect("config");
            let mut provenance = MergeProvenance::default();
            let _ = provenance.sources.insert(
                "src/lib.rs".to_owned(),
                SourceProvenance {
                    started_at: source_at,
                    origin: "source".to_owned(),
                    lineage: String::new(),
                    name_filtered: false,
                },
            );
            let _ = provenance.verdicts.insert(
                "aaa".to_owned(),
                VerdictProvenance {
                    started_at: verdict_at,
                    origin: "verdict".to_owned(),
                    lineage: String::new(),
                    name_filtered: false,
                },
            );
            let _ = provenance.sightings.insert(
                "aaa".to_owned(),
                SourceProvenance {
                    started_at: sighting_at,
                    origin: "sighting".to_owned(),
                    lineage: String::new(),
                    name_filtered: true,
                },
            );
            config.merge_provenance = Some(provenance);

            merge(&[("input".to_owned(), input)], 400, None)
                .report
                .and_then(|report| report.config)
                .expect("merged config")
                .started_at
        };

        assert_eq!(merged_at(300, 200, 100), 300);
        assert_eq!(merged_at(200, 300, 100), 300);
        assert_eq!(merged_at(100, 200, 300), 300);
        assert_eq!(merged_at(0, 0, 0), 0);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn staged_reports_with_colliding_inner_provenance_are_order_independent() {
        let left = || report_with_source(Some((0, 2)), 100, "fn left() {}\n", vec![mutant("shared", 1, "Killed")]);
        let right = || report_with_source(Some((1, 2)), 100, "fn right() {}\n", vec![mutant("shared", 1, "Survived")]);

        let expected_source = {
            let left = left();
            let right = right();
            let left_file = &left.files["src/lib.rs"];
            let right_file = &right.files["src/lib.rs"];

            let mut lineages = Lineages::default();

            if lineages.source("inner.json", left_file) > lineages.source("inner.json", right_file) {
                left_file.source.clone()
            } else {
                right_file.source.clone()
            }
        };
        let expected_status = {
            let left = left();
            let right = right();
            let left_mutant = &left.files["src/lib.rs"].mutants[0];
            let right_mutant = &right.files["src/lib.rs"].mutants[0];

            let mut lineages = Lineages::default();

            if lineages.verdict("inner.json", left_mutant) > lineages.verdict("inner.json", right_mutant) {
                left_mutant.status.clone()
            } else {
                right_mutant.status.clone()
            }
        };
        let stage = |report| {
            merge(&[("inner.json".to_owned(), report)], 200, None)
                .report
                .expect("the stage writes a report")
        };

        let forward = merge(
            &[
                ("left-stage.json".to_owned(), stage(left())),
                ("right-stage.json".to_owned(), stage(right())),
            ],
            300,
            None,
        );
        let reversed = merge(
            &[
                ("right-stage.json".to_owned(), stage(right())),
                ("left-stage.json".to_owned(), stage(left())),
            ],
            300,
            None,
        );

        assert_eq!(rendered(&forward), rendered(&reversed));

        let file = &forward.report.expect("a report").files["src/lib.rs"];

        assert_eq!(file.source, expected_source, "the source tie uses its retained lineage");
        assert_eq!(file.mutants[0].status, expected_status, "the verdict tie uses its retained lineage");
    }

    #[test]
    fn changed_source_excludes_a_verdict_without_a_compatible_presentation() {
        let old = report_with_source(None, 100, "fn old() {}\n", vec![mutant("old", 1, "Killed")]);
        let newer = report_with_source(Some((0, 2)), 200, "fn newer() {}\n", vec![mutant("new", 1, "Killed")]);

        let merged = merge(&[("old".to_owned(), old), ("newer".to_owned(), newer)], 300, None);
        let report = merged.report.as_ref().expect("a report");
        let file = report.files.get("src/lib.rs").expect("the newer file survives");

        assert_eq!(file.source, "fn newer() {}\n");
        assert_eq!(file.mutants.len(), 1, "the old overlay cannot be rendered over changed source");
        assert_eq!(file.mutants[0].id, "new");
        assert_eq!(merged.valid, 1, "the summary must match the rendered population");
        assert_eq!(merged.incompatible(), 1);
    }

    #[test]
    fn a_merged_file_keeps_its_selected_source_language() {
        let mut javascript = report_with_source(None, 100, "export const value = 1;\n", vec![mutant("js", 1, "Killed")]);

        javascript
            .files
            .get_mut("src/lib.rs")
            .expect("the fixture always seeds this file")
            .language = "javascript".to_owned();

        let merged = merge(&[("javascript".to_owned(), javascript)], 200, None);

        assert_eq!(
            merged.report.expect("a report").files["src/lib.rs"].language,
            "javascript",
            "the merger must not relabel non-Rust source"
        );
    }

    #[test]
    fn a_merged_document_is_not_a_population_authority_when_merged_again() {
        let document = merge(
            &[
                ("shard-a".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("shard-b".to_owned(), report(Some((1, 2)), 200, vec![mutant("bbb", 2, "Survived")])),
            ],
            300,
            None,
        )
        .report
        .expect("a report");
        let current = report(None, 0, vec![mutant("aaa", 1, "Pending")]);

        let remerged = merge(&[("z-merged".to_owned(), document), ("a-current".to_owned(), current)], 300, None);

        assert_eq!(remerged.withdrawn, 0, "an older full report cannot withdraw a carried newer shard");
        let report = remerged.report.expect("a report");
        let ids: Vec<&str> = report.files["src/lib.rs"].mutants.iter().map(|mutant| mutant.id.as_str()).collect();

        assert_eq!(ids, vec!["aaa", "bbb"]);
    }

    #[test]
    fn a_verdict_for_edited_code_leaves_the_denominator() {
        // The old survivor's code was edited, so the newer full run does not produce its id at all.
        // Keeping it would go on depressing the score for a construct that no longer exists, which
        // is exactly what the README promises does not happen.
        let merged = merge(
            &[
                (
                    "old".to_owned(),
                    report(None, 100, vec![mutant("aaa", 1, "Survived"), mutant("keep", 2, "Killed")]),
                ),
                (
                    "new".to_owned(),
                    report(None, 200, vec![mutant("bbb", 1, "Pending"), mutant("keep", 2, "Pending")]),
                ),
            ],
            300,
            None,
        );

        assert_eq!(merged.withdrawn, 1, "the edited mutant was not withdrawn");
        assert_eq!(merged.valid, 1, "only the surviving construct counts");
        assert_eq!(merged.detected, 1);
        assert_eq!(merged.never_tested, 1, "the replacement construct has never been run");
        assert!((merged.score() - 100.0).abs() < f64::EPSILON);
    }

    // These timestamps are synthetic ordered generations. No freshness window is used, so only
    // their ordering matters, not their magnitudes or spacing.
    #[test]
    fn a_newer_name_filtered_report_keeps_unmatched_historical_verdicts() {
        let previous = report(None, 100, vec![mutant("aaa", 1, "Killed"), mutant("bbb", 2, "Survived")]);
        let mut filtered = report(None, 200, vec![mutant("aaa", 1, "Pending")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;

        // Merge reads persisted reports, so check that the marker survives the JSON boundary.
        let filtered = to_value(filtered).expect("the filtered report serializes");
        assert_eq!(filtered["config"]["nameFiltered"], true);
        let filtered = from_value(filtered).expect("the filtered report deserializes");

        let merged = merge(&[("previous".to_owned(), previous), ("filtered".to_owned(), filtered)], 300, None);

        assert_eq!(merged.withdrawn, 0, "the regex did not prove that `bbb` was removed from source");
        let ids: Vec<&str> = merged.report.as_ref().expect("a merged report").files["src/lib.rs"]
            .mutants
            .iter()
            .map(|mutant| mutant.id.as_str())
            .collect();
        assert_eq!(ids, ["aaa", "bbb"]);
    }

    #[test]
    fn a_filtered_source_change_keeps_unmatched_historical_presentations() {
        let mut previous = report(None, 100, vec![mutant("aaa", 1, "Survived"), mutant("bbb", 2, "Survived")]);
        previous.files.get_mut("src/lib.rs").expect("the fixture has a source file").source = "old source\n".to_owned();

        let mut filtered = report(None, 200, vec![mutant("aaa", 1, "Killed")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;
        filtered.files.get_mut("src/lib.rs").expect("the fixture has a source file").source = "changed source\n".to_owned();

        let merged = merge(&[("previous".to_owned(), previous), ("filtered".to_owned(), filtered)], 300, None);
        let file = &merged.report.as_ref().expect("a merged report").files["src/lib.rs"];
        let verdicts: Vec<_> = file
            .mutants
            .iter()
            .map(|mutant| (mutant.id.as_str(), mutant.status.as_str()))
            .collect();

        assert_eq!(
            file.source, "old source\n",
            "the full presentation remains the source of the merged file"
        );
        assert_eq!(verdicts, [("aaa", "Killed"), ("bbb", "Survived")]);
        assert_eq!(merged.withdrawn, 0);
        assert_eq!(merged.incompatible(), 0);
        assert_eq!(merged.valid, 2);
        assert_eq!(merged.detected, 1);
        assert!((merged.score() - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_new_filtered_mutant_requires_a_complete_presentation_before_staging() {
        for previous_status in ["Ignored", "Survived"] {
            // The Ignored verdict deliberately contributes no score, so incomplete presentation—not
            // a score from the older report—must prevent a vacuous pass.
            let previous = report_with_source(None, 100, "old source\n", vec![mutant("bbb", 2, previous_status)]);
            let mut filtered = report_with_source(None, 200, "new source\n", vec![mutant("aaa", 1, "Killed")]);
            filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;

            let incomplete = merge(
                &[("previous".to_owned(), previous.clone()), ("filtered".to_owned(), filtered.clone())],
                300,
                None,
            );
            if previous_status == "Survived" {
                assert!(incomplete.valid > 0);
            } else {
                assert_eq!(incomplete.valid, 0);
            }
            assert!(incomplete.unpresentable_filtered > 0);
            assert!(incomplete.incompatible() > 0);
            assert!(incomplete.report.is_none());
            assert_eq!(incomplete.scored(), None);
            assert!(!incomplete.has_vacuous_gate_population());

            let complete = report_with_source(None, 300, "new source\n", vec![mutant("aaa", 1, "Pending")]);
            let merged = merge(
                &[
                    ("previous".to_owned(), previous),
                    ("filtered".to_owned(), filtered),
                    ("complete".to_owned(), complete),
                ],
                400,
                None,
            );
            let file = &merged.report.as_ref().expect("the complete source makes a report stageable").files["src/lib.rs"];

            assert_eq!(merged.valid, 1);
            assert_eq!(merged.unpresentable_filtered, 0);
            assert_eq!(merged.incompatible(), 0);
            assert!(!merged.has_vacuous_gate_population());
            assert_eq!(file.source, "new source\n");
            assert_eq!(file.mutants.len(), 1);
            assert_eq!(file.mutants[0].id, "aaa");
            assert_eq!(file.mutants[0].status, "Killed");
        }
    }

    #[test]
    fn a_filtered_verdict_requires_presentation_after_an_unfiltered_sighting() {
        let source_b = "fn aaa() {}\nfn bbb() {}\n// B\n";
        let source_c = "fn aaa() {}\nfn bbb() {}\n// C\n";
        let mut filtered = report_with_source(None, 100, source_b, vec![mutant("aaa", 1, "Killed")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;
        let listing = report_with_source(Some((0, 2)), 200, source_b, vec![mutant("aaa", 1, "Pending")]);
        let run = report_with_source(Some((1, 2)), 300, source_c, vec![mutant("bbb", 2, "Survived")]);
        let complete = report_with_source(None, 400, source_c, vec![mutant("aaa", 1, "Pending"), mutant("bbb", 2, "Pending")]);
        let mut originals = vec![
            ("filtered".to_owned(), filtered),
            ("listing".to_owned(), listing),
            ("run".to_owned(), run),
        ];
        let incomplete = merge(&originals, 400, None);
        originals.push(("complete".to_owned(), complete));
        let direct = merge(&originals, 400, None);

        let file = &direct
            .report
            .as_ref()
            .expect("the complete C listing presents both retained verdicts")
            .files["src/lib.rs"];
        assert_eq!(direct.incompatible(), 0);
        assert_eq!(direct.unpresentable_filtered, 0);
        assert_eq!(file.mutants[0].id, "aaa");
        assert_eq!(file.mutants[0].status, "Killed");
        assert_eq!(incomplete.incompatible(), 1);
        assert_eq!(
            (incomplete.unpresentable_filtered, incomplete.report.is_none()),
            (1, true),
            "an unpresentable filtered verdict must prevent staging even after an unfiltered sighting",
        );
    }

    #[test]
    fn staged_filtered_verdict_requires_presentation_after_a_complete_sighting() {
        let source_b = "fn aaa() {}\nfn bbb() {}\n// B\n";
        let source_c = "fn aaa() {}\nfn bbb() {}\n// C\n";
        let mut filtered = report_with_source(None, 100, source_b, vec![mutant("aaa", 1, "Killed")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;
        let listing = report_with_source(None, 200, source_b, vec![mutant("aaa", 1, "Pending")]);
        let run = report_with_source(Some((1, 2)), 300, source_c, vec![mutant("bbb", 2, "Survived")]);
        let complete = report_with_source(None, 400, source_c, vec![mutant("aaa", 1, "Pending"), mutant("bbb", 2, "Pending")]);
        let originals = vec![("filtered".to_owned(), filtered), ("listing".to_owned(), listing)];
        let first = merge(&originals, 400, None);
        assert_eq!((first.incompatible(), first.unpresentable_filtered), (0, 0));
        let staged = first.report.expect("the complete B listing presents the filtered verdict");
        assert_eq!(staged.files["src/lib.rs"].mutants[0].status, "Killed");
        let staged = to_value(staged).expect("the staged report serializes");
        assert_eq!(
            staged["config"]["mergeProvenance"]["sources"]["src/lib.rs"]["nameFiltered"],
            Value::Null
        );
        assert_eq!(staged["config"]["mergeProvenance"]["sightings"]["aaa"]["nameFiltered"], Value::Null);
        assert_eq!(staged["config"]["mergeProvenance"]["verdicts"]["aaa"]["nameFiltered"], true);
        let staged = from_value(staged).expect("the staged report deserializes");
        let second = merge(&[("staged".to_owned(), staged), ("run".to_owned(), run.clone())], 400, None);
        let mut originals = originals;
        originals.push(("run".to_owned(), run));
        originals.push(("complete".to_owned(), complete));
        let direct = merge(&originals, 400, None);
        let file = &direct
            .report
            .as_ref()
            .expect("the complete C listing presents the retained verdict")
            .files["src/lib.rs"];
        assert_eq!((direct.incompatible(), direct.unpresentable_filtered), (0, 0));
        assert_eq!(file.mutants[0].id, "aaa");
        assert_eq!(file.mutants[0].status, "Killed");
        assert_eq!(second.incompatible(), 1);
        assert_eq!(
            (second.unpresentable_filtered, second.report.is_none()),
            (1, true),
            "a staged filtered verdict must prevent staging without a compatible presentation; emitted report: {:?}",
            second.report,
        );
    }

    #[test]
    fn equal_rank_stages_keep_filter_protection_in_either_order() {
        let source_b = "fn aaa() {}\nfn bbb() {}\n// B\n";
        let source_c = "fn aaa() {}\nfn bbb() {}\n// C\n";
        let mut filtered = report_with_source(None, 100, source_b, vec![mutant("aaa", 1, "Killed")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;
        let unfiltered = report_with_source(None, 100, source_b, vec![mutant("aaa", 1, "Killed")]);
        let filtered = merge(&[("inner.json".to_owned(), filtered)], 150, None)
            .report
            .expect("a filtered input can be staged");
        let unfiltered = merge(&[("inner.json".to_owned(), unfiltered)], 150, None)
            .report
            .expect("an unfiltered input can be staged");
        let run = report_with_source(Some((1, 2)), 300, source_c, vec![mutant("bbb", 2, "Survived")]);

        for stages in [[&filtered, &unfiltered], [&unfiltered, &filtered]] {
            let merged = merge(
                &[
                    ("first".to_owned(), stages[0].clone()),
                    ("second".to_owned(), stages[1].clone()),
                    ("run".to_owned(), run.clone()),
                ],
                400,
                None,
            );
            assert_eq!(
                (merged.unpresentable_filtered, merged.report.is_none()),
                (1, true),
                "an equal-rank filtered stage must prevent staging regardless of input order",
            );
        }
    }

    #[test]
    fn staged_filtered_source_keeps_its_partial_origin() {
        let mut previous = report(None, 100, vec![mutant("aaa", 1, "Survived"), mutant("bbb", 2, "Survived")]);
        previous.files.get_mut("src/lib.rs").expect("the fixture has a source file").source = "old source\n".to_owned();

        let mut filtered = report(None, 200, vec![mutant("aaa", 1, "Killed")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;
        filtered.files.get_mut("src/lib.rs").expect("the fixture has a source file").source = "changed source\n".to_owned();

        let staged = merge(&[("filtered".to_owned(), filtered)], 300, None)
            .report
            .expect("a filtered input can be staged");
        let staged = to_value(staged).expect("the staged report serializes");
        assert_eq!(staged["config"]["mergeProvenance"]["sources"]["src/lib.rs"]["nameFiltered"], true);
        let staged = from_value(staged).expect("the staged report deserializes");

        let merged = merge(&[("previous".to_owned(), previous), ("staged".to_owned(), staged)], 400, None);
        let file = &merged.report.as_ref().expect("a merged report").files["src/lib.rs"];
        let ids: Vec<_> = file.mutants.iter().map(|mutant| mutant.id.as_str()).collect();

        assert_eq!(file.source, "old source\n");
        assert_eq!(ids, ["aaa", "bbb"]);
        assert_eq!(merged.valid, 2);
        assert_eq!(merged.detected, 1);
        assert_eq!(merged.incompatible(), 0);
    }

    #[test]
    fn staged_filtered_sighting_survives_an_older_complete_population() {
        let first = report_with_source(None, 100, "old source\n", vec![mutant("aaa", 1, "Survived")]);
        let mut filtered = report_with_source(None, 300, "changed source\n", vec![mutant("aaa", 1, "Killed")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;
        let middle = report_with_source(None, 200, "old source\n", vec![mutant("bbb", 2, "Survived")]);

        let direct = merge(
            &[
                ("first".to_owned(), first.clone()),
                ("filtered".to_owned(), filtered.clone()),
                ("middle".to_owned(), middle.clone()),
            ],
            400,
            None,
        );
        let staged = merge(&[("first".to_owned(), first), ("filtered".to_owned(), filtered)], 400, None)
            .report
            .expect("the first merge produces a report");
        let staged = to_value(staged).expect("the staged report serializes");
        assert_eq!(staged["config"]["mergeProvenance"]["sources"]["src/lib.rs"]["startedAt"], 100);
        assert_eq!(staged["config"]["mergeProvenance"]["sightings"]["aaa"]["startedAt"], 300);
        let staged: Report = from_value(staged).expect("the staged report deserializes");
        let final_population = report_with_source(None, 400, "old source\n", vec![mutant("bbb", 2, "Survived")]);
        let withdrawn = merge(
            &[("stage".to_owned(), staged.clone()), ("final".to_owned(), final_population)],
            500,
            None,
        );
        assert_eq!(
            withdrawn.withdrawn, 1,
            "a complete population newer than the sighting withdraws `aaa`"
        );
        assert_eq!(
            withdrawn.report.as_ref().expect("a merged report").files["src/lib.rs"]
                .mutants
                .len(),
            1
        );

        let staged = merge(&[("stage".to_owned(), staged), ("middle".to_owned(), middle)], 400, None);

        assert_eq!(rendered(&staged), rendered(&direct), "staging changed the retained mutant");
        assert_eq!(staged.withdrawn, direct.withdrawn);
        assert_eq!(staged.withdrawn, 0, "a later filtered sighting keeps the mutant alive");
        assert_eq!(
            staged.report.as_ref().expect("a merged report").files["src/lib.rs"].mutants.len(),
            2
        );
    }

    #[test]
    fn a_pending_filtered_sighting_keeps_staged_report_metadata_newer() {
        let mut old = report_with_source(None, 100, "old source\n", vec![mutant("aaa", 1, "Killed")]);
        old.project_root = Some("old root".to_owned());
        let mut filtered = report_with_source(None, 300, "new source\n", vec![mutant("aaa", 1, "Pending")]);
        filtered.config.as_mut().expect("the fixture includes run metadata").name_filtered = true;
        filtered.project_root = Some("filtered root".to_owned());
        let mut middle = report_with_source(None, 200, "old source\n", vec![mutant("aaa", 1, "Pending")]);
        middle.project_root = Some("middle root".to_owned());

        let direct = merge(
            &[
                ("old".to_owned(), old.clone()),
                ("filtered".to_owned(), filtered.clone()),
                ("middle".to_owned(), middle.clone()),
            ],
            400,
            None,
        )
        .report
        .expect("the direct merge produces a report");
        let staged = merge(&[("old".to_owned(), old), ("filtered".to_owned(), filtered)], 400, None)
            .report
            .expect("the staged merge produces a report");
        assert_eq!(staged.config.as_ref().expect("merged run metadata").started_at, 300);
        let staged = merge(&[("staged".to_owned(), staged), ("middle".to_owned(), middle)], 400, None)
            .report
            .expect("the second merge produces a report");

        assert_eq!(direct.project_root.as_deref(), Some("filtered root"));
        assert_eq!(staged.project_root, direct.project_root);
        assert_eq!(staged.config.as_ref().expect("merged run metadata").started_at, 300);
    }

    #[test]
    fn a_withdrawn_mutant_leaves_the_rendered_document_too() {
        // A report that still lists the old mutant would render it over source it does not appear
        // in, which is worse than not mentioning it.
        let merged = merge(
            &[
                ("old".to_owned(), report(None, 100, vec![mutant("aaa", 1, "Survived")])),
                ("new".to_owned(), report(None, 200, vec![mutant("bbb", 1, "Pending")])),
            ],
            300,
            None,
        );

        let ids: Vec<&str> = merged.report.as_ref().expect("a report").files["src/lib.rs"]
            .mutants
            .iter()
            .map(|found| found.id.as_str())
            .collect();

        assert_eq!(ids, vec!["bbb"]);
    }

    #[test]
    fn a_shard_never_withdraws_anything() {
        // A shard lists its own slice of the population, so an id it does not mention may simply
        // belong to another shard. Reading that silence as a withdrawal would erase the rotation.
        let merged = merge(
            &[
                ("one".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("two".to_owned(), report(Some((1, 2)), 200, vec![mutant("bbb", 2, "Killed")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.withdrawn, 0);
        assert_eq!(merged.valid, 2);
    }

    /// Withdrawal is undecidable from shards alone, so the count says so rather than letting zero
    /// withdrawals read as evidence that nothing had changed.
    #[test]
    fn a_shard_only_merge_says_its_withdrawals_went_unchecked() {
        let merged = merge(
            &[
                ("one".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("two".to_owned(), report(Some((1, 2)), 200, vec![mutant("bbb", 2, "Killed")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.unchecked, 1, "both shards cover the one file, so one file went unchecked");
    }

    #[test]
    fn an_unsharded_merge_checks_every_file_it_covers() {
        let merged = merge(
            &[("one".to_owned(), report(None, 100, vec![mutant("aaa", 1, "Killed")]))],
            300,
            None,
        );

        assert_eq!(merged.unchecked, 0);
    }

    #[test]
    fn a_full_run_withdraws_from_a_shard_that_predates_it() {
        // This is the rotation's real shape: nightly shards, and one full population to say what
        // still exists.
        let merged = merge(
            &[
                ("night".to_owned(), report(Some((0, 4)), 100, vec![mutant("gone", 1, "Survived")])),
                ("today".to_owned(), report(None, 200, vec![mutant("here", 1, "Pending")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.withdrawn, 1);
        assert_eq!(merged.valid, 0, "the only construct left has never been tested");
    }

    #[test]
    fn a_newer_shard_is_not_withdrawn_by_an_older_full_run() {
        // The full population is a statement about its own commit. A shard run afterwards may have
        // found a construct that did not exist then, and dropping it would lose a real verdict.
        let full = || report(None, 100, vec![mutant("aaa", 1, "Pending")]);
        let later = || report(Some((0, 4)), 200, vec![mutant("bbb", 2, "Killed")]);
        let forward = merge(&[("full".to_owned(), full()), ("later".to_owned(), later())], 300, None);
        let reversed = merge(&[("later".to_owned(), later()), ("full".to_owned(), full())], 300, None);

        assert_eq!(rendered(&forward), rendered(&reversed), "input order changed the merged report");

        for merged in [&forward, &reversed] {
            assert_eq!(
                merged.withdrawn, 0,
                "a newer shard is outside the older full population's authority"
            );
            assert!(
                merged.report.as_ref().expect("a merged report").files["src/lib.rs"]
                    .mutants
                    .iter()
                    .any(|mutant| mutant.id == "bbb" && mutant.status == "Killed"),
                "the newer shard verdict must survive"
            );
        }
    }

    #[test]
    fn the_newest_full_population_is_the_one_that_decides() {
        // Two full runs disagree about what exists; the later one is the current tree.
        let merged = merge(
            &[
                ("older".to_owned(), report(None, 100, vec![mutant("aaa", 1, "Killed")])),
                (
                    "newest".to_owned(),
                    report(None, 300, vec![mutant("aaa", 1, "Pending"), mutant("bbb", 2, "Pending")]),
                ),
                ("middle".to_owned(), report(None, 200, vec![mutant("ccc", 3, "Survived")])),
            ],
            400,
            None,
        );

        assert_eq!(merged.withdrawn, 1, "only `ccc` is gone");
        assert_eq!(merged.detected, 1, "`aaa` keeps the verdict it earned");
    }

    #[test]
    fn a_listing_does_not_erase_the_verdicts_it_is_merged_with() {
        // The current population usually comes from a listing, which reports every mutant as never
        // run. Newest-wins on its own would let that blank every verdict in the merge and report a
        // score of zero over a suite that had actually killed everything.
        let merged = merge(
            &[
                ("run".to_owned(), report(None, 100, vec![mutant("aaa", 1, "Killed")])),
                ("listing".to_owned(), report(None, 200, vec![mutant("aaa", 1, "Pending")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.detected, 1, "the verdict survived the listing");
        assert_eq!(merged.never_tested, 0);
        assert!((merged.score() - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_real_verdict_still_replaces_an_older_one() {
        // The rule above must not go so far that a genuine re-run cannot change a verdict.
        let merged = merge(
            &[
                ("old".to_owned(), report(None, 100, vec![mutant("aaa", 1, "Killed")])),
                ("new".to_owned(), report(None, 200, vec![mutant("aaa", 1, "Survived")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.detected, 0, "the newer run said it survived");
        assert_eq!(merged.valid, 1);
    }

    #[test]
    fn a_file_no_full_run_covers_is_left_alone() {
        // Nothing here states a population for the file, so nothing may claim an id is withdrawn.
        let merged = merge(
            &[
                ("one".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")])),
                ("two".to_owned(), report(Some((1, 2)), 200, vec![mutant("bbb", 2, "Survived")])),
            ],
            300,
            None,
        );

        assert_eq!(merged.withdrawn, 0);
        assert_eq!(merged.valid, 2);
    }

    /// The rebuild avoids cloning the base report's files into the merged output.
    #[test]
    fn rebuild_produces_same_document_as_before_clone_elimination() {
        let inputs = vec![
            ("a".to_owned(), report(Some((0, 2)), 100, vec![mutant("aaa", 1, "Killed")])),
            ("b".to_owned(), report(Some((1, 2)), 200, vec![mutant("bbb", 2, "Survived")])),
        ];

        let merged = merge(&inputs, 300, None);
        let document = merged.report.expect("produces a document");
        let text = crate::elements::to_json(&document).expect("serializes");
        let parsed: Report = from_str(&text).expect("round-trips");

        assert_eq!(parsed.schema_version, "2");
        assert!(parsed.config.as_ref().unwrap().merged);
        assert_eq!(parsed.files["src/lib.rs"].mutants.len(), 2);
    }

    /// A winning verdict from one report can be rendered with a different report's presentation:
    /// the merged mutant must draw its outcome fields from the verdict that won and its rendering
    /// fields from the presentation that was selected, never a leftover from whichever one lost.
    ///
    /// The winning ("edited") report is newest but reports a different file source, so it cannot
    /// supply a trustworthy presentation for the selected source; the older, source-compatible
    /// ("baseline") report supplies the rendering instead, the same rule
    /// `changed_source_excludes_a_verdict_without_a_compatible_presentation` exercises for whether a
    /// verdict counts at all, applied here to which fields a *counted* verdict is rendered with.
    #[test]
    fn rebuild_mixes_the_winning_verdict_with_the_selected_presentation_field_by_field() {
        let baseline_mutant = MutantResult {
            id: "aaa".into(),
            mutator_name: "baseline.mutator".into(),
            location: Location {
                start: Position { line: 1, column: 1 },
                end: Position { line: 1, column: 9 },
            },
            status: "Pending".into(),
            replacement: Some("baseline-replacement".into()),
            description: Some("baseline description".to_owned()),
            status_reason: None,
            duration: None,
            killed_by: None,
            timeout_recheck: None,
        };
        let edited_mutant = MutantResult {
            id: "aaa".into(),
            mutator_name: "edited.mutator".into(),
            location: Location {
                start: Position { line: 5, column: 2 },
                end: Position { line: 5, column: 10 },
            },
            status: "Killed".into(),
            replacement: Some("edited-replacement".into()),
            description: Some("edited description".to_owned()),
            status_reason: Some("failed `edited_test`".to_owned()),
            duration: Some(1.0),
            killed_by: Some(vec!["edited_test".to_owned()]),
            timeout_recheck: None,
        };

        // "baseline" is the newest report, so its source is the one the merged document renders;
        // "edited" is older but carries the only real verdict, which a real verdict outranks
        // `Pending` regardless of timestamp.
        let baseline = report_with_source(None, 200, "fn f() {}\n", vec![baseline_mutant]);
        let edited = report_with_source(None, 100, "fn edited() {}\n", vec![edited_mutant]);

        let merged = merge(&[("edited".to_owned(), edited), ("baseline".to_owned(), baseline)], 300, None);

        let document = merged.report.expect("a report");
        let mutant = &document.files["src/lib.rs"].mutants[0];

        // Outcome fields: from the winning ("edited") verdict.
        assert_eq!(mutant.status, "Killed");
        assert_eq!(mutant.duration, Some(1.0));
        assert_eq!(mutant.killed_by.as_deref(), Some(&["edited_test".to_owned()][..]));
        assert_eq!(mutant.status_reason.as_deref(), Some("failed `edited_test`"));

        // Rendering fields: from the selected ("baseline") presentation, since the winning
        // verdict's own source does not match what the merged file renders.
        assert_eq!(mutant.mutator_name, "baseline.mutator");
        assert_eq!(mutant.location.start.line, 1);
        assert_eq!(mutant.replacement.as_deref(), Some("baseline-replacement"));
        assert_eq!(mutant.description.as_deref(), Some("baseline description"));
    }

    #[test]
    fn rebuild_takes_timeout_recheck_from_the_winning_verdict_not_the_presentation() {
        let baseline_mutant = MutantResult {
            id: "aaa".into(),
            mutator_name: "baseline.mutator".into(),
            location: Location {
                start: Position { line: 1, column: 1 },
                end: Position { line: 1, column: 9 },
            },
            status: "Pending".into(),
            replacement: Some("baseline-replacement".into()),
            description: Some("baseline description".to_owned()),
            status_reason: None,
            duration: None,
            killed_by: None,
            timeout_recheck: Some(crate::model::TimeoutRecheck::Slow),
        };
        let edited_mutant = MutantResult {
            id: "aaa".into(),
            mutator_name: "edited.mutator".into(),
            location: Location {
                start: Position { line: 5, column: 2 },
                end: Position { line: 5, column: 10 },
            },
            status: "Timeout".into(),
            replacement: Some("edited-replacement".into()),
            description: Some("edited description".to_owned()),
            status_reason: Some("timed out".to_owned()),
            duration: Some(1.0),
            killed_by: None,
            timeout_recheck: Some(crate::model::TimeoutRecheck::Hang),
        };

        let baseline = report_with_source(None, 200, "fn f() {}\n", vec![baseline_mutant]);
        let edited = report_with_source(None, 100, "fn edited() {}\n", vec![edited_mutant]);

        let merged = merge(&[("edited".to_owned(), edited), ("baseline".to_owned(), baseline)], 300, None);
        let document = merged.report.expect("a report");
        let mutant = &document.files["src/lib.rs"].mutants[0];

        assert_eq!(mutant.timeout_recheck, Some(crate::model::TimeoutRecheck::Hang));
    }
}
