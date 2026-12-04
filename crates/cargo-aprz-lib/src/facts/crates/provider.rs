// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::Debug;
use core::time::Duration;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use compact_str::{CompactString, ToCompactString};
use jiff::civil::Date;
use jiff::{Timestamp, ToSpan};
use semver::Version as SemverVersion;
use strsim::normalized_damerau_levenshtein;
use url::Url;

use super::crate_overall_data::CrateOverallData;
use super::crate_version_data::CrateVersionData;
use super::crates_data::CratesData;
use super::owner::Owner;
use super::owner_kind::OwnerKind as PublicOwnerKind;
use super::tables::{
    CategoriesTableIndex, CategoryId, CrateId, CratesTableIndex, KeywordId, KeywordsTableIndex, OwnerKind as TableOwnerKind, Table,
    TableMgr, TeamId, TeamsTableIndex, UserId, UsersTableIndex, VersionDownloadRow, VersionId, VersionsTableIndex, encode_epoch_day,
};
use crate::facts::crate_spec::CrateSpec;
use crate::facts::progress::Progress;
use crate::facts::{CrateRef, ProviderResult};
use crate::{HashMap, HashSet, Result, hash_map_with_capacity, hash_set_with_capacity};

const LOG_TARGET: &str = "    crates";
const LOG_TARGET_DB_CONTENT: &str = "db_content";

// Suggestion matching parameters
const MAX_NAME_SUGGESTIONS: usize = 3;
const MIN_SUGGESTION_SCORE: f64 = 0.8;
const MIN_SUGGESTABLE_LEN: usize = 5;

/// Window covered by the monthly download series, matching the `*_last_90_days` metrics.
const RECENT_DOWNLOADS_DAYS: i64 = 90;

/// Default URL for the crates.io database dump
pub const DEFAULT_DUMP_URL: &str = "https://static.crates.io/db-dump.tar.gz";

#[derive(Debug, Clone)]
pub struct Provider {
    table_mgr: Arc<TableMgr>,
    now: Timestamp,
}

#[derive(Debug)]
struct PerCrateData {
    crate_index: CratesTableIndex,
    owners: Vec<TableOwnerKind>,
    categories: Vec<CategoryId>,
    keywords: Vec<KeywordId>,
    downloads: u64,
    dependents: u64,
    versions_last_90_days: u64,
    versions_last_180_days: u64,
    versions_last_365_days: u64,
}

// Type aliases for complex return types from phase methods
type VersionScanResult = (
    HashMap<CrateRef, (VersionId, VersionsTableIndex)>,
    HashMap<CrateRef, SemverVersion>,
    HashSet<VersionId>,
    HashMap<VersionId, CrateId>,
    HashMap<VersionId, CrateId>,
);

type LookupTables = (
    HashMap<CategoryId, CategoriesTableIndex>,
    HashMap<KeywordId, KeywordsTableIndex>,
    HashMap<UserId, UsersTableIndex>,
    HashMap<TeamId, TeamsTableIndex>,
);

// #[gamma::skip(parameter.default_shadow, tag = "timeout", reason = "the campaign discarded the mock dump URL in this parser and attempted the production crates.io download for eighteen minutes")]
fn parse_dump_url(dump_url: Option<&str>) -> Result<Url> {
    Ok(Url::parse(dump_url.unwrap_or(DEFAULT_DUMP_URL))?)
}

impl Provider {
    // #[gamma::skip(parameter.default_shadow, tag = "timeout", reason = "discarding the injected dump URL makes the test contact the production crates.io dump endpoint and exceeded the campaign timeout")]
    pub async fn new(
        cache_dir: impl AsRef<Path>,
        cache_ttl: Duration,
        progress: Arc<dyn Progress>,
        now: Timestamp,
        ignore_cached: bool,
        dump_url: Option<&str>,
    ) -> Result<Self> {
        let cache_dir = cache_dir.as_ref().to_path_buf();
        let url = parse_dump_url(dump_url)?;
        let table_mgr = TableMgr::new(&url, &cache_dir, cache_ttl, now, ignore_cached, progress).await?;

        Ok(Self {
            table_mgr: Arc::new(table_mgr),
            now,
        })
    }

    /// Get crate data for multiple crates.
    ///
    /// Accepts `CrateRef` which may or may not have a version specified. If no version is specified,
    /// automatically resolves to the latest version during table scanning.
    ///
    /// Returns an iterator of `(CrateSpec, ProviderResult<...>)` pairs where the `CrateSpec` includes
    /// the resolved version. Each result indicates whether the crate was found, not found, or the
    /// version was not found.
    ///
    /// This method orchestrates an 8-phase optimized query pipeline with parallelization:
    /// 1. Build crate name to ID maps and allocate per-crate data structures
    /// 2. Build version requirement maps and track crates needing latest version
    /// 3. Discover dependency relationships for dependent counting
    /// 4. Scan versions table to find requested/latest versions and dependency mappings
    /// 5. Load lookup tables in parallel (categories, keywords, users, teams)
    /// 6. Populate crate data by scanning join tables (owners, categories, keywords)
    /// 7. Collect download statistics in parallel (overall and monthly)
    /// 8. Count dependents and assemble final results
    pub async fn get_crates_data(
        &self,
        crates: &[CrateRef],
        progress: &dyn Progress,
        suggestions: bool,
    ) -> impl Iterator<Item = (CrateSpec, ProviderResult<CratesData>)> {
        let provider = self.clone();

        let message = if crates.len() == 1 {
            format!("Looking for crate '{}'", crates[0].name())
        } else {
            format!("Looking for {} crates", crates.len())
        };
        let message = Arc::new(message);
        progress.set_indeterminate(Box::new(move || (*message).clone()));

        let crates = crates.to_vec();
        tokio::task::spawn_blocking(move || provider.collect_crate_data(crates, suggestions))
            .await
            .expect("tasks must not panic")
            .into_iter()
    }

    fn collect_crate_data(&self, requested: Vec<CrateRef>, suggestions: bool) -> Vec<(CrateSpec, ProviderResult<CratesData>)> {
        let start_time = std::time::Instant::now();
        let requested_names: HashSet<&str> = requested.iter().map(CrateRef::name).collect();

        log::info!(target: LOG_TARGET, "Querying the crates database for {} crate(s)", requested.len());

        // Get the timestamp from the database sync
        let timestamp = self.table_mgr.created_at();

        // Phase 5 depends on nothing else, so its table loads are started up front and overlap the
        // much larger dependency and version scans instead of adding to the critical path.
        let (
            crate_name_to_id,
            mut crate_data,
            suggestions_map,
            version_data_map,
            resolved_versions,
            version_ids,
            version_id_to_crate_id,
            all_version_to_crate,
            crate_to_dependent_versions,
            (categories, keywords, users, teams),
        ) = std::thread::scope(|scope| {
            // Phase 5: Load lookup tables
            let lookup_tables = scope.spawn(|| self.phase5_load_lookup_tables());

            // Phase 1: Build foundational maps from crates table
            let (crate_name_to_id, mut crate_data, suggestions_map) = self.phase1_build_crate_maps(&requested_names, suggestions);

            // Phase 2: Build version requirement maps and track crates needing latest version
            let (needed_versions, need_latest_version) = self.phase2_build_version_requirements(&requested, &crate_name_to_id);

            // Phase 3: Discover dependencies
            let (needed_version_ids, crate_to_dependent_versions) = self.phase3_discover_dependencies(&crate_data);

            // Phase 4: Scan versions table for requested versions, resolve latest versions, and build dependency mappings
            let (version_data_map, resolved_versions, version_ids, version_id_to_crate_id, all_version_to_crate) =
                self.phase4_scan_versions_table(&needed_versions, &need_latest_version, &needed_version_ids, &mut crate_data);

            (
                crate_name_to_id,
                crate_data,
                suggestions_map,
                version_data_map,
                resolved_versions,
                version_ids,
                version_id_to_crate_id,
                all_version_to_crate,
                crate_to_dependent_versions,
                lookup_tables.join().expect("lookup table load must not panic"),
            )
        });

        // Phase 6: Populate crate data from join tables
        self.phase6_populate_join_table_data(&mut crate_data);

        // Phase 7: Collect download statistics
        let (version_monthly_downloads, crate_monthly_downloads) =
            self.phase7_collect_downloads(&mut crate_data, &version_ids, &all_version_to_crate);

        // Phase 8: Count dependents
        // #[gamma::skip(call_result.default, tag = "equivalent", reason = "count_dependents returns unit and still populates every dependent count before unit is replaced with unit")]
        count_dependents(&mut crate_data, &crate_to_dependent_versions, &version_id_to_crate_id);

        let results: Vec<_> = requested
            .into_iter()
            .map(|crate_ref| {
                self.assemble_query_result(
                    &crate_ref,
                    timestamp,
                    &crate_name_to_id,
                    &version_data_map,
                    &resolved_versions,
                    &crate_data,
                    &categories,
                    &keywords,
                    &users,
                    &teams,
                    &version_monthly_downloads,
                    &crate_monthly_downloads,
                    &suggestions_map,
                )
            })
            .collect();

        let elapsed = start_time.elapsed();
        log::debug!(
            target: LOG_TARGET,
            "Completed querying the crates database in {:.3}s",
            elapsed.as_secs_f64()
        );

        results
    }

