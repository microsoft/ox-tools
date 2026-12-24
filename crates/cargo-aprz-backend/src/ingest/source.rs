// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::mem;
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

use super::catalog::{CatalogGeneration, MonthlyDownloads};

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

/// Parses the crates.io tables needed by one Catalog Generation.
#[derive(Debug)]
pub(crate) struct CratesSource {
    published_at: i64,
    filters: Vec<String>,
    crates: HashMap<u64, CrateRow>,
    versions: HashMap<u64, VersionRow>,
    version_to_crate: HashMap<u64, u64>,
    users: HashMap<u64, UserIdentity>,
    teams: HashMap<u64, UserIdentity>,
    categories: HashMap<u64, String>,
    keywords: HashMap<u64, String>,
    crate_owners: HashMap<u64, Vec<(OwnerPayloadKind, u64)>>,
    crate_categories: HashMap<u64, Vec<u64>>,
    crate_keywords: HashMap<u64, Vec<u64>>,
    dependencies: HashMap<u64, HashSet<u64>>,
    version_downloads: HashMap<u64, MonthlyDownloads>,
    crate_downloads: HashMap<u64, u64>,
}

impl CratesSource {
    /// Streams selected crates.io tables from a compressed database dump.
    pub(crate) fn parse(archive_path: &Path, published_at: i64, filters: &[String]) -> Result<Self, ohno::AppError> {
        let filters = filters.iter().map(|prefix| prefix.to_ascii_lowercase()).collect();
        let mut source = Self {
            published_at,
            filters,
            crates: HashMap::new(),
            versions: HashMap::new(),
            version_to_crate: HashMap::new(),
            users: HashMap::new(),
            teams: HashMap::new(),
            categories: HashMap::new(),
            keywords: HashMap::new(),
            crate_owners: HashMap::new(),
            crate_categories: HashMap::new(),
            crate_keywords: HashMap::new(),
            dependencies: HashMap::new(),
            version_downloads: HashMap::new(),
            crate_downloads: HashMap::new(),
        };
        let mut seen_tables = HashSet::new();
        source.scan_crates(archive_path, &mut seen_tables)?;
        Self::validate_tables(&seen_tables)?;
        source.scan_versions(archive_path)?;
        if source.filters.is_empty() && (source.crates.is_empty() || source.versions.is_empty()) {
            return Err(app_err!("crates.io catalog is empty"));
        }
        source.scan_relations(archive_path)?;
        // Dependency rows now retain dependent crate identities, so the complete
        // version lookup is no longer needed after relation scanning.
        drop(mem::take(&mut source.version_to_crate));
        Ok(source)
    }

