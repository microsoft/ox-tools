// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::ops::ControlFlow;
use std::path::Path;

use cargo_aprz_protocol::{AdvisoryCountsPayload, CrateCatalogPayload, OwnerPayload, OwnerPayloadKind, RepoSpec, VersionCatalogPayload};
use flate2::read::MultiGzDecoder;
use jiff::civil::Date;
use jiff::{Timestamp, ToSpan};
use ohno::{IntoAppError, app_err};
use semver::Version;
use serde::Deserialize;
use tar::Archive;
use url::Url;

use super::catalog::{AdvisoriesSnapshot, AdvisoryCatalogEntry, GenerationMetadata, MonthWindow, MonthlyDownloads, RepositoriesSnapshot};
use super::framed::FramedSnapshotWriter;
use super::rustsec::RustSecIndex;
use crate::storage::CatalogGenerationFiles;

/// Every crates.io table whose rows contribute to the assembled Catalog.
const REQUIRED_CSV_TABLES: [&str; 12] = [
    "crates.csv",
    "versions.csv",
    "users.csv",
    "teams.csv",
    "categories.csv",
    "keywords.csv",
    "crate_owners.csv",
    "crates_categories.csv",
    "crates_keywords.csv",
    "dependencies.csv",
    "version_downloads.csv",
    "crate_downloads.csv",
];

/// Streaming state retained between the four crates.io archive passes.
#[derive(Debug)]
pub(crate) struct CratesSource {
    published_at: i64,
    filters: Vec<String>,
    crates: HashMap<u64, CrateRow>,
    version_to_crate: HashMap<u64, u64>,
    selected_version_count: usize,
    users: HashMap<u64, UserIdentity>,
    teams: HashMap<u64, UserIdentity>,
    categories: HashMap<u64, String>,
    keywords: HashMap<u64, String>,
    crate_owners: HashMap<u64, Vec<(OwnerPayloadKind, u64)>>,
    crate_categories: HashMap<u64, Vec<u64>>,
    crate_keywords: HashMap<u64, Vec<u64>>,
    dependent_counts: HashMap<u64, u64>,
    version_downloads: HashMap<u64, [u64; 5]>,
    crate_downloads: HashMap<u64, u64>,
}

impl CratesSource {
    /// Runs the three read-only passes that collect compact joins and indexes.
    pub(crate) fn parse(archive_path: &Path, published_at: i64, filters: &[String]) -> Result<Self, ohno::AppError> {
        let mut source = Self {
            published_at,
            filters: filters.iter().map(|prefix| prefix.to_ascii_lowercase()).collect(),
            crates: HashMap::new(),
            version_to_crate: HashMap::new(),
            selected_version_count: 0,
            users: HashMap::new(),
            teams: HashMap::new(),
            categories: HashMap::new(),
            keywords: HashMap::new(),
            crate_owners: HashMap::new(),
            crate_categories: HashMap::new(),
            crate_keywords: HashMap::new(),
            dependent_counts: HashMap::new(),
            version_downloads: HashMap::new(),
            crate_downloads: HashMap::new(),
        };
        let mut seen_tables = HashSet::new();
        source.scan_crate_inputs(archive_path, &mut seen_tables)?;
        Self::validate_tables(&seen_tables)?;
        source.scan_version_identities(archive_path)?;
        if source.filters.is_empty() && (source.crates.is_empty() || source.selected_version_count == 0) {
            return Err(app_err!("crates.io catalog is empty"));
        }
        source.scan_relations(archive_path)?;
        Ok(source)
    }