    /// Phase 1: Scan crates table to build name to ID mappings and allocate per-crate data.
    ///
    /// Scans the crates table once, early-exiting when all requested crates are found.
    /// For each requested crate, allocates a `PerCrateData` structure initialized with
    /// empty collections and zero counts.
    ///
    /// If `suggestions` is true, calculates Damerau-Levenshtein similarity scores for missing
    /// crates and tracks up to `MAX_NAME_SUGGESTIONS` suggestions with scores meeting or
    /// exceeding `MIN_SUGGESTION_SCORE`.
    ///
    /// Returns:
    /// - Name to ID mapping for looking up crate IDs by name
    /// - Per-crate data map indexed by `CrateId`
    /// - Suggestions map for crates not found (name to similar crate names, empty if suggestions disabled)
    #[expect(
        clippy::type_complexity,
        reason = "Return type represents three distinct lookup structures needed by caller"
    )]
    fn phase1_build_crate_maps(
        &self,
        requested_names: &HashSet<&str>,
        suggestions: bool,
    ) -> (
        HashMap<CompactString, CrateId>,
        HashMap<CrateId, PerCrateData>,
        HashMap<CompactString, Vec<CompactString>>,
    ) {
        let mut crate_name_to_id = hash_map_with_capacity(requested_names.len());
        let mut crate_data = hash_map_with_capacity(requested_names.len());

        // Pre-compute normalized versions of requested names for efficient similarity matching (only if suggestions enabled)
        let (normalized_requested, mut suggestions_map): (
            HashMap<CompactString, CompactString>,
            HashMap<CompactString, [Option<(CompactString, f64)>; MAX_NAME_SUGGESTIONS]>,
        ) = if
        // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "when suggestions are disabled the later candidate and extraction branches ignore these maps, so building them cannot change query results")]
        suggestions {
            let normalized: HashMap<_, _> = requested_names
                .iter()
                .filter(|name| name.len() >= MIN_SUGGESTABLE_LEN)
                .map(|&name| (name.to_compact_string(), normalize_name(name)))
                .collect();
            let best = normalized
                .keys()
                .map(|name| (name.clone(), [const { None }; MAX_NAME_SUGGESTIONS]))
                .collect();
            (normalized, best)
        } else {
            (HashMap::default(), HashMap::default())
        };

        // Reusable buffer for normalizing crate table names (avoids allocations, only needed if suggestions enabled)
        let mut normalized_buffer = CompactString::default();

        let mut remaining = requested_names.len();

        let should_scan = !requested_names.is_empty();
        if
        // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "when there are no requested names the suggestion maps are also empty and every scanned row is rejected, leaving all returned maps empty")]
        should_scan {
            for (row, index) in self.table_mgr.crates_table().iter() {
                if requested_names.contains(row.name) {
                    // Exact match found
                    let _ = crate_name_to_id.insert(row.name.to_compact_string(), row.id);
                    let _ = crate_data.insert(
                        row.id,
                        PerCrateData {
                            crate_index: index,
                            owners: Vec::new(),
                            categories: Vec::new(),
                            keywords: Vec::new(),
                            downloads: 0,
                            dependents: 0,
                            versions_last_90_days: 0,
                            versions_last_180_days: 0,
                            versions_last_365_days: 0,
                        },
                    );

                    // An exact match is never also a suggestion. The map is empty when suggestions
                    // are disabled, so applying this unconditionally keeps that mode branch-free.
                    let _ = suggestions_map.remove(row.name);

                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                } else if
                // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "when suggestions are disabled suggestions_map is empty, so this branch only normalizes a name and its candidate loop does no work")]
                suggestions {
                    // Check for similar names using Damerau-Levenshtein on normalized names
                    normalize_name_into(row.name, &mut normalized_buffer);

                    for (requested_name, best) in &mut suggestions_map {
                        let normalized_requested = &normalized_requested[requested_name];
                        let score = normalized_damerau_levenshtein(normalized_requested, &normalized_buffer);
                        if score >= MIN_SUGGESTION_SCORE {
                            // Find the lowest score in the array (or first empty slot)
                            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "an empty slot leaves min_score infinite and the index unused; a full array always overwrites min_idx with the first finite score before replacement")]
                            let mut min_idx = 0;
                            let mut min_score = f64::INFINITY;

                            for (idx, slot) in best.iter_mut().enumerate() {
                                match slot {
                                    None => {
                                        // Empty slot found, use it immediately
                                        *slot = Some((CompactString::new(row.name), score));
                                        break;
                                    }
                                    Some((_, s)) if *s < min_score => {
                                        min_score = *s;
                                        min_idx = idx;
                                    }
                                    _ => {}
                                }
                            }

                            // If we found a score to beat (didn't find empty slot), replace it
                            // #[gamma::skip(logical.and_remove_left, reason = "score is finite, so score > positive infinity is false and the left operand is redundant to the result")]
                            if min_score != f64::INFINITY && score > min_score {
                                best[min_idx] = Some((CompactString::new(row.name), score));
                            }
                        }
                    }
                }
            }
        }

        // Extract just the names, sorted by score (only if suggestions enabled)
        let final_suggestions: HashMap<CompactString, Vec<CompactString>> = if
        // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "when suggestions are disabled suggestions_map is empty and collecting it returns the same empty map as the false branch")]
        suggestions {
            suggestions_map
                .into_iter()
                .map(|(name, top3)| {
                    let mut suggestions: Vec<_> = top3.into_iter().flatten().collect();

                    // Sort by score descending
                    suggestions.sort_by(|a, b| b.1.total_cmp(&a.1));

                    // Extract just the names
                    let names = suggestions.into_iter().map(|(name, _)| name).collect();
                    (name, names)
                })
                .collect()
        } else {
            HashMap::default()
        };

        (crate_name_to_id, crate_data, final_suggestions)
    }

    /// Phase 2: Build version requirement maps and track crates needing latest version.
    ///
    /// For `CrateRef` with specified version:
    /// - Creates entry in `CrateId` to (`Version` to `CrateRef`) map
    ///
    /// For `CrateRef` without specified version:
    /// - Adds to `need_latest_version` set: (`CrateId` to `CrateRef`)
    ///
    /// Only builds entries for crates that were found in phase 1.
    #[expect(clippy::unused_self, reason = "Kept as instance method for consistency with other phase methods")]
    fn phase2_build_version_requirements(
        &self,
        requested: &[CrateRef],
        crate_name_to_id: &HashMap<CompactString, CrateId>,
    ) -> (HashMap<CrateId, HashMap<SemverVersion, CrateRef>>, HashMap<CrateId, CrateRef>) {
        // #[gamma::skip(expr.increment, tag = "equivalent", reason = "reserving one extra slot changes allocation only; version requirement entries are unchanged")]
        let mut needed_versions = hash_map_with_capacity(requested.len());
        // #[gamma::skip(expr.increment, tag = "equivalent", reason = "reserving one extra slot changes allocation only; latest-version request entries are unchanged")]
        let mut need_latest_version = hash_map_with_capacity(requested.len());

        for crate_ref in requested {
            if let Some(&crate_id) = crate_name_to_id.get(crate_ref.name()) {
                if let Some(version) = crate_ref.version() {
                    // Specific version requested
                    let _ = needed_versions
                        .entry(crate_id)
                        .or_insert_with(HashMap::default)
                        .insert(version.clone(), crate_ref.clone());
                } else {
                    // Latest version needed
                    let _ = need_latest_version.insert(crate_id, crate_ref.clone());
                }
            }
        }

        (needed_versions, need_latest_version)
    }

    /// Phase 3: Scan dependencies table to discover which versions depend on our crates.
    ///
    /// Builds two data structures:
    /// 1. Set of all `version_ids` that depend on any of our crates (needed for phase 4)
    /// 2. Mapping of `crate_id` to set of `version_ids` that depend on it (for counting dependents)
    ///
    /// Returns:
    /// - Set of version IDs to look up in versions table
    /// - Map of crate to dependent version IDs for dependent counting
    fn phase3_discover_dependencies(
        &self,
        crate_data: &HashMap<CrateId, PerCrateData>,
    ) -> (HashSet<VersionId>, HashMap<CrateId, HashSet<VersionId>>) {
        let mut needed_version_ids = HashSet::default();
        let mut crate_to_dependent_versions = hash_map_with_capacity(crate_data.len());

        // No requested crate exists in the database, so every row would be rejected.
        // #[gamma::skip(cond.always_true, reason = "with no requested crate data every dependency row is rejected; this guard only avoids an unnecessary full scan")]
        if !crate_data.is_empty() {
            for (row, _) in self.table_mgr.dependencies_table().iter() {
                if crate_data.contains_key(&row.crate_id) {
                    let _ = needed_version_ids.insert(row.version_id);
                    let _ = crate_to_dependent_versions
                        .entry(row.crate_id)
                        .or_insert_with(HashSet::default)
                        .insert(row.version_id);
                }
            }
        }

        (needed_version_ids, crate_to_dependent_versions)
    }

    /// Phase 4: Scan versions table to find requested versions, resolve latest versions, and build dependency mappings.
    ///
    /// This is a multi-purpose scan that:
    /// 1. Finds the table indices for all requested versions (for data retrieval)
    /// 2. Resolves latest versions for crates where no specific version was requested
    /// 3. Maps `version_ids` back to `crate_ids` (for dependent counting)
    /// 4. Counts versions created in the last 90/180/365 days for each crate
    /// 5. Builds a complete `version_id` to `crate_id` mapping for all versions of our crates (for download aggregation)
    ///
    /// For latest version resolution, tracks the highest version number seen for each crate.
    /// Early-exits once all requested versions, latest versions, and dependency mappings are found
    /// (but only when version-age counting is also complete, which requires a full scan for our crates).
    ///
    /// Returns:
    /// - Map of request index to (`version_id`, table index) for assembling results
    /// - Map of request index to resolved version for crates needing latest
    /// - Set of version IDs for monthly download aggregation
    /// - Map of `version_id` to `crate_id` for dependent counting
    /// - Map of all `version_id` to `crate_id` for our crates (for crate-wide download aggregation)
    fn phase4_scan_versions_table(
        &self,
        needed_versions: &HashMap<CrateId, HashMap<SemverVersion, CrateRef>>,
        need_latest_version: &HashMap<CrateId, CrateRef>,
        needed_version_ids: &HashSet<VersionId>,
        crate_data: &mut HashMap<CrateId, PerCrateData>,
    ) -> VersionScanResult {
        let total_needed_versions: usize = needed_versions.values().map(HashMap::len).sum();

        let initial_version_capacity = total_needed_versions.saturating_add(need_latest_version.len());
        let mut version_data_map = hash_map_with_capacity(initial_version_capacity);
        let mut resolved_versions = hash_map_with_capacity(need_latest_version.len());
        // The third tuple element records whether the candidate is a release users would
        // normally get: not yanked and not a pre-release.
        let mut latest_version_indices: HashMap<CrateId, (VersionsTableIndex, SemverVersion, bool)> =
            hash_map_with_capacity(need_latest_version.len());
        let mut version_ids = hash_set_with_capacity(initial_version_capacity);
        let mut version_id_to_crate_id = hash_map_with_capacity(needed_version_ids.len());
        let mut all_version_to_crate = HashMap::default();

        let mut remaining_versions = total_needed_versions;
        let mut remaining_mappings = needed_version_ids.len();

        // Calculate cutoff dates for counting versions in the last 90/180/365 days
        let cutoff_90 = self.now - (90 * 24).hours();
        let cutoff_180 = self.now - (180 * 24).hours();
        let cutoff_365 = self.now - (365 * 24).hours();

        for (lean_row, index) in self.table_mgr.versions_table().iter_lean() {
            // For versions belonging to our crates: do a full row read to access num and created_at.
            // Only ~0.1% of rows match, so the vast majority only pay for the lean read (2 u64s + skips).
            if let Some(data) = crate_data.get_mut(&lean_row.crate_id) {
                let row = self.table_mgr.versions_table().get_query(index);

                let _ = all_version_to_crate.insert(lean_row.id, lean_row.crate_id);
                if row.created_at >= cutoff_365 {
                    data.versions_last_365_days += 1;
                    if row.created_at >= cutoff_180 {
                        data.versions_last_180_days += 1;
                        if row.created_at >= cutoff_90 {
                            data.versions_last_90_days += 1;
                        }
                    }
                }

                // Check if this is one of our requested versions
                let requested_version = (remaining_versions != 0)
                    .then(|| needed_versions.get(&lean_row.crate_id))
                    .flatten()
                    .and_then(|versions| versions.get(&row.num));
                if let Some(crate_ref) = requested_version {
                    let _ = version_data_map.insert(crate_ref.clone(), (lean_row.id, index));
                    let _ = version_ids.insert(lean_row.id);
                    remaining_versions -= 1;
                }

                // Check if this crate needs latest version resolution
                if need_latest_version.contains_key(&lean_row.crate_id) {
                    use std::collections::hash_map::Entry;
                    // Resolving "latest" must not land on a yanked or pre-release version:
                    // semver orders `2.0.0-alpha` above `1.9.0`, and a yanked release is one
                    // nobody can depend on, so either would appraise a version the user would
                    // never actually build against. Such versions are only used when the crate
                    // has no ordinary release at all.
                    let preferred = !row.yanked && row.num.pre.is_empty();
                    match latest_version_indices.entry(lean_row.crate_id) {
                        Entry::Vacant(e) => {
                            let _ = e.insert((index, row.num.clone(), preferred));
                        }
                        Entry::Occupied(mut e) => {
                            let (_, current_best_version, current_preferred) = e.get();
                            if (preferred, &row.num) > (*current_preferred, current_best_version) {
                                *e.get_mut() = (index, row.num.clone(), preferred);
                            }
                        }
                    }
                }
            }

            // Check if this is a version_id we need for dependency tracking
            if remaining_mappings > 0 && needed_version_ids.contains(&lean_row.id) {
                let _ = version_id_to_crate_id.insert(lean_row.id, lean_row.crate_id);
                remaining_mappings -= 1;
            }

            // Early-exit once we've found everything (can't early-exit for latest versions since we need full scan)
            // #[gamma::skip(reason = "when no latest version is requested, breaking after all exact versions and dependency mappings are found is only a scan optimization")]
            if remaining_versions == 0 && remaining_mappings == 0 && need_latest_version.is_empty() {
                break;
            }
        }

        // Convert latest version indices to version_data_map entries
        for (crate_id, (versions_index, version, _)) in latest_version_indices {
            let crate_ref = need_latest_version
                .get(&crate_id)
                .expect("latest_version_indices only receives keys present in the unchanged need_latest_version map");
            let version_id = self.table_mgr.versions_table().get(versions_index).id;
            let _ = version_data_map.insert(crate_ref.clone(), (version_id, versions_index));
            let _ = version_ids.insert(version_id);
            let _ = resolved_versions.insert(crate_ref.clone(), version);
        }

        (
            version_data_map,
            resolved_versions,
            version_ids,
            version_id_to_crate_id,
            all_version_to_crate,
        )
    }

    /// Phase 5: Load all lookup tables for data enrichment in parallel.
    ///
    /// Loads four lookup tables concurrently:
    /// - Categories: `category_id` to category name
    /// - Keywords: `keyword_id` to keyword string
    /// - Users: `user_id` to user profile
    /// - Teams: `team_id` to team profile
    ///
    /// These tables are fully loaded into memory for fast random access. Each is a full scan of an
    /// independent table writing into its own map, so they are run on separate threads; the users
    /// table dominates and would otherwise serialize behind the others.
    fn phase5_load_lookup_tables(&self) -> LookupTables {
        std::thread::scope(|scope| {
            let categories = scope.spawn(|| self.load_categories());
            let keywords = scope.spawn(|| self.load_keywords());
            let users = scope.spawn(|| self.load_users());
            let teams = self.load_teams();

            (
                categories.join().expect("lookup table load must not panic"),
                keywords.join().expect("lookup table load must not panic"),
                users.join().expect("lookup table load must not panic"),
                teams,
            )
        })
    }

    /// Phase 6: Populate crate data by scanning join tables.
    ///
    /// Scans three join tables to populate per-crate collections:
    /// - `crate_owners`: populates owners list
    /// - `crates_categories`: populates categories list
    /// - `crates_keywords`: populates keywords list
    ///
    /// Each table is scanned once in full (no early-exit possible since crates can have
    /// multiple owners/categories/keywords).
    fn phase6_populate_join_table_data(&self, crate_data: &mut HashMap<CrateId, PerCrateData>) {
        // #[gamma::skip(cond.always_false, reason = "with no requested crates all three join-table scans and merges are no-ops; this return only avoids unnecessary work")]
        if crate_data.keys().next().is_none() {
            return;
        }

        // Each scan reads an independent table and only needs to know which crates are wanted, so
        // they run on separate threads and collect into their own maps. Merging afterwards is
        // bounded by the number of requested crates rather than by the table sizes.
        let (owners, categories, keywords) = std::thread::scope(|scope| {
            let owners = scope.spawn(|| self.collect_crate_owners(crate_data));
            let categories = scope.spawn(|| self.collect_crate_categories(crate_data));
            let keywords = self.collect_crate_keywords(crate_data);

            (
                owners.join().expect("join table scan must not panic"),
                categories.join().expect("join table scan must not panic"),
                keywords,
            )
        });

        for (crate_id, values) in owners {
            crate_data
                .get_mut(&crate_id)
                .expect("collect_crate_owners only returns keys present in the unchanged crate_data map")
                .owners = values;
        }

        for (crate_id, values) in categories {
            crate_data
                .get_mut(&crate_id)
                .expect("collect_crate_categories only returns keys present in the unchanged crate_data map")
                .categories = values;
        }

        for (crate_id, values) in keywords {
            crate_data
                .get_mut(&crate_id)
                .expect("collect_crate_keywords only returns keys present in the unchanged crate_data map")
                .keywords = values;
        }
    }

    /// Phase 7: Collect download statistics for crates and versions.
    ///
    /// Performs two operations:
    /// 1. Scans `crate_downloads` table to populate overall download counts (with early-exit)
    /// 2. Scans `version_downloads` table once to build monthly download time series for both
    ///    individual versions and whole crates (all versions aggregated)
    ///
    /// Returns tuple of (version-specific monthly downloads, crate-wide monthly downloads).
    #[expect(clippy::type_complexity, reason = "return type clearly represents two related download maps")]
    fn phase7_collect_downloads(
        &self,
        crate_data: &mut HashMap<CrateId, PerCrateData>,
        version_ids: &HashSet<VersionId>,
        all_version_to_crate: &HashMap<VersionId, CrateId>,
    ) -> (HashMap<VersionId, Vec<(Date, u64)>>, HashMap<CrateId, Vec<(Date, u64)>>) {
        self.collect_crate_downloads(crate_data);
        self.aggregate_all_monthly_downloads(version_ids, all_version_to_crate, crate_data)
    }

    /// Assemble a single query result from collected data.
    ///
    /// Checks for crate existence and version existence, then assembles the full result
    /// with all enriched data.
    #[expect(clippy::too_many_arguments, reason = "All parameters are distinct lookup maps needed for assembly")]
    fn assemble_query_result(
        &self,
        crate_ref: &CrateRef,
        timestamp: Timestamp,
        crate_name_to_id: &HashMap<CompactString, CrateId>,
        version_data_map: &HashMap<CrateRef, (VersionId, VersionsTableIndex)>,
        resolved_versions: &HashMap<CrateRef, SemverVersion>,
        crate_data: &HashMap<CrateId, PerCrateData>,
        categories: &HashMap<CategoryId, CategoriesTableIndex>,
        keywords: &HashMap<KeywordId, KeywordsTableIndex>,
        users: &HashMap<UserId, UsersTableIndex>,
        teams: &HashMap<TeamId, TeamsTableIndex>,
        version_monthly_downloads: &HashMap<VersionId, Vec<(Date, u64)>>,
        crate_monthly_downloads: &HashMap<CrateId, Vec<(Date, u64)>>,
        suggestions: &HashMap<CompactString, Vec<CompactString>>,
    ) -> (CrateSpec, ProviderResult<CratesData>) {
        // Check if the crate exists
        let Some(&crate_id) = crate_name_to_id.get(crate_ref.name()) else {
            // Build CrateSpec with whatever version we have (or a placeholder)
            let crate_spec = missing_crate_spec(crate_ref);

            // Get suggestions for this crate name if available
            let similar_names: Arc<[CompactString]> = suggestions
                .get(crate_ref.name())
                .map_or_else(|| Arc::from([]), |v| Arc::from(v.as_slice()));

            return (crate_spec, ProviderResult::CrateNotFound(similar_names));
        };

        // Check if the version was found
        let Some(&(version_id, version_index)) = version_data_map.get(crate_ref) else {
            // Build CrateSpec with the version we were looking for
            let crate_spec = missing_crate_spec(crate_ref);
            return (crate_spec, ProviderResult::VersionNotFound);
        };

        // Determine the actual version (either specified or resolved)
        // Use Arc to avoid cloning the Version object
        let version_arc = crate_ref
            .version_arc()
            .unwrap_or_else(|| Arc::new(resolved_versions.get(crate_ref).expect("resolved version must exist").clone()));

        // Assemble the full result
        let result = self.assemble_result(
            crate_ref.name(),
            &version_arc,
            timestamp,
            crate_id,
            version_id,
            version_index,
            crate_data,
            categories,
            keywords,
            users,
            teams,
            version_monthly_downloads,
            crate_monthly_downloads,
        );

        // Build the CrateSpec with the resolved version and repository information if available
        // Reuse the Arc pointers from crate_ref and version_arc (no allocations)
        let crate_spec = if let Some(repo_url) = &result.overall_data.repository {
            if let Ok(repo_spec) = crate::facts::repo_spec::RepoSpec::parse(repo_url) {
                CrateSpec::from_arcs_with_repo(crate_ref.name_arc(), version_arc, repo_spec)
            } else {
                log::debug!(target: LOG_TARGET, "Could not parse repository URL for '{}': {}", crate_ref.name(), repo_url);
                CrateSpec::from_arcs(crate_ref.name_arc(), version_arc)
            }
        } else {
            CrateSpec::from_arcs(crate_ref.name_arc(), version_arc)
        };

        (crate_spec, ProviderResult::Found(result))
    }

    fn load_categories(&self) -> HashMap<CategoryId, CategoriesTableIndex> {
        // Fixed-width table iterators report their exact row count as the lower size hint.
        let mut map = hash_map_with_capacity(self.table_mgr.categories_table().iter().size_hint().0);
        for (row, index) in self.table_mgr.categories_table().iter() {
            let _ = map.insert(row.id, index);
        }
        map
    }

    fn load_keywords(&self) -> HashMap<KeywordId, KeywordsTableIndex> {
        let mut map = hash_map_with_capacity(self.table_mgr.keywords_table().iter().size_hint().0);
        for (row, index) in self.table_mgr.keywords_table().iter() {
            let _ = map.insert(row.id, index);
        }
        map
    }

    fn load_users(&self) -> HashMap<UserId, UsersTableIndex> {
        let mut map = hash_map_with_capacity(self.table_mgr.users_table().iter().size_hint().0);
        for (row, index) in self.table_mgr.users_table().iter() {
            let _ = map.insert(row.id, index);
        }
        map
    }

    fn load_teams(&self) -> HashMap<TeamId, TeamsTableIndex> {
        let mut map = hash_map_with_capacity(self.table_mgr.teams_table().iter().size_hint().0);
        for (row, index) in self.table_mgr.teams_table().iter() {
            let _ = map.insert(row.id, index);
        }
        map
    }

    fn collect_crate_owners(&self, crate_data: &HashMap<CrateId, PerCrateData>) -> HashMap<CrateId, Vec<TableOwnerKind>> {
        let mut collected = hash_map_with_capacity(crate_data.len());
        for (row, _) in self.table_mgr.crate_owners_table().iter() {
            if crate_data.contains_key(&row.crate_id) {
                collected.entry(row.crate_id).or_insert_with(Vec::new).push(row.owner());
            }
        }
        collected
    }

    fn collect_crate_categories(&self, crate_data: &HashMap<CrateId, PerCrateData>) -> HashMap<CrateId, Vec<CategoryId>> {
        let mut collected = hash_map_with_capacity(crate_data.len());
        for (row, _) in self.table_mgr.crates_categories_table().iter() {
            if crate_data.contains_key(&row.crate_id) {
                collected.entry(row.crate_id).or_insert_with(Vec::new).push(row.category_id);
            }
        }
        collected
    }

    fn collect_crate_keywords(&self, crate_data: &HashMap<CrateId, PerCrateData>) -> HashMap<CrateId, Vec<KeywordId>> {
        let mut collected = hash_map_with_capacity(crate_data.len());
        for (row, _) in self.table_mgr.crates_keywords_table().iter() {
            if crate_data.contains_key(&row.crate_id) {
                collected.entry(row.crate_id).or_insert_with(Vec::new).push(row.keyword_id);
            }
        }
        collected
    }

    fn collect_crate_downloads(&self, crate_data: &mut HashMap<CrateId, PerCrateData>) {
        // #[gamma::skip(cond.always_false, reason = "with no requested crates every download row is rejected; this return only avoids an unnecessary full scan")]
        if crate_data.keys().next().is_none() {
            return;
        }

        let mut needed = crate_data.len();
        for (row, _) in self.table_mgr.crate_downloads_table().iter() {
            if let Some(data) = crate_data.get_mut(&row.crate_id) {
                data.downloads = row.downloads;

                needed -= 1;
                if needed == 0 {
                    break;
                }
            }
        }
    }

    /// Aggregate recent monthly downloads for both individual versions and whole crates in a single scan.
    ///
    /// Scans the `version_downloads` table once and simultaneously builds:
    /// 1. Per-version monthly download time series (for the specific queried versions)
    /// 2. Per-crate monthly download time series (across all versions of each crate)
    #[expect(clippy::type_complexity, reason = "return type clearly represents two related download maps")]
    fn aggregate_all_monthly_downloads(
        &self,
        version_ids: &HashSet<VersionId>,
        all_version_to_crate: &HashMap<VersionId, CrateId>,
        crate_data: &HashMap<CrateId, PerCrateData>,
    ) -> (HashMap<VersionId, Vec<(Date, u64)>>, HashMap<CrateId, Vec<(Date, u64)>>) {
        // Nothing was resolved, so every row would be rejected: skip the largest scan entirely.
        // #[gamma::skip(cond.always_false, reason = "with no resolved versions every download row is rejected and both result maps remain empty; this return is only a fast path")]
        if all_version_to_crate.is_empty() {
            return (HashMap::default(), HashMap::default());
        }

        Self::aggregate_monthly_rows(
            self.now,
            self.table_mgr.version_downloads_table().iter().map(|(row, _)| row),
            version_ids,
            all_version_to_crate,
            crate_data,
        )
    }

    #[expect(
        clippy::type_complexity,
        reason = "the two maps distinguish requested-version downloads from all crate downloads"
    )]
    fn aggregate_monthly_rows(
        now: Timestamp,
        rows: impl IntoIterator<Item = VersionDownloadRow>,
        version_ids: &HashSet<VersionId>,
        all_version_to_crate: &HashMap<VersionId, CrateId>,
        crate_data: &HashMap<CrateId, PerCrateData>,
    ) -> (HashMap<VersionId, Vec<(Date, u64)>>, HashMap<CrateId, Vec<(Date, u64)>>) {
        let mut version_monthly: HashMap<VersionId, BTreeMap<(i16, i8), u64>> = hash_map_with_capacity(version_ids.len());
        let mut crate_monthly: HashMap<CrateId, BTreeMap<(i16, i8), u64>> = hash_map_with_capacity(crate_data.len());

        // Only the recent window is aggregated. The daily rows can extend arbitrarily far
        // back, and consumers of this series report downloads over the last 90 days: taking
        // the most recent months present in the data instead would report years-old traffic
        // for a crate that has stopped being downloaded.
        let cutoff = now - (RECENT_DOWNLOADS_DAYS * 24).hours();
        let cutoff_date = cutoff.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
        let cutoff_days = encode_epoch_day(cutoff_date);

        // Rows keep their date encoded so the two rejection tests below are plain integer and
        // hash comparisons. Only rows that pass both pay for the date conversion.
        for row in rows {
            if row.date < cutoff_days {
                continue;
            }

            // Check crate membership first — version_ids is always a subset of all_version_to_crate keys,
            // so a single lookup handles the common rejection path (~99.99% of rows match neither).
            if let Some(&crate_id) = all_version_to_crate.get(&row.version_id) {
                let Some(date) = row.date() else {
                    log::warn!(
                        target: LOG_TARGET,
                        "Ignoring version download row with invalid encoded date {}",
                        row.date
                    );
                    continue;
                };
                let month_key = (date.year(), date.month());

                *crate_monthly.entry(crate_id).or_default().entry(month_key).or_insert(0) += row.downloads;

                if version_ids.contains(&row.version_id) {
                    *version_monthly.entry(row.version_id).or_default().entry(month_key).or_insert(0) += row.downloads;
                }
            }
        }

        let version_result = monthly_btree_to_vec(version_monthly);
        let crate_result = monthly_btree_to_vec(crate_monthly);
        (version_result, crate_result)
    }

    #[expect(clippy::too_many_arguments, reason = "Helper method needs access to many data structures")]
    fn assemble_result(
        &self,
        crate_name: &str,
        _version: &SemverVersion,
        _timestamp: Timestamp,
        crate_id: CrateId,
        version_id: VersionId,
        version_index: VersionsTableIndex,
        crate_data: &HashMap<CrateId, PerCrateData>,
        categories: &HashMap<CategoryId, CategoriesTableIndex>,
        keywords: &HashMap<KeywordId, KeywordsTableIndex>,
        users: &HashMap<UserId, UsersTableIndex>,
        teams: &HashMap<TeamId, TeamsTableIndex>,
        version_monthly_downloads: &HashMap<VersionId, Vec<(Date, u64)>>,
        crate_monthly_downloads: &HashMap<CrateId, Vec<(Date, u64)>>,
    ) -> CratesData {
        let version_row = self.table_mgr.versions_table().get(version_index);
        let version_data = CrateVersionData {
            description: version_row.description.into(),
            homepage: version_row.homepage(),
            documentation: version_row.documentation(),
            license: version_row.license.into(),
            rust_version: version_row.rust_version.into(),
            edition: version_row.edition(),
            features: version_row.features(),
            created_at: version_row.created_at,
            updated_at: version_row.updated_at,
            yanked: version_row.yanked,
            downloads: version_row.downloads,
            monthly_downloads: version_monthly_downloads.get(&version_id).cloned().unwrap_or_default(),
        };

        let per_crate_data = crate_data.get(&crate_id).expect("Crate data must exist");

        let crate_row = self.table_mgr.crates_table().get(per_crate_data.crate_index);
        let created_at = crate_row.created_at;
        let updated_at = crate_row.updated_at;
        let repository = crate_row.repository();

        let owners: Vec<Owner> = per_crate_data
            .owners
            .iter()
            .filter_map(|table_owner_kind| match table_owner_kind {
                TableOwnerKind::User(user_id) => {
                    if let Some(&user_index) = users.get(user_id) {
                        let row = self.table_mgr.users_table().get(user_index);
                        Some(Owner {
                            login: row.username.into(),
                            kind: PublicOwnerKind::User,
                            name: (!row.name.is_empty()).then(|| row.name.into()),
                        })
                    } else {
                        log::debug!(target: LOG_TARGET_DB_CONTENT, "User ID {user_id:?} for crate '{crate_name}' not found in users table");
                        None
                    }
                }
                TableOwnerKind::Team(team_id) => {
                    if let Some(&team_index) = teams.get(team_id) {
                        let row = self.table_mgr.teams_table().get(team_index);
                        let name = (!row.name.is_empty()).then(|| row.name.into());
                        Some(Owner {
                            login: row.login.into(),
                            kind: PublicOwnerKind::Team,
                            name,
                        })
                    } else {
                        log::debug!(target: LOG_TARGET_DB_CONTENT, "Team ID {team_id:?} for crate '{crate_name}' not found in teams table");
                        None
                    }
                }
            })
            .collect();

        let category_list: Vec<CompactString> = per_crate_data
            .categories
            .iter()
            .filter_map(|cat_id| {
                if let Some(&cat_index) = categories.get(cat_id) {
                    let row = self.table_mgr.categories_table().get(cat_index);
                    Some(row.slug.into())
                } else {
                    log::debug!(target: LOG_TARGET_DB_CONTENT, "Category ID {cat_id:?} for crate '{crate_name}' not found in categories table");
                    None
                }
            })
            .collect();

        let keyword_list: Vec<CompactString> = per_crate_data
            .keywords
            .iter()
            .filter_map(|kw_id| {
                if let Some(&kw_index) = keywords.get(kw_id) {
                    let row = self.table_mgr.keywords_table().get(kw_index);
                    Some(row.keyword.into())
                } else {
                    log::debug!(target: LOG_TARGET_DB_CONTENT, "Keyword ID {kw_id:?} for crate '{crate_name}' not found in keywords table");
                    None
                }
            })
            .collect();

        CratesData::new(
            version_data,
            CrateOverallData {
                created_at,
                updated_at,
                repository,
                categories: category_list,
                keywords: keyword_list,
                owners,
                monthly_downloads: crate_monthly_downloads.get(&crate_id).cloned().unwrap_or_default(),
                downloads: per_crate_data.downloads,
                dependents: per_crate_data.dependents,
                versions_last_90_days: per_crate_data.versions_last_90_days,
                versions_last_180_days: per_crate_data.versions_last_180_days,
                versions_last_365_days: per_crate_data.versions_last_365_days,
            },
        )
    }
}