    /// Produces Catalog payloads without retaining the source tables.
    #[expect(
        clippy::too_many_lines,
        reason = "the assembly keeps all catalog joins in one visible pass while preserving their shared source lifetime"
    )]
    pub(crate) fn assemble(
        self,
        generation_id: String,
        crates_fingerprint: String,
        rustsec_fingerprint: String,
        advisories: &RustSecCounts,
    ) -> Result<CatalogGeneration, ohno::AppError> {
        let Self {
            published_at,
            crates: crate_rows,
            versions: version_rows,
            users,
            teams,
            categories,
            keywords,
            mut crate_owners,
            mut crate_categories,
            mut crate_keywords,
            mut dependencies,
            mut version_downloads,
            mut crate_downloads,
            ..
        } = self;
        let cutoff_90 = cutoff_timestamp(published_at, 90)?.as_second();
        let cutoff_180 = cutoff_timestamp(published_at, 180)?.as_second();
        let cutoff_365 = cutoff_timestamp(published_at, 365)?.as_second();
        let mut versions = Vec::with_capacity(version_rows.len());
        let mut version_summaries: HashMap<u64, CrateVersionSummary> = HashMap::with_capacity(crate_rows.len());
        for (version_id, version) in version_rows {
            let VersionRow {
                crate_id,
                num,
                downloads,
                created_at,
                updated_at,
                description,
                features,
                license,
                rust_version,
                edition,
                yanked,
                documentation,
                homepage,
            } = version;
            let Some(crate_row) = crate_rows.get(&crate_id) else {
                return Err(app_err!("versions.csv references missing filtered crate {}", crate_id));
            };
            let semver = num.to_string();
            let summary = version_summaries.entry(crate_id).or_default();
            summary.add_version(num, yanked);
            summary.versions_last_90_days += usize::from(created_at >= cutoff_90);
            summary.versions_last_180_days += usize::from(created_at >= cutoff_180);
            summary.versions_last_365_days += usize::from(created_at >= cutoff_365);
            let counts = advisories
                .versions
                .get(&(crate_row.name.clone(), semver.clone()))
                .cloned()
                .unwrap_or_default();
            let monthly_downloads = version_downloads.remove(&version_id).unwrap_or_default();
            summary.monthly_downloads.merge(&monthly_downloads);
            versions.push(VersionCatalogPayload {
                name: crate_row.name.clone(),
                version: semver,
                description,
                homepage,
                documentation,
                license,
                rust_version,
                edition,
                features,
                created_at,
                updated_at,
                yanked,
                downloads,
                monthly_downloads: monthly_downloads.into_payload(),
                advisories: counts,
                repo_spec: parse_repo_spec(&crate_row.repository),
            });
        }
        drop(version_downloads);
        let mut crates = Vec::with_capacity(crate_rows.len());
        for (crate_id, crate_row) in crate_rows {
            let summary = version_summaries
                .remove(&crate_id)
                .ok_or_else(|| app_err!("catalog crate {} has no versions", crate_row.name))?;
            let latest_version = summary
                .latest_version()
                .ok_or_else(|| app_err!("catalog crate {} has no versions", crate_row.name))?
                .to_string();
            let dependents = dependencies.remove(&crate_id).map(|ids| ids.len()).unwrap_or_default();
            let owners = crate_owners
                .remove(&crate_id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(kind, owner_id)| owner_payload(&users, &teams, kind, owner_id))
                .collect();
            let categories = crate_categories
                .remove(&crate_id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|id| categories.get(&id))
                .cloned()
                .collect();
            let keywords = crate_keywords
                .remove(&crate_id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|id| keywords.get(&id))
                .cloned()
                .collect();
            let total_advisories = advisories.crates.get(&crate_row.name).cloned().unwrap_or_default();
            crates.push(CrateCatalogPayload {
                name: crate_row.name,
                created_at: crate_row.created_at,
                updated_at: crate_row.updated_at,
                repository: (!crate_row.repository.is_empty()).then_some(crate_row.repository),
                categories,
                keywords,
                owners,
                monthly_downloads: summary.monthly_downloads.into_payload(),
                downloads: crate_downloads.remove(&crate_id).unwrap_or_default(),
                dependents: dependents.try_into().unwrap_or(u64::MAX),
                versions_last_90_days: summary.versions_last_90_days as u64,
                versions_last_180_days: summary.versions_last_180_days as u64,
                versions_last_365_days: summary.versions_last_365_days as u64,
                total_advisories,
                latest_version,
                catalog_updated_at: published_at,
            });
        }
        drop((dependencies, crate_owners, crate_categories, crate_keywords, crate_downloads));
        drop((users, teams, categories, keywords));
        CatalogGeneration::new(
            generation_id,
            published_at,
            crates_fingerprint,
            rustsec_fingerprint,
            crates,
            versions,
        )
    }

    /// Returns exact selected package identities for `RustSec` evaluation.
    pub(crate) fn catalog_versions(&self) -> Vec<(String, Version)> {
        self.versions
            .values()
            .filter_map(|version| {
                self.crates
                    .get(&version.crate_id)
                    .map(|krate| (krate.name.clone(), version.num.clone()))
            })
            .collect()
    }

    fn scan_crates(&mut self, archive_path: &Path, seen_tables: &mut HashSet<String>) -> Result<(), ohno::AppError> {
        visit_csv(archive_path, |name, entry| {
            _ = seen_tables.insert(name.to_owned());
            if name == "crates.csv" {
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
            Ok(())
        })
    }

    fn scan_versions(&mut self, archive_path: &Path) -> Result<(), ohno::AppError> {
        visit_csv(archive_path, |name, entry| {
            if name == "versions.csv" {
                for record in csv::Reader::from_reader(entry).deserialize::<CsvVersionRow>() {
                    let record = record.into_app_err("parsing versions.csv row")?;
                    let version_id = parse_id(&record.id, "version id")?;
                    let crate_id = parse_id(&record.crate_id, "crate id")?;
                    _ = self.version_to_crate.insert(version_id, crate_id);
                    if !self.crates.contains_key(&crate_id) {
                        continue;
                    }
                    let num = Version::parse(&record.num).into_app_err_with(|| format!("parsing crate version {}", record.num))?;
                    let features = serde_json::from_str(&record.features.unwrap_or_else(|| "{}".to_owned()))
                        .into_app_err("parsing versions.csv features")?;
                    let row = VersionRow {
                        crate_id,
                        num,
                        downloads: parse_u64(&record.downloads, "version downloads")?,
                        created_at: parse_timestamp(&record.created_at)?,
                        updated_at: parse_timestamp(&record.updated_at)?,
                        description: record.description.unwrap_or_default(),
                        features,
                        license: record.license.unwrap_or_default(),
                        rust_version: record.rust_version.unwrap_or_default(),
                        edition: record.edition.filter(|value| !value.is_empty()),
                        yanked: matches!(record.yanked.as_deref(), Some("t" | "true" | "1")),
                        documentation: optional_nonempty(record.documentation),
                        homepage: optional_nonempty(record.homepage),
                    };
                    if self.versions.insert(version_id, row).is_some() {
                        return Err(app_err!("versions.csv contains duplicate version id {version_id}"));
                    }
                }
            }
            Ok(())
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one archive pass dispatches the independent crates.io CSV relations"
    )]
    fn scan_relations(&mut self, archive_path: &Path) -> Result<(), ohno::AppError> {
        let downloads_cutoff = cutoff_date(self.published_at, 90)?;
        visit_csv(archive_path, |name, entry| {
            match name {
                "users.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvUserRow>() {
                        let record = record.into_app_err("parsing users.csv row")?;
                        let login = record
                            .username
                            .filter(|value| !value.is_empty())
                            .or_else(|| record.gh_login.filter(|value| !value.is_empty()))
                            .ok_or_else(|| app_err!("users.csv row is missing username and legacy gh_login"))?;
                        let identity = UserIdentity {
                            login,
                            name: optional_nonempty(record.name),
                        };
                        _ = self.users.insert(parse_id(&record.id, "user id")?, identity);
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
                        let crate_id = parse_id(&record.crate_id, "dependency crate id")?;
                        if self.crates.contains_key(&crate_id) {
                            let version_id = parse_id(&record.version_id, "dependent version id")?;
                            let Some(&dependent_crate_id) = self.version_to_crate.get(&version_id) else {
                                continue;
                            };
                            _ = self.dependencies.entry(crate_id).or_default().insert(dependent_crate_id);
                        }
                    }
                }
                "version_downloads.csv" => {
                    for record in csv::Reader::from_reader(entry).deserialize::<CsvVersionDownloadRow>() {
                        let record = record.into_app_err("parsing version_downloads.csv row")?;
                        let version_id = parse_id(&record.version_id, "version id")?;
                        if self.versions.contains_key(&version_id) {
                            let date = record
                                .date
                                .parse::<Date>()
                                .into_app_err_with(|| format!("parsing download date {}", record.date))?;
                            if date >= downloads_cutoff {
                                self.version_downloads
                                    .entry(version_id)
                                    .or_default()
                                    .add(date, parse_u64(&record.downloads, "downloads")?);
                            }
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
            Ok(())
        })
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

/// `RustSec` counts produced for every exact catalog version and crate.
#[derive(Debug, Clone, Default)]
pub(crate) struct RustSecCounts {
    /// Counts across all historical advisories for each crate.
    pub(crate) crates: HashMap<String, AdvisoryCountsPayload>,
    /// Counts affecting each exact crate version.
    pub(crate) versions: HashMap<(String, String), AdvisoryCountsPayload>,
}

#[derive(Debug)]
struct CrateRow {
    name: String,
    created_at: i64,
    updated_at: i64,
    repository: String,
}

#[derive(Debug)]
struct VersionRow {
    crate_id: u64,
    num: Version,
    downloads: u64,
    created_at: i64,
    updated_at: i64,
    description: String,
    features: BTreeMap<String, Vec<String>>,
    license: String,
    rust_version: String,
    edition: Option<String>,
    yanked: bool,
    documentation: Option<String>,
    homepage: Option<String>,
}

/// Version-level values aggregated while the selected versions are assembled.
#[derive(Default)]
struct CrateVersionSummary {
    /// Highest non-yanked stable version selected for the crate.
    latest_stable: Option<Version>,
    /// Highest version retained as the fallback when no stable version exists.
    latest: Option<Version>,
    /// Selected release count within each supported activity window.
    versions_last_90_days: usize,
    /// Selected release count within the half-year activity window.
    versions_last_180_days: usize,
    /// Selected release count within the annual activity window.
    versions_last_365_days: usize,
    /// Download totals grouped by month across all selected versions.
    monthly_downloads: MonthlyDownloads,
}

impl CrateVersionSummary {
    /// Retains only the version candidates needed by the crate-level output.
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
    mut visit: impl FnMut(&str, &mut tar::Entry<'_, MultiGzDecoder<File>>) -> Result<(), ohno::AppError>,
) -> Result<(), ohno::AppError> {
    let file = File::open(archive_path).into_app_err("opening crates.io database dump")?;
    let decoder = MultiGzDecoder::new(file);
    let mut archive = Archive::new(decoder);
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
        if let Some(name) = name {
            visit(&name, &mut entry)?;
        }
    }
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

fn cutoff_date(now_secs: i64, days: i64) -> Result<Date, ohno::AppError> {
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