    /// Streams selected version and crate rows into framed snapshot files.
    #[expect(
        clippy::too_many_lines,
        reason = "the final archive pass assembles independent joins while retaining one bounded output frame"
    )]
    pub(crate) fn assemble(
        self,
        archive_path: &Path,
        work: &Path,
        generation_id: String,
        crates_fingerprint: String,
        rustsec_fingerprint: String,
        rustsec: &RustSecIndex,
    ) -> Result<CatalogGenerationFiles, ohno::AppError> {
        let Self {
            published_at,
            crates: crate_rows,
            users,
            teams,
            categories,
            keywords,
            mut crate_owners,
            mut crate_categories,
            mut crate_keywords,
            dependent_counts,
            mut version_downloads,
            mut crate_downloads,
            selected_version_count,
            ..
        } = self;
        let cutoff_90 = cutoff_timestamp(published_at, 90)?.as_second();
        let cutoff_180 = cutoff_timestamp(published_at, 180)?.as_second();
        let cutoff_365 = cutoff_timestamp(published_at, 365)?.as_second();
        let download_window = MonthWindow::new(published_at, 90)?;
        let files = CatalogGenerationFiles {
            crates: work.join("crates.snapshot"),
            versions: work.join("versions.snapshot"),
            repositories: work.join("repos.snapshot"),
            advisories: work.join("advisories.snapshot"),
            generation: work.join("generation.json"),
        };
        let mut versions_writer = FramedSnapshotWriter::create(&files.versions)?;
        let mut version_summaries: HashMap<u64, CrateVersionSummary> = HashMap::with_capacity(crate_rows.len());
        let mut repositories = HashSet::new();
        let mut advisory_entries = Vec::new();
        let mut seen_versions: HashSet<[u8; 16]> = HashSet::with_capacity(selected_version_count);
        visit_csv(archive_path, |name, entry| {
            if name != "versions.csv" {
                return Ok(ControlFlow::Continue(()));
            }
            for record in csv::Reader::from_reader(entry).deserialize::<CsvVersionRow>() {
                let record = record.into_app_err("parsing versions.csv row")?;
                let crate_id = parse_id(&record.crate_id, "crate id")?;
                let Some(crate_row) = crate_rows.get(&crate_id) else {
                    continue;
                };
                let num = Version::parse(&record.num).into_app_err_with(|| format!("parsing crate version {}", record.num))?;
                let version_key: [u8; 16] = blake3::hash(format!("{crate_id}:{num}").as_bytes()).as_bytes()[..16]
                    .try_into()
                    .expect("Blake3 hash prefix is always sixteen bytes");
                if !seen_versions.insert(version_key) {
                    return Err(app_err!(
                        "versions.csv contains duplicate version identity {}@{}",
                        crate_row.name,
                        num
                    ));
                }
                let features = serde_json::from_str(&record.features.unwrap_or_else(|| "{}".to_owned()))
                    .into_app_err("parsing versions.csv features")?;
                let version_id = parse_id(&record.id, "version id")?;
                let created_at = parse_timestamp(&record.created_at)?;
                let updated_at = parse_timestamp(&record.updated_at)?;
                let advisory_counts = rustsec.version_advisories(&crate_row.name, &num);
                let semver = num.to_string();
                if advisory_counts != AdvisoryCountsPayload::default() {
                    advisory_entries.push(AdvisoryCatalogEntry {
                        name: crate_row.name.clone(),
                        version: semver.clone(),
                    });
                }
                let downloads = version_downloads.remove(&version_id).unwrap_or([0; 5]);
                let monthly_downloads = download_window.payload(&downloads);
                let summary = version_summaries.entry(crate_id).or_default();
                summary.add_version(num.clone(), matches!(record.yanked.as_deref(), Some("t" | "true" | "1")));
                summary.versions_last_90_days += usize::from(created_at >= cutoff_90);
                summary.versions_last_180_days += usize::from(created_at >= cutoff_180);
                summary.versions_last_365_days += usize::from(created_at >= cutoff_365);
                for month in &monthly_downloads {
                    summary.monthly_downloads.add(&month.month, month.downloads)?;
                }
                let repo_spec = parse_repo_spec(&crate_row.repository);
                if let Some(repository) = &repo_spec {
                    _ = repositories.insert(repository.clone());
                }
                versions_writer.write_entry(&VersionCatalogPayload {
                    name: crate_row.name.clone(),
                    version: semver,
                    description: record.description.unwrap_or_default(),
                    homepage: optional_nonempty(record.homepage),
                    documentation: optional_nonempty(record.documentation),
                    license: record.license.unwrap_or_default(),
                    rust_version: record.rust_version.unwrap_or_default(),
                    edition: record.edition.filter(|value| !value.is_empty()),
                    features,
                    created_at,
                    updated_at,
                    yanked: matches!(record.yanked.as_deref(), Some("t" | "true" | "1")),
                    downloads: parse_u64(&record.downloads, "version downloads")?,
                    monthly_downloads,
                    advisories: advisory_counts,
                    repo_spec,
                })?;
            }
            Ok(ControlFlow::Break(()))
        })?;
        let version_count = versions_writer.finish()?;
        if version_count != selected_version_count {
            return Err(app_err!("versions.csv selected version count changed between scans"));
        }
        drop((version_downloads, seen_versions));

        let mut crate_ids = crate_rows.keys().copied().collect::<Vec<_>>();
        crate_ids.sort_unstable_by(|left, right| crate_rows[left].name.cmp(&crate_rows[right].name));
        if let Some([left, _]) = crate_ids
            .windows(2)
            .find(|ids| crate_rows[&ids[0]].name == crate_rows[&ids[1]].name)
        {
            return Err(app_err!("crates.csv contains duplicate crate name {}", crate_rows[left].name));
        }
        let mut crates_writer = FramedSnapshotWriter::create(&files.crates)?;
        for crate_id in crate_ids {
            let crate_row = &crate_rows[&crate_id];
            let summary = version_summaries
                .remove(&crate_id)
                .ok_or_else(|| app_err!("catalog crate {} has no versions", crate_row.name))?;
            let latest_version = summary
                .latest_version()
                .ok_or_else(|| app_err!("catalog crate {} has no versions", crate_row.name))?
                .to_string();
            let owners = crate_owners
                .remove(&crate_id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(kind, owner_id)| owner_payload(&users, &teams, kind, owner_id))
                .collect();
            let crate_categories = crate_categories
                .remove(&crate_id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|id| categories.get(&id))
                .cloned()
                .collect();
            let crate_keywords = crate_keywords
                .remove(&crate_id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|id| keywords.get(&id))
                .cloned()
                .collect();
            crates_writer.write_entry(&CrateCatalogPayload {
                name: crate_row.name.clone(),
                created_at: crate_row.created_at,
                updated_at: crate_row.updated_at,
                repository: (!crate_row.repository.is_empty()).then(|| crate_row.repository.clone()),
                categories: crate_categories,
                keywords: crate_keywords,
                owners,
                monthly_downloads: summary.monthly_downloads.into_payload(),
                downloads: crate_downloads.remove(&crate_id).unwrap_or_default(),
                dependents: dependent_counts.get(&crate_id).copied().unwrap_or_default(),
                versions_last_90_days: summary.versions_last_90_days as u64,
                versions_last_180_days: summary.versions_last_180_days as u64,
                versions_last_365_days: summary.versions_last_365_days as u64,
                total_advisories: rustsec.crate_advisories(&crate_row.name),
                latest_version,
                catalog_updated_at: published_at,
            })?;
        }
        let crate_count = crates_writer.finish()?;
        let mut repositories = repositories.into_iter().collect::<Vec<_>>();
        repositories.sort_unstable_by_key(ToString::to_string);
        let repository_count = repositories.len();
        advisory_entries.sort_unstable();
        write_json_file(&files.repositories, &RepositoriesSnapshot { entries: repositories })?;
        let advisory_count = advisory_entries.len();
        write_json_file(&files.advisories, &AdvisoriesSnapshot { entries: advisory_entries })?;
        write_json_file(
            &files.generation,
            &GenerationMetadata {
                generation_id,
                published_at,
                crate_count,
                version_count,
                repository_count,
                advisory_count,
                crates_fingerprint,
                rustsec_fingerprint,
            },
        )?;
        Ok(files)
    }

    fn scan_crate_inputs(&mut self, archive_path: &Path, seen_tables: &mut HashSet<String>) -> Result<(), ohno::AppError> {
        visit_csv(archive_path, |name, entry| {
            _ = seen_tables.insert(name.to_owned());
            match name {
                "crates.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvCrateRow>() {
                        let record = record.into_app_err("parsing crates.csv row")?;
                        if self.matches_filter(&record.name) {
                            let id = parse_id(&record.id, "crate id")?;
                            let row = CrateRow {
                                name: record.name,
                                created_at: parse_timestamp(&record.created_at)?,
                                updated_at: parse_timestamp(&record.updated_at)?,
                                repository: record.repository.unwrap_or_default(),
                            };
                            if self.crates.insert(id, row).is_some() {
                                return Err(app_err!("crates.csv contains duplicate crate id {id}"));
                            }
                        }
                    }
                }
                "users.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvUserRow>() {
                        let record = record.into_app_err("parsing users.csv row")?;
                        let login = record
                            .username
                            .filter(|value| !value.is_empty())
                            .or_else(|| record.gh_login.filter(|value| !value.is_empty()))
                            .ok_or_else(|| app_err!("users.csv row is missing username and legacy gh_login"))?;
                        _ = self.users.insert(
                            parse_id(&record.id, "user id")?,
                            UserIdentity {
                                login,
                                name: optional_nonempty(record.name),
                            },
                        );
                    }
                }
                "teams.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvTeamRow>() {
                        let record = record.into_app_err("parsing teams.csv row")?;
                        _ = self.teams.insert(
                            parse_id(&record.id, "team id")?,
                            UserIdentity {
                                login: record.login,
                                name: optional_nonempty(record.name),
                            },
                        );
                    }
                }
                "categories.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvCategoryRow>() {
                        let record = record.into_app_err("parsing categories.csv row")?;
                        _ = self.categories.insert(parse_id(&record.id, "category id")?, record.slug);
                    }
                }
                "keywords.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvKeywordRow>() {
                        let record = record.into_app_err("parsing keywords.csv row")?;
                        _ = self.keywords.insert(parse_id(&record.id, "keyword id")?, record.keyword);
                    }
                }
                _ => {}
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(())
    }

    fn scan_version_identities(&mut self, archive_path: &Path) -> Result<(), ohno::AppError> {
        visit_csv(archive_path, |name, entry| {
            if name != "versions.csv" {
                return Ok(ControlFlow::Continue(()));
            }
            for record in csv::Reader::from_reader(entry).deserialize::<CsvVersionIdentityRow>() {
                let record = record.into_app_err("parsing versions.csv identity row")?;
                let version_id = parse_id(&record.id, "version id")?;
                let crate_id = parse_id(&record.crate_id, "crate id")?;
                let selected = self.crates.contains_key(&crate_id);
                let previous = self.version_to_crate.insert(version_id, crate_id);
                if let Some(previous) = previous
                    && (selected || self.crates.contains_key(&previous))
                {
                    return Err(app_err!("versions.csv contains duplicate version id {version_id}"));
                }
                self.selected_version_count += usize::from(selected);
            }
            Ok(ControlFlow::Break(()))
        })?;
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one archive pass dispatches the independent crates.io CSV relations"
    )]
    fn scan_relations(&mut self, archive_path: &Path) -> Result<(), ohno::AppError> {
        let download_window = MonthWindow::new(self.published_at, 90)?;
        let published_date = cutoff_date(self.published_at, 0)?;
        let cutoff = cutoff_date(self.published_at, 90)?;
        let mut dependencies: HashMap<u64, HashSet<u64>> = HashMap::new();
        visit_csv(archive_path, |name, entry| {
            match name {
                "crate_owners.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvCrateOwnerRow>() {
                        let record = record.into_app_err("parsing crate_owners.csv row")?;
                        let crate_id = parse_id(&record.crate_id, "crate id")?;
                        if self.crates.contains_key(&crate_id) {
                            let kind = match record.owner_kind.as_str() {
                                "0" => OwnerPayloadKind::User,
                                "1" => OwnerPayloadKind::Team,
                                other => return Err(app_err!("crate_owners.csv has invalid owner kind {other}")),
                            };
                            self.crate_owners
                                .entry(crate_id)
                                .or_default()
                                .push((kind, parse_id(&record.owner_id, "owner id")?));
                        }
                    }
                }
                "crates_categories.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvCrateJoinRow>() {
                        let record = record.into_app_err("parsing crates_categories.csv row")?;
                        let crate_id = parse_id(&record.crate_id, "crate id")?;
                        if self.crates.contains_key(&crate_id) {
                            self.crate_categories
                                .entry(crate_id)
                                .or_default()
                                .push(parse_id(&record.category_id, "category id")?);
                        }
                    }
                }
                "crates_keywords.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvCrateJoinRow>() {
                        let record = record.into_app_err("parsing crates_keywords.csv row")?;
                        let crate_id = parse_id(&record.crate_id, "crate id")?;
                        if self.crates.contains_key(&crate_id) {
                            self.crate_keywords
                                .entry(crate_id)
                                .or_default()
                                .push(parse_id(&record.keyword_id, "keyword id")?);
                        }
                    }
                }
                "dependencies.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvDependencyRow>() {
                        let record = record.into_app_err("parsing dependencies.csv row")?;
                        let dependency_crate_id = parse_id(&record.crate_id, "dependency crate id")?;
                        if self.crates.contains_key(&dependency_crate_id) {
                            let version_id = parse_id(&record.version_id, "dependent version id")?;
                            if let Some(&dependent_crate_id) = self.version_to_crate.get(&version_id) {
                                _ = dependencies.entry(dependency_crate_id).or_default().insert(dependent_crate_id);
                            }
                        }
                    }
                }
                "version_downloads.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvVersionDownloadRow>() {
                        let record = record.into_app_err("parsing version_downloads.csv row")?;
                        let version_id = parse_id(&record.version_id, "version id")?;
                        let Some(&crate_id) = self.version_to_crate.get(&version_id) else {
                            continue;
                        };
                        if !self.crates.contains_key(&crate_id) {
                            continue;
                        }
                        let date = record
                            .date
                            .parse::<Date>()
                            .into_app_err_with(|| format!("parsing download date {}", record.date))?;
                        if date < cutoff || date > published_date {
                            continue;
                        }
                        let downloads = parse_u64(&record.downloads, "downloads")?;
                        if let Some(index) = download_window.index(date) {
                            self.version_downloads.entry(version_id).or_insert([0; 5])[index] += downloads;
                        }
                    }
                }
                "crate_downloads.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvCrateDownloadRow>() {
                        let record = record.into_app_err("parsing crate_downloads.csv row")?;
                        let crate_id = parse_id(&record.crate_id, "crate id")?;
                        if self.crates.contains_key(&crate_id) {
                            _ = self
                                .crate_downloads
                                .insert(crate_id, parse_u64(&record.downloads, "crate downloads")?);
                        }
                    }
                }
                _ => {}
            }
            Ok(ControlFlow::Continue(()))
        })?;
        self.dependent_counts = dependencies
            .into_iter()
            .map(|(crate_id, dependents)| {
                let count = u64::try_from(dependents.len()).into_app_err("catalog dependent count exceeds u64")?;
                Ok((crate_id, count))
            })
            .collect::<Result<_, ohno::AppError>>()?;
        drop(std::mem::take(&mut self.version_to_crate));
        Ok(())
    }

    fn validate_tables(seen_tables: &HashSet<String>) -> Result<(), ohno::AppError> {
        if let Some(missing) = REQUIRED_CSV_TABLES.iter().copied().find(|name| !seen_tables.contains(*name)) {
            return Err(app_err!("crates.io catalog is missing required table {missing}"));
        }
        Ok(())
    }

    fn matches_filter(&self, name: &str) -> bool {
        self.filters.is_empty() || self.filters.iter().any(|prefix| name.to_ascii_lowercase().starts_with(prefix))
    }
}