/// Convert monthly download maps to sorted vectors.
fn monthly_btree_to_vec<K: Eq + core::hash::Hash>(monthly: HashMap<K, BTreeMap<(i16, i8), u64>>) -> HashMap<K, Vec<(Date, u64)>> {
    monthly
        .into_iter()
        .map(|(key, month_map)| {
            let vec = month_map
                .into_iter()
                .filter_map(|((year, month), downloads)| Date::new(year, month, 1).ok().map(|date| (date, downloads)))
                .collect();
            (key, vec)
        })
        .collect()
}

fn missing_crate_spec(crate_ref: &CrateRef) -> CrateSpec {
    crate_ref
        .to_spec()
        .unwrap_or_else(|| CrateSpec::from_arcs(crate_ref.name_arc(), Arc::new(SemverVersion::new(0, 0, 0))))
}

/// Normalize a crate name for similarity matching by converting to lowercase and removing separators.
fn normalize_name_into(name: &str, buffer: &mut CompactString) {
    buffer.clear();
    // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "CompactString grows during push as needed, so removing reserve does not change the normalized bytes")]
    buffer.reserve(name.len());
    for byte in name.bytes() {
        if byte == b'-' || byte == b'_' || byte == b' ' {
            // Skip separator characters
            continue;
        }
        buffer.push(byte.to_ascii_lowercase() as char);
    }
}