/// Version-level values aggregated while selected rows are streamed.
#[derive(Default)]
struct CrateVersionSummary {
    latest_stable: Option<Version>,
    latest: Option<Version>,
    versions_last_90_days: usize,
    versions_last_180_days: usize,
    versions_last_365_days: usize,
    monthly_downloads: MonthlyDownloads,
}

impl CrateVersionSummary {
    /// Retains the stable-first version candidates and release counts.
    fn add_version(&mut self, version: Version, yanked: bool) {
        if !yanked && version.pre.is_empty() && self.latest_stable.as_ref().is_none_or(|latest| version > *latest) {
            self.latest_stable = Some(version.clone());
        }
        if self.latest.as_ref().is_none_or(|latest| version > *latest) {
            self.latest = Some(version);
        }
    }

    /// Selects the same stable-first version as the full candidate set.
    fn latest_version(&self) -> Option<&Version> {
        self.latest_stable.as_ref().or(self.latest.as_ref())
    }
}

#[derive(Debug)]
struct CrateRow {
    name: String,
    created_at: i64,
    updated_at: i64,
    repository: String,
}

#[derive(Debug)]
struct UserIdentity {
    login: String,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CsvCrateRow {
    id: String,
    name: String,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    repository: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CsvVersionIdentityRow {
    id: String,
    crate_id: String,
}

#[derive(Debug, Deserialize)]
struct CsvVersionRow {
    id: String,
    crate_id: String,
    num: String,
    downloads: String,
    #[serde(default)]
    edition: Option<String>,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    features: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    rust_version: Option<String>,
    #[serde(default)]
    yanked: Option<String>,
    #[serde(default)]
    documentation: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CsvUserRow {
    id: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    gh_login: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CsvTeamRow {
    id: String,
    login: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CsvCategoryRow {
    id: String,
    slug: String,
}

#[derive(Debug, Deserialize)]
struct CsvKeywordRow {
    id: String,
    keyword: String,
}

#[derive(Debug, Deserialize)]
struct CsvCrateOwnerRow {
    crate_id: String,
    owner_kind: String,
    owner_id: String,
}

#[derive(Debug, Deserialize)]
#[expect(
    clippy::struct_field_names,
    reason = "the field names exactly mirror the two crates.io join-table columns"
)]
struct CsvCrateJoinRow {
    crate_id: String,
    #[serde(default)]
    category_id: String,
    #[serde(default)]
    keyword_id: String,
}

#[derive(Debug, Deserialize)]
struct CsvDependencyRow {
    version_id: String,
    crate_id: String,
}

#[derive(Debug, Deserialize)]
struct CsvVersionDownloadRow {
    version_id: String,
    downloads: String,
    date: String,
}

#[derive(Debug, Deserialize)]
struct CsvCrateDownloadRow {
    crate_id: String,
    downloads: String,
}

fn visit_csv(
    archive_path: &Path,
    mut visit: impl FnMut(&str, &mut tar::Entry<'_, MultiGzDecoder<File>>) -> Result<ControlFlow<()>, ohno::AppError>,
) -> Result<(), ohno::AppError> {
    let file = File::open(archive_path).into_app_err("opening crates.io database dump")?;
    let decoder = MultiGzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    let mut broke_early = false;
    for entry in archive.entries().into_app_err("reading crates.io database archive")? {
        let mut entry = entry.into_app_err("reading crates.io database entry")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry
            .path()
            .into_app_err("reading crates.io database entry path")?
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        if let Some(name) = name
            && visit(&name, &mut entry)? == ControlFlow::Break(())
        {
            broke_early = true;
            break;
        }
    }
    if !broke_early {
        std::io::copy(&mut archive.into_inner(), &mut std::io::sink()).into_app_err("validating crates.io database archive stream")?;
    }
    Ok(())
}

fn write_json_file(path: &Path, value: &impl serde::Serialize) -> Result<(), ohno::AppError> {
    let file = File::create(path).into_app_err_with(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer(&mut writer, value)?;
    writer.flush().into_app_err_with(|| format!("flushing {}", path.display()))?;
    Ok(())
}

fn parse_id(value: &str, field: &str) -> Result<u64, ohno::AppError> {
    value.parse::<u64>().into_app_err_with(|| format!("parsing {field} {value:?}"))
}

fn parse_u64(value: &str, field: &str) -> Result<u64, ohno::AppError> {
    parse_id(value, field)
}

fn parse_timestamp(value: &str) -> Result<i64, ohno::AppError> {
    value
        .parse::<Timestamp>()
        .into_app_err_with(|| format!("parsing database timestamp {value:?}"))
        .map(jiff::Timestamp::as_second)
}

pub(crate) fn cutoff_date(now_secs: i64, days: i64) -> Result<Date, ohno::AppError> {
    Ok(cutoff_timestamp(now_secs, days)?.to_zoned_datetime(jiff::tz::TimeZone::UTC).date())
}

fn cutoff_timestamp(now_secs: i64, days: i64) -> Result<Timestamp, ohno::AppError> {
    let now = Timestamp::from_second(now_secs).into_app_err("constructing catalog timestamp")?;
    Ok(now - (days * 24).hours())
}

fn parse_repo_spec(value: &str) -> Option<RepoSpec> {
    if value.is_empty() {
        return None;
    }
    Url::parse(value).ok().and_then(|url| RepoSpec::parse(&url).ok())
}

fn optional_nonempty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

/// Resolves the wire owner payload from one of the retained identity tables.
fn owner_payload(
    users: &HashMap<u64, UserIdentity>,
    teams: &HashMap<u64, UserIdentity>,
    kind: OwnerPayloadKind,
    id: u64,
) -> Option<OwnerPayload> {
    let identity = match kind {
        OwnerPayloadKind::User => users.get(&id),
        OwnerPayloadKind::Team => teams.get(&id),
    }?;
    Some(OwnerPayload {
        login: identity.login.clone(),
        kind,
        name: identity.name.clone(),
    })
}