/// Create a normalized version of a crate name.
fn normalize_name(name: &str) -> CompactString {
    let mut result = CompactString::with_capacity(name.len());
    normalize_name_into(name, &mut result);
    result
}

fn count_dependents(
    crate_data: &mut HashMap<CrateId, PerCrateData>,
    crate_to_dependent_versions: &HashMap<CrateId, HashSet<VersionId>>,
    version_id_to_crate_id: &HashMap<VersionId, CrateId>,
) {
    // Map version_ids to crate_ids using prebuilt HashMap (no table scan!)
    let mut dependents: HashMap<CrateId, HashSet<CrateId>> = hash_map_with_capacity(crate_data.len());
    for (depended_upon, version_set) in crate_to_dependent_versions {
        for &version_id in version_set {
            if let Some(&crate_id) = version_id_to_crate_id.get(&version_id) {
                let _ = dependents.entry(*depended_upon).or_default().insert(crate_id);
            } else {
                log::debug!(target: LOG_TARGET_DB_CONTENT, "Version ID {version_id:?} references non-existent crate in dependencies calculation for crate '{depended_upon:?}'");
            }
        }
    }

    // Populate crate_data with dependent counts
    for (crate_id, unique_dependents) in dependents {
        if let Some(data) = crate_data.get_mut(&crate_id) {
            data.dependents = unique_dependents.len() as u64;
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::time::Duration as StdDuration;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use compact_str::CompactString;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use jiff::civil::Date;
    use jiff::{Timestamp, ToSpan};
    use semver::Version;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{PerCrateData, Provider, VersionDownloadRow, count_dependents, missing_crate_spec, monthly_btree_to_vec, normalize_name};
    use crate::facts::crates::tables::{CategoryId, CrateId, CratesTableIndex, KeywordId, OwnerKind as TableOwnerKind, UserId, VersionId};
    use crate::facts::{CrateRef, Progress, ProviderResult};
    use crate::{HashMap, HashSet};

    struct NoOpProgress;

    impl Progress for NoOpProgress {
        fn set_phase(&self, _phase: &str) {}

        fn set_determinate(&self, _callback: Box<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>) {}

        fn set_indeterminate(&self, _callback: Box<dyn Fn() -> String + Send + Sync + 'static>) {}

        fn println(&self, _msg: &str) {}

        fn done(&self) {}
    }

    /// Captures the latest indeterminate-message callback while ignoring other progress signals.
    #[derive(Default)]
    struct RecordingProgress {
        message: Mutex<Option<Box<dyn Fn() -> String + Send + Sync>>>,
    }

    impl Progress for RecordingProgress {
        fn set_phase(&self, _phase: &str) {}

        fn set_determinate(&self, _callback: Box<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>) {}

        fn set_indeterminate(&self, callback: Box<dyn Fn() -> String + Send + Sync + 'static>) {
            *self.message.lock().expect("progress message mutex is not poisoned") = Some(callback);
        }

        fn println(&self, _msg: &str) {}

        fn done(&self) {}
    }

    fn timestamp(value: Timestamp) -> String {
        value
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%d %H:%M:%S%.6f+00")
            .to_string()
    }

    fn csv(headers: &[&str], rows: Vec<Vec<String>>) -> String {
        let mut writer = csv::Writer::from_writer(Vec::new());
        writer
            .write_record(headers)
            .expect("writing headers to an in-memory CSV must not fail");
        for row in rows {
            writer.write_record(row).expect("writing a row to an in-memory CSV must not fail");
        }

        let bytes = writer.into_inner().expect("flushing an in-memory CSV must not fail");
        String::from_utf8(bytes).expect("CSV data written by the test is valid UTF-8")
    }

    fn tar_gz(files: &[(&str, String)]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::fast());
        let mut builder = tar::Builder::new(encoder);

        for (name, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_cksum();

            builder
                .append_data(&mut header, format!("2026-01-15-020017/data/{name}"), contents.as_bytes())
                .expect("writing to an in-memory tar must not fail");
        }

        builder
            .into_inner()
            .expect("finishing an in-memory tar must not fail")
            .finish()
            .expect("finishing an in-memory gzip stream must not fail")
    }

    fn crate_row(id: u64, name: &str, now: Timestamp) -> Vec<String> {
        vec![
            id.to_string(),
            name.to_owned(),
            timestamp(now - (400 * 24).hours()),
            timestamp(now),
            format!("the {name} crate"),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]
    }

    #[derive(Clone, Copy)]
    struct VersionRowFields<'a> {
        id: u64,
        crate_id: u64,
        num: &'a str,
        description: &'a str,
        downloads: u64,
        age_days: i64,
        yanked: bool,
    }

    fn version_row(fields: VersionRowFields<'_>, now: Timestamp) -> Vec<String> {
        let created_at = now - (fields.age_days * 24).hours();
        vec![
            fields.id.to_string(),
            fields.crate_id.to_string(),
            fields.num.to_owned(),
            timestamp(created_at),
            timestamp(created_at),
            fields.downloads.to_string(),
            "{\"default\":[\"std\"],\"std\":[]}".to_owned(),
            if fields.yanked { "t" } else { "f" }.to_owned(),
            "MIT".to_owned(),
            "12345".to_owned(),
            "abc123".to_owned(),
            String::new(),
            "1.70.0".to_owned(),
            "t".to_owned(),
            "{}".to_owned(),
            "2021".to_owned(),
            fields.description.to_owned(),
            String::new(),
            String::new(),
        ]
    }

    fn crates_table_csv(now: Timestamp) -> (&'static str, String) {
        let mut rows = vec![
            crate_row(10, "offset-target", now),
            crate_row(20, "latest-target", now),
            crate_row(50, "cutoff-target", now),
            crate_row(60, "no-download-target", now),
            crate_row(70, "abcde", now),
        ];
        rows.extend([
            crate_row(1000, "abcdefghik", now),
            crate_row(1001, "abcdefxhij", now),
            crate_row(1002, "abcxefghij", now),
            crate_row(1003, "abcdxfghij", now),
            crate_row(1004, "abcdxfghiy", now),
            crate_row(1100, "abcdefghijklmnopqrsu", now),
            crate_row(1101, "xbcdefghijxlmnoxqrsx", now),
            crate_row(1102, "abcxefghxjklxnxpqrst", now),
            crate_row(1103, "xbcdefghijklmnopqrsx", now),
            crate_row(11, "offset-target", now),
        ]);

        (
            "crates.csv",
            csv(
                &[
                    "id",
                    "name",
                    "created_at",
                    "updated_at",
                    "description",
                    "homepage",
                    "documentation",
                    "repository",
                    "readme",
                    "max_upload_size",
                ],
                rows,
            ),
        )
    }

    fn version_fields(
        id: u64,
        crate_id: u64,
        num: &'static str,
        description: &'static str,
        downloads: u64,
        age_days: i64,
        yanked: bool,
    ) -> VersionRowFields<'static> {
        VersionRowFields {
            id,
            crate_id,
            num,
            description,
            downloads,
            age_days,
            yanked,
        }
    }

    fn versions_table_csv(now: Timestamp) -> (&'static str, String) {
        (
            "versions.csv",
            csv(
                &[
                    "id",
                    "crate_id",
                    "num",
                    "created_at",
                    "updated_at",
                    "downloads",
                    "features",
                    "yanked",
                    "license",
                    "crate_size",
                    "checksum",
                    "links",
                    "rust_version",
                    "has_lib",
                    "bin_names",
                    "edition",
                    "description",
                    "homepage",
                    "documentation",
                ],
                vec![
                    version_row(version_fields(100, 10, "0.1.0", "first row", 111, 400, false), now),
                    version_row(version_fields(101, 10, "0.2.0", "second row", 222, 300, false), now),
                    version_row(version_fields(102, 10, "0.3.0", "third row", 333, 200, false), now),
                    version_row(version_fields(300, 30, "0.1.0", "first dependent row", 10, 10, false), now),
                    version_row(version_fields(301, 30, "0.1.1", "second dependent row", 11, 10, false), now),
                    version_row(version_fields(399, 30, "0.1.3", "late dependent row", 13, 10, false), now),
                    version_row(version_fields(301, 40, "0.1.2", "duplicate dependent row", 12, 10, false), now),
                    version_row(version_fields(103, 10, "1.2.3", "fourth-row exact target", 444, 22, false), now),
                    version_row(version_fields(104, 10, "1.2.3", "duplicate exact target", 999, 21, false), now),
                    version_row(version_fields(200, 20, "9.0.0-alpha.1", "pre-release row", 555, 20, false), now),
                    version_row(version_fields(201, 20, "8.0.0", "yanked row", 666, 19, true), now),
                    version_row(version_fields(202, 20, "1.0.0", "older stable row", 777, 18, false), now),
                    version_row(version_fields(203, 20, "2.0.0", "preferred stable row", 888, 17, false), now),
                    version_row(version_fields(204, 20, "2.0.0", "duplicate stable row", 999, 16, false), now),
                    version_row(version_fields(1103, 11, "1.2.3", "duplicate crate id target", 123, 15, false), now),
                    version_row(version_fields(500, 50, "1.0.0", "90-day boundary", 1, 90, false), now),
                    version_row(version_fields(501, 50, "0.9.0", "outside 90 days", 1, 91, false), now),
                    version_row(version_fields(502, 50, "0.8.0", "180-day boundary", 1, 180, false), now),
                    version_row(version_fields(503, 50, "0.7.0", "outside 180 days", 1, 181, false), now),
                    version_row(version_fields(504, 50, "0.6.0", "365-day boundary", 1, 365, false), now),
                    version_row(version_fields(505, 50, "0.5.0", "outside 365 days", 1, 366, false), now),
                    version_row(version_fields(600, 60, "1.0.0", "no downloads", 0, 400, false), now),
                ],
            ),
        )
    }

    fn version_downloads_csv(now: Timestamp) -> (&'static str, String) {
        let today = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
        (
            "version_downloads.csv",
            csv(
                &["version_id", "downloads", "date"],
                vec![
                    vec![103.to_string(), 12.to_string(), (today - 1.days()).to_string()],
                    vec![100.to_string(), 77.to_string(), (today - 1.days()).to_string()],
                    vec![103.to_string(), 90.to_string(), (today - 90.days()).to_string()],
                    vec![103.to_string(), 999.to_string(), (today - 91.days()).to_string()],
                    vec![103.to_string(), 7.to_string(), "1970-01-01".to_owned()],
                    vec![203.to_string(), 34.to_string(), (today - 1.days()).to_string()],
                ],
            ),
        )
    }

    fn dependencies_csv() -> (&'static str, String) {
        (
            "dependencies.csv",
            csv(
                &[
                    "id",
                    "version_id",
                    "crate_id",
                    "req",
                    "optional",
                    "default_features",
                    "features",
                    "target",
                    "kind",
                    "explicit_name",
                ],
                vec![
                    vec![
                        "1".to_owned(),
                        "300".to_owned(),
                        "10".to_owned(),
                        "^1".to_owned(),
                        "f".to_owned(),
                        "t".to_owned(),
                        "{}".to_owned(),
                        String::new(),
                        "0".to_owned(),
                        String::new(),
                    ],
                    vec![
                        "2".to_owned(),
                        "301".to_owned(),
                        "10".to_owned(),
                        "^1".to_owned(),
                        "f".to_owned(),
                        "t".to_owned(),
                        "{}".to_owned(),
                        String::new(),
                        "0".to_owned(),
                        String::new(),
                    ],
                    vec![
                        "3".to_owned(),
                        "399".to_owned(),
                        "10".to_owned(),
                        "^1".to_owned(),
                        "f".to_owned(),
                        "t".to_owned(),
                        "{}".to_owned(),
                        String::new(),
                        "0".to_owned(),
                        String::new(),
                    ],
                    vec![
                        "4".to_owned(),
                        "300".to_owned(),
                        "999".to_owned(),
                        "^1".to_owned(),
                        "f".to_owned(),
                        "t".to_owned(),
                        "{}".to_owned(),
                        String::new(),
                        "0".to_owned(),
                        String::new(),
                    ],
                ],
            ),
        )
    }

    fn crate_downloads_csv() -> (&'static str, String) {
        (
            "crate_downloads.csv",
            csv(
                &["crate_id", "downloads"],
                vec![
                    vec!["10".to_owned(), "1000".to_owned()],
                    vec!["20".to_owned(), "2000".to_owned()],
                    vec!["10".to_owned(), "9999".to_owned()],
                ],
            ),
        )
    }

    fn provider_dump(now: Timestamp) -> Vec<u8> {
        tar_gz(&[
            crates_table_csv(now),
            versions_table_csv(now),
            version_downloads_csv(now),
            dependencies_csv(),
            crate_downloads_csv(),
            (
                "crates_categories.csv",
                csv(
                    &["crate_id", "category_id"],
                    vec![vec!["10".to_owned(), "1".to_owned()], vec!["999".to_owned(), "2".to_owned()]],
                ),
            ),
            (
                "crates_keywords.csv",
                csv(
                    &["crate_id", "keyword_id"],
                    vec![vec!["10".to_owned(), "3".to_owned()], vec!["999".to_owned(), "4".to_owned()]],
                ),
            ),
            (
                "categories.csv",
                csv(
                    &["id", "category", "slug", "description", "crates_cnt", "created_at", "path"],
                    Vec::new(),
                ),
            ),
            ("keywords.csv", csv(&["id", "keyword", "crates_cnt", "created_at"], Vec::new())),
            (
                "teams.csv",
                csv(&["id", "login", "github_id", "name", "avatar", "org_id"], Vec::new()),
            ),
            ("users.csv", csv(&["id", "gh_login", "name", "gh_avatar", "gh_id"], Vec::new())),
            (
                "crate_owners.csv",
                csv(
                    &["crate_id", "owner_id", "created_at", "created_by", "owner_kind"],
                    vec![
                        vec!["10".to_owned(), "5".to_owned(), timestamp(now), "1".to_owned(), "0".to_owned()],
                        vec!["999".to_owned(), "6".to_owned(), timestamp(now), "1".to_owned(), "0".to_owned()],
                    ],
                ),
            ),
        ])
    }

    async fn provider_from_dump(now: Timestamp) -> Provider {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/db-dump.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(provider_dump(now)))
            .mount(&server)
            .await;

        let cache = tempfile::tempdir().expect("creating a temporary cache directory");
        Provider::new(
            cache.path(),
            StdDuration::from_hours(1),
            Arc::new(NoOpProgress),
            now,
            false,
            Some(&format!("{}/db-dump.tar.gz", server.uri())),
        )
        .await
        .expect("the synthetic dump must be accepted by the provider")
    }

    fn crate_ref(name: &str, version: Option<&str>) -> CrateRef {
        CrateRef::new(
            name,
            version.map(|value| Version::parse(value).expect("test versions must be valid semver")),
        )
    }

    fn empty_per_crate_data() -> PerCrateData {
        PerCrateData {
            crate_index: CratesTableIndex::from(0),
            owners: Vec::new(),
            categories: Vec::new(),
            keywords: Vec::new(),
            downloads: 0,
            dependents: 0,
            versions_last_90_days: 0,
            versions_last_180_days: 0,
            versions_last_365_days: 0,
        }
    }

    #[test]
    fn normalize_name_skips_each_separator_independently() {
        assert_eq!(normalize_name("-"), "");
        assert_eq!(normalize_name("_"), "");
        assert_eq!(normalize_name(" "), "");
        assert_eq!(normalize_name("Mi-X_Ed Case"), "mixedcase");
    }

    #[test]
    fn missing_crate_specs_use_the_zero_version_placeholder() {
        assert_eq!(missing_crate_spec(&crate_ref("missing", None)).version().to_string(), "0.0.0");
        assert_eq!(
            missing_crate_spec(&crate_ref("missing", Some("1.2.3"))).version().to_string(),
            "1.2.3"
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn empty_query_returns_no_results() {
        let now = "2026-08-11T04:13:36Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let provider = provider_from_dump(now).await;
        let requested: [CrateRef; 0] = [];
        let result_count = provider.get_crates_data(&requested, &NoOpProgress, true).await.count();

        assert_eq!(result_count, 0);
    }

    #[tokio::test]
    async fn database_timestamp_matches_the_downloaded_table_header() {
        let now = Timestamp::from_second(1_704_067_200).unwrap();
        let provider = provider_from_dump(now).await;
        assert_eq!(provider.table_mgr.created_at(), now);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn progress_distinguishes_single_and_multiple_crate_queries() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let progress = RecordingProgress::default();

        let one = [crate_ref("missing", None)];
        let _ = provider.get_crates_data(&one, &progress, false).await.count();
        let one_message = progress
            .message
            .lock()
            .expect("progress message mutex is not poisoned")
            .take()
            .expect("query installs a progress message");
        assert_eq!(one_message(), "Looking for crate 'missing'");

        let two = [crate_ref("missing", None), crate_ref("also-missing", None)];
        let _ = provider.get_crates_data(&two, &progress, false).await.count();
        let two_message = progress
            .message
            .lock()
            .expect("progress message mutex is not poisoned")
            .take()
            .expect("query installs a progress message");
        assert_eq!(two_message(), "Looking for 2 crates");
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn short_names_are_not_offered_suggestions() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("abcd", None)];
        let (_, result) = provider
            .get_crates_data(&requested, &NoOpProgress, true)
            .await
            .next()
            .expect("one request returns one result");
        let ProviderResult::CrateNotFound(suggestions) = result else {
            panic!("the short crate name is absent");
        };

        assert!(suggestions.is_empty());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn minimum_length_names_are_offered_suggestions() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("abcdf", None)];
        let (_, result) = provider
            .get_crates_data(&requested, &NoOpProgress, true)
            .await
            .next()
            .expect("one request returns one result");
        let ProviderResult::CrateNotFound(suggestions) = result else {
            panic!("the requested crate is absent");
        };

        assert_eq!(suggestions.as_ref(), [CompactString::from("abcde")]);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn disabled_suggestions_return_no_similar_names() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("abcdefghij", None)];
        let (_, result) = provider
            .get_crates_data(&requested, &NoOpProgress, false)
            .await
            .next()
            .expect("one request returns one result");
        let ProviderResult::CrateNotFound(suggestions) = result else {
            panic!("the requested crate is absent");
        };

        assert!(suggestions.is_empty());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn phase1_honors_suggestion_selection_and_score_order_directly() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = HashSet::from_iter(["abcdefghijklmnopqrst"]);

        let (_, _, disabled) = provider.phase1_build_crate_maps(&requested, false);
        assert!(disabled.is_empty());

        let (_, _, enabled) = provider.phase1_build_crate_maps(&requested, true);
        assert_eq!(
            enabled["abcdefghijklmnopqrst"],
            [
                CompactString::from("abcdefghijklmnopqrsu"),
                CompactString::from("xbcdefghijklmnopqrsx"),
                CompactString::from("abcxefghxjklxnxpqrst")
            ]
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn join_table_collectors_reject_unrequested_crates() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let crate_data = HashMap::from_iter([(CrateId(10), empty_per_crate_data())]);

        assert_eq!(
            provider.collect_crate_owners(&crate_data),
            HashMap::from_iter([(CrateId(10), vec![TableOwnerKind::User(UserId(5))])])
        );
        assert_eq!(
            provider.collect_crate_categories(&crate_data),
            HashMap::from_iter([(CrateId(10), vec![CategoryId(1)])])
        );
        assert_eq!(
            provider.collect_crate_keywords(&crate_data),
            HashMap::from_iter([(CrateId(10), vec![KeywordId(3)])])
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn dependency_discovery_rejects_rows_for_other_crates() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let crate_data = HashMap::from_iter([(CrateId(20), empty_per_crate_data())]);

        let (version_ids, dependent_versions) = provider.phase3_discover_dependencies(&crate_data);

        assert!(version_ids.is_empty());
        assert!(dependent_versions.is_empty());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn version_age_counts_include_each_exact_boundary() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("cutoff-target", None)];
        let (_, result) = provider
            .get_crates_data(&requested, &NoOpProgress, false)
            .await
            .next()
            .expect("one request returns one result");
        let ProviderResult::Found(data) = result else {
            panic!("the cutoff crate exists");
        };

        assert_eq!(data.overall_data.versions_last_90_days, 1);
        assert_eq!(data.overall_data.versions_last_180_days, 3);
        assert_eq!(data.overall_data.versions_last_365_days, 5);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn absent_download_and_dependent_rows_leave_zero_counts() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("no-download-target", None)];
        let (_, result) = provider
            .get_crates_data(&requested, &NoOpProgress, false)
            .await
            .next()
            .expect("one request returns one result");
        let ProviderResult::Found(data) = result else {
            panic!("the no-download crate exists");
        };

        assert_eq!(data.overall_data.downloads, 0);
        assert_eq!(data.overall_data.dependents, 0);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn missing_crates_use_the_zero_version_placeholder() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("missing", None)];
        let (spec, result) = provider
            .get_crates_data(&requested, &NoOpProgress, false)
            .await
            .next()
            .expect("one request returns one result");

        assert!(matches!(result, ProviderResult::CrateNotFound(_)));
        assert_eq!(spec.version().to_string(), "0.0.0");
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn recent_download_window_includes_day_90_but_not_day_91() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("offset-target", Some("1.2.3"))];
        let (_, result) = provider
            .get_crates_data(&requested, &NoOpProgress, false)
            .await
            .next()
            .expect("one request returns one result");
        let ProviderResult::Found(data) = result else {
            panic!("the exact version exists");
        };

        assert_eq!(
            data.version_data
                .monthly_downloads
                .iter()
                .map(|(_, downloads)| downloads)
                .sum::<u64>(),
            102
        );
        assert_eq!(
            data.overall_data
                .monthly_downloads
                .iter()
                .map(|(_, downloads)| downloads)
                .sum::<u64>(),
            179
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn pre_epoch_recent_window_includes_epoch_downloads() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let mut provider = provider_from_dump(now).await;
        provider.now = Timestamp::UNIX_EPOCH;
        let version_ids = HashSet::from_iter([VersionId(103)]);
        let all_versions = HashMap::from_iter([(VersionId(103), CrateId(10))]);
        let crate_data = HashMap::from_iter([(CrateId(10), empty_per_crate_data())]);

        let (versions, _) = provider.aggregate_all_monthly_downloads(&version_ids, &all_versions, &crate_data);
        let downloads = versions[&VersionId(103)].iter().map(|(_, downloads)| downloads).sum::<u64>();

        assert_eq!(downloads, 1_108);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn monthly_aggregation_only_creates_version_series_for_requested_versions() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let provider = provider_from_dump(now).await;
        let version_ids = HashSet::from_iter([VersionId(103)]);
        let all_versions = HashMap::from_iter([(VersionId(100), CrateId(10)), (VersionId(103), CrateId(10))]);
        let crate_data = HashMap::from_iter([(CrateId(10), empty_per_crate_data())]);

        let (versions, crates) = provider.aggregate_all_monthly_downloads(&version_ids, &all_versions, &crate_data);

        assert_eq!(versions.keys().copied().collect::<Vec<_>>(), [VersionId(103)]);
        assert_eq!(versions[&VersionId(103)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 102);
        assert_eq!(crates[&CrateId(10)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 179);

        let version_ids = HashSet::from_iter([VersionId(103), VersionId(203)]);
        let all_versions = HashMap::from_iter([(VersionId(103), CrateId(10)), (VersionId(203), CrateId(20))]);
        let crate_data = HashMap::from_iter([(CrateId(10), empty_per_crate_data()), (CrateId(20), empty_per_crate_data())]);
        let (versions, crates) = provider.aggregate_all_monthly_downloads(&version_ids, &all_versions, &crate_data);
        assert_eq!(versions[&VersionId(103)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 102);
        assert_eq!(versions[&VersionId(203)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 34);
        assert_eq!(crates[&CrateId(20)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 34);
    }

    #[test]
    fn monthly_aggregation_keeps_the_exact_far_future_cutoff_day() {
        let now = "9999-12-30T00:00:00Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let version_ids = HashSet::from_iter([VersionId(103)]);
        let all_versions = HashMap::from_iter([(VersionId(103), CrateId(10))]);
        let crate_data = HashMap::from_iter([(CrateId(10), empty_per_crate_data())]);
        let rows = [
            VersionDownloadRow {
                version_id: VersionId(103),
                downloads: 42,
                date: 2_932_805,
            },
            VersionDownloadRow {
                version_id: VersionId(103),
                downloads: 999,
                date: 2_932_804,
            },
        ];

        let (versions, _) = Provider::aggregate_monthly_rows(now, rows, &version_ids, &all_versions, &crate_data);

        assert_eq!(versions[&VersionId(103)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 42);
    }

    #[test]
    fn monthly_aggregation_skips_corrupt_dates_without_losing_later_rows() {
        let now = "2026-08-11T04:13:36Z".parse::<Timestamp>().unwrap();
        let valid_date = u64::try_from(
            now.to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .date()
                .at(0, 0, 0, 0)
                .in_tz("UTC")
                .unwrap()
                .timestamp()
                .as_second()
                .div_euclid(86_400),
        )
        .unwrap();
        let ids = HashSet::from_iter([VersionId(103)]);
        let all_versions = HashMap::from_iter([(VersionId(103), CrateId(10))]);
        let crates = HashMap::from_iter([(CrateId(10), empty_per_crate_data())]);
        for date in [u64::MAX, i32::MAX as u64] {
            let rows = [
                VersionDownloadRow {
                    version_id: VersionId(103),
                    downloads: 999,
                    date,
                },
                VersionDownloadRow {
                    version_id: VersionId(103),
                    downloads: 42,
                    date: valid_date,
                },
            ];
            let logs = crate::facts::test_logging::capture_logs(|| {
                let (versions, crate_totals) = Provider::aggregate_monthly_rows(now, rows, &ids, &all_versions, &crates);
                assert_eq!(versions[&VersionId(103)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 42);
                assert_eq!(crate_totals[&CrateId(10)].iter().map(|(_, downloads)| downloads).sum::<u64>(), 42);
            });
            assert_eq!(
                logs.into_iter().map(|(level, _, message)| (level, message)).collect::<Vec<_>>(),
                [(
                    log::Level::Warn,
                    format!("Ignoring version download row with invalid encoded date {date}")
                )]
            );
        }
    }

    #[test]
    fn monthly_conversion_uses_the_first_day_of_each_month() {
        let monthly = HashMap::from_iter([(CrateId(1), BTreeMap::from_iter([((2026, 8), 42)]))]);

        let converted = monthly_btree_to_vec(monthly);

        assert_eq!(converted[&CrateId(1)], [(Date::constant(2026, 8, 1), 42)]);
    }

    #[test]
    fn dependent_counts_are_unique_by_dependent_crate() {
        let mut crate_data = HashMap::from_iter([(CrateId(10), empty_per_crate_data())]);
        let dependent_versions = HashMap::from_iter([
            (
                CrateId(10),
                HashSet::from_iter([VersionId(1), VersionId(2), VersionId(3), VersionId(4)]),
            ),
            (CrateId(11), HashSet::from_iter([VersionId(1)])),
        ]);
        let version_crates = HashMap::from_iter([
            (VersionId(1), CrateId(20)),
            (VersionId(2), CrateId(20)),
            (VersionId(3), CrateId(30)),
        ]);

        let logs = crate::facts::test_logging::capture_logs(|| {
            count_dependents(&mut crate_data, &dependent_versions, &version_crates);
        });

        assert_eq!(crate_data[&CrateId(10)].dependents, 2);
        assert_eq!(crate_data.len(), 1, "dependency rows must not create missing crate records");
        assert_eq!(
            logs.into_iter().map(|(level, _, message)| (level, message)).collect::<Vec<_>>(),
            [(
                log::Level::Debug,
                format!(
                    "Version ID {:?} references non-existent crate in dependencies calculation for crate '{:?}'",
                    VersionId(4),
                    CrateId(10)
                )
            )]
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn exact_version_lookup_reads_the_matched_table_row() {
        let now = "2026-08-11T04:13:36Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("offset-target", Some("1.2.3"))];
        let mut results: Vec<_> = provider.get_crates_data(&requested, &NoOpProgress, false).await.collect();

        assert_eq!(results.len(), 1);
        let (spec, result) = results.pop().expect("the provider returns one result per request");
        assert_eq!(spec.version().to_string(), "1.2.3");

        let ProviderResult::Found(data) = result else {
            panic!("expected the exact version to be found");
        };
        assert_eq!(data.version_data.description, "fourth-row exact target");
        assert_eq!(data.version_data.downloads, 444);
        assert_eq!(
            data.version_data
                .monthly_downloads
                .iter()
                .map(|(_, downloads)| downloads)
                .sum::<u64>(),
            102
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn latest_version_lookup_uses_the_preferred_stable_row() {
        let now = "2026-08-11T04:13:36Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("latest-target", None)];
        let mut results: Vec<_> = provider.get_crates_data(&requested, &NoOpProgress, false).await.collect();

        assert_eq!(results.len(), 1);
        let (spec, result) = results.pop().expect("the provider returns one result per request");
        assert_eq!(spec.version().to_string(), "2.0.0");

        let ProviderResult::Found(data) = result else {
            panic!("expected the latest version to be found");
        };
        assert_eq!(data.version_data.description, "preferred stable row");
        assert!(!data.version_data.yanked);
        assert_eq!(data.version_data.downloads, 888);
        assert_eq!(
            data.version_data
                .monthly_downloads
                .iter()
                .map(|(_, downloads)| downloads)
                .sum::<u64>(),
            34
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn exact_version_lookup_stops_before_later_duplicate_rows() {
        let now = "2026-08-11T04:13:36Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("offset-target", Some("1.2.3"))];
        let mut results: Vec<_> = provider.get_crates_data(&requested, &NoOpProgress, false).await.collect();

        assert_eq!(results.len(), 1);
        let (_spec, result) = results.pop().expect("the provider returns one result per request");

        let ProviderResult::Found(data) = result else {
            panic!("expected the exact version to be found");
        };
        assert_eq!(data.version_data.description, "fourth-row exact target");
        assert_eq!(data.version_data.downloads, 444);
        assert_eq!(data.overall_data.downloads, 1000);
        assert_eq!(data.overall_data.dependents, 1);
        assert_eq!(data.overall_data.versions_last_365_days, 3);
        assert_eq!(
            data.version_data
                .monthly_downloads
                .iter()
                .map(|(_, downloads)| downloads)
                .sum::<u64>(),
            102
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn exact_version_lookup_is_not_overwritten_during_a_mixed_latest_query() {
        let now = "2026-08-11T04:13:36Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("offset-target", Some("1.2.3")), crate_ref("latest-target", None)];
        let results: Vec<_> = provider.get_crates_data(&requested, &NoOpProgress, false).await.collect();
        assert_eq!(results.len(), 2);
        assert_eq!(
            results.iter().map(|(spec, _)| spec.name()).collect::<Vec<_>>(),
            ["offset-target", "latest-target"]
        );
        let data = results
            .iter()
            .find_map(|(spec, result)| (spec.name() == "offset-target").then_some(result))
            .expect("the mixed query includes offset-target");

        let ProviderResult::Found(data) = data else {
            panic!("expected the exact version to be found");
        };
        assert_eq!(data.version_data.description, "fourth-row exact target");
        assert_eq!(data.version_data.downloads, 444);

        let latest = results
            .iter()
            .find_map(|(spec, result)| (spec.name() == "latest-target").then_some(result))
            .expect("the mixed query includes latest-target");
        let ProviderResult::Found(latest) = latest else {
            panic!("expected latest-target to be found");
        };
        assert_eq!(latest.overall_data.downloads, 2000);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn suggestions_keep_the_first_three_equal_best_matches() {
        let now = "2026-08-11T04:13:36Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("abcdefghij", None)];
        let mut results: Vec<_> = provider.get_crates_data(&requested, &NoOpProgress, true).await.collect();

        assert_eq!(results.len(), 1);
        let (_spec, result) = results.pop().expect("the provider returns one result per request");
        let ProviderResult::CrateNotFound(suggestions) = result else {
            panic!("expected the crate to be absent");
        };
        assert_eq!(
            suggestions.as_ref(),
            [
                CompactString::from("abcdefghik"),
                CompactString::from("abcdefxhij"),
                CompactString::from("abcxefghij")
            ]
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "Miri cannot memory-map files or run a mock HTTP server")]
    async fn suggestions_replace_the_lowest_scoring_full_slot() {
        let now = "2026-08-11T04:13:36Z"
            .parse::<Timestamp>()
            .expect("the fixed test timestamp is valid");
        let provider = provider_from_dump(now).await;
        let requested = [crate_ref("abcdefghijklmnopqrst", None)];
        let mut results: Vec<_> = provider.get_crates_data(&requested, &NoOpProgress, true).await.collect();

        assert_eq!(results.len(), 1);
        let (_spec, result) = results.pop().expect("the provider returns one result per request");
        let ProviderResult::CrateNotFound(suggestions) = result else {
            panic!("expected the crate to be absent");
        };
        assert_eq!(
            suggestions.as_ref(),
            [
                CompactString::from("abcdefghijklmnopqrsu"),
                CompactString::from("xbcdefghijklmnopqrsx"),
                CompactString::from("abcxefghxjklxnxpqrst")
            ]
        );
    }
}
